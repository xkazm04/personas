use personas_core::models::{IdeaPlan, PlanStep};
use personas_core::types::{ExecutionMetrics, ProtocolMessage, StreamLineType, TodoItem};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// Display fields are cut to a character count with `...` appended, by the
// crate's one implementation of that cut.
use crate::str_utils::truncate_owned as truncate_field;

const MAX_TOOL_INPUT_DISPLAY: usize = 500;
const MAX_TOOL_RESULT_DISPLAY: usize = 200;

/// The display preview of a tool input: its JSON text cut to `max_chars`
/// characters, exactly as `truncate_field(&serde_json::to_string(value), ..)`
/// would produce it, but serialized only as far as the preview can show.
///
/// A `Write`/`Edit` input carries the whole file body, so serializing it whole
/// to keep 500 chars was most of the cost of parsing such a line (measured
/// 2026-10-19, release, 57 KB `Write` line: 41-50 us whole vs 3-4 us capped,
/// against 57-66 us for the line's own `serde_json` parse). The writer refuses
/// bytes past `(max_chars + 1) * 4`, which always holds more than `max_chars`
/// characters, so the cut lands on the same character either way; a code
/// point split at the byte cap lies past the cut and is dropped.
fn bounded_json_preview(value: &serde_json::Value, max_chars: usize) -> String {
    struct Capped {
        buf: Vec<u8>,
        cap: usize,
    }
    impl std::io::Write for Capped {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let room = self.cap - self.buf.len();
            if room == 0 {
                // Stops the serializer: everything past here is cut anyway.
                return Err(std::io::Error::other("preview full"));
            }
            let take = data.len().min(room);
            self.buf.extend_from_slice(&data[..take]);
            Ok(take)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let cap = (max_chars + 1) * 4;
    let mut out = Capped {
        buf: Vec::with_capacity(cap.min(4096)),
        cap,
    };
    // The only error a `Value` can raise here is the writer's own "full".
    let _ = serde_json::to_writer(&mut out, value);
    let text = match std::str::from_utf8(&out.buf) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(e) => String::from_utf8_lossy(&out.buf[..e.valid_up_to()]),
    };
    truncate_field(&text, max_chars)
}

/// P4 fan-out attribution key. Every `assistant`/`user` stream message carries a
/// top-level `parent_tool_use_id`: `null` for the root agent, or the parent
/// `Task` tool call's id for a subagent's own messages (see
/// `engine/p4_fanout_DESIGN.md`). Returns `Some(id)` only for subagent messages.
fn subagent_parent_id(value: &serde_json::Value) -> Option<String> {
    value
        .get("parent_tool_use_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Build a [`StreamLineType::SubagentMessage`] from a subagent-attributed
/// message's content blocks. Text blocks are joined; a tool call contributes its
/// name. The display string is indented to match the `task_started` /
/// `task_notification` log lines so a fan-out reads as a nested block.
fn subagent_message(
    parent_tool_use_id: String,
    content: Option<&Vec<serde_json::Value>>,
) -> (StreamLineType, Option<String>) {
    let mut text = String::new();
    let mut tool_name: Option<String> = None;

    for block in content.into_iter().flatten() {
        match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "text" => {
                if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
            }
            "tool_use" => {
                if tool_name.is_none() {
                    tool_name = block.get("name").and_then(|n| n.as_str()).map(String::from);
                }
            }
            "tool_result" => {
                if tool_name.is_none() {
                    tool_name = Some("tool_result".to_string());
                }
            }
            _ => {}
        }
    }

    let display = if !text.is_empty() {
        Some(format!(
            "  subagent: {}",
            truncate_field(&text, MAX_TOOL_RESULT_DISPLAY)
        ))
    } else {
        tool_name
            .as_ref()
            .map(|n| format!("  subagent using tool: {n}"))
    };

    (
        StreamLineType::SubagentMessage {
            parent_tool_use_id,
            text,
            tool_name,
        },
        display,
    )
}

/// Parse a stdout line whose reader reported whether it is a whole record.
///
/// The parsing sink's half of the clip policy (see
/// [`crate::cli_process::Clip`]). A clipped line is a prefix of a record, not a
/// record, so it is never handed to `serde_json`: the non-JSON arm below would
/// classify it `Unknown` with no display and the record would leave no trace at
/// all — which is the same outcome as never having arrived, for a record that
/// did arrive and that the user watched the child produce.
///
/// So a clip is surfaced instead: `Unknown`, because nothing here knows what
/// the record was, but with a display that says a record was clipped and how
/// many bytes of it exist. An unclipped line is passed straight through, and
/// this function is then indistinguishable from [`parse_stream_line`].
pub fn parse_stream_line_bounded(
    line: &str,
    clip: Option<crate::cli_process::Clip>,
) -> (StreamLineType, Option<String>) {
    match clip {
        None => parse_stream_line(line),
        Some(clip) => {
            let kind = line
                .split_once("\"type\":\"")
                .and_then(|(_, rest)| rest.split_once('"'))
                .map(|(t, _)| t)
                .unwrap_or("unknown");
            (
                StreamLineType::Unknown,
                Some(format!(
                    "  [clipped] a `{kind}` record was cut at {} bytes and cannot be read",
                    clip.at_bytes()
                )),
            )
        }
    }
}

/// Parse a single stdout JSON line from Claude CLI stream-json format.
///
/// Returns a tuple of (StreamLineType, Option<display_string>).
/// The display string is a human-readable representation suitable for log output.
pub fn parse_stream_line(line: &str) -> (StreamLineType, Option<String>) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return (StreamLineType::Unknown, None);
    }

    let value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => {
            // Non-JSON line -- suppress display. With --verbose + stream-json,
            // Claude CLI emits both JSON events and plain-text duplicates.
            // We only display the parsed JSON events to prevent 5x duplication.
            return (StreamLineType::Unknown, None);
        }
    };

    let line_type = value.get("type").and_then(|t| t.as_str()).unwrap_or("");

    match line_type {
        "system" => {
            let subtype = value.get("subtype").and_then(|s| s.as_str()).unwrap_or("");
            if subtype == "init" {
                let model = value
                    .get("model")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let session_id = value
                    .get("session_id")
                    .and_then(|s| s.as_str())
                    .map(String::from);
                // CLI ≥ 2.1.111 may emit a `plugin_errors` array listing plugins
                // in the user's `.claude/plugins/` directory whose dependencies
                // failed to resolve. Accept both shapes seen in the wild:
                //  - array of strings (assumed most common)
                //  - array of objects with `name`/`reason` (fallback, joined)
                // Missing field -> empty vec (older CLI versions).
                let plugin_errors: Vec<String> = value
                    .get("plugin_errors")
                    .and_then(|pe| pe.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| {
                                if let Some(s) = v.as_str() {
                                    Some(s.to_string())
                                } else if let Some(obj) = v.as_object() {
                                    let name = obj
                                        .get("name")
                                        .and_then(|n| n.as_str())
                                        .unwrap_or("<unknown>");
                                    let reason = obj
                                        .get("reason")
                                        .and_then(|r| r.as_str())
                                        .unwrap_or("unknown reason");
                                    Some(format!("{name}: {reason}"))
                                } else {
                                    None
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let display = if plugin_errors.is_empty() {
                    format!("Session started ({model})")
                } else {
                    format!(
                        "Session started ({model}) — {} plugin error(s)",
                        plugin_errors.len()
                    )
                };
                (
                    StreamLineType::SystemInit {
                        model,
                        session_id,
                        plugin_errors,
                    },
                    Some(display),
                )
            } else if subtype == "task_started" {
                // P4: a Task/Workflow subagent launched. `tool_use_id` links it
                // to the parent Task tool call (fan-out tree reconstruction).
                let s = |k: &str| {
                    value
                        .get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                let subagent_type = s("subagent_type");
                let description = s("description");
                let display = format!("  subagent started: {description} ({subagent_type})");
                (
                    StreamLineType::TaskStarted {
                        task_id: s("task_id"),
                        tool_use_id: s("tool_use_id"),
                        subagent_type,
                        description,
                    },
                    Some(display),
                )
            } else if subtype == "task_notification" {
                // P4: subagent progress / completion + its own usage.
                let s = |k: &str| {
                    value
                        .get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                let usage = value.get("usage");
                let u = |k: &str| {
                    usage
                        .and_then(|o| o.get(k))
                        .and_then(serde_json::Value::as_u64)
                };
                let status = s("status");
                (
                    StreamLineType::TaskNotification {
                        task_id: s("task_id"),
                        tool_use_id: s("tool_use_id"),
                        status: status.clone(),
                        total_tokens: u("total_tokens"),
                        duration_ms: u("duration_ms"),
                    },
                    Some(format!("  subagent {status}")),
                )
            } else {
                (StreamLineType::Unknown, None)
            }
        }
        "assistant" => {
            let content = value.pointer("/message/content").and_then(|c| c.as_array());

            // P4 attribution: a non-null top-level `parent_tool_use_id` means this
            // message was produced by a SUBAGENT, not the root agent. Route it to
            // `SubagentMessage` so it never masquerades as root-agent output in the
            // legacy text channel / chat bubble. `null` (root agent) falls through.
            if let Some(parent) = subagent_parent_id(&value) {
                return subagent_message(parent, content);
            }

            match content {
                Some(blocks) => {
                    let mut first_type: Option<StreamLineType> = None;
                    let mut all_text = String::new();
                    let mut tool_display: Option<String> = None;

                    for block in blocks {
                        let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        match block_type {
                            "text" => {
                                let text = block
                                    .get("text")
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                if !all_text.is_empty() {
                                    all_text.push('\n');
                                }
                                all_text.push_str(&text);
                                if first_type.is_none() {
                                    first_type =
                                        Some(StreamLineType::AssistantText { text: text.clone() });
                                }
                            }
                            "tool_use" => {
                                let name = block
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("unknown")
                                    .to_string();
                                // Borrowed, never cloned: a `Write` input carries the
                                // whole file body, and only 500 chars of it are shown.
                                let input_json =
                                    block.get("input").unwrap_or(&serde_json::Value::Null);

                                // Special-case TodoWrite: parse the structured `todos` array
                                // so the chat can render a checklist instead of a truncated
                                // JSON preview. Falls through to the generic tool_use path
                                // if the input shape is unrecognized.
                                if name == "TodoWrite" {
                                    if let Some(items) = extract_todo_items(input_json) {
                                        let display =
                                            format!("> Plan updated: {} item(s)", items.len());
                                        if first_type.is_none() {
                                            first_type =
                                                Some(StreamLineType::AssistantTodoWrite { items });
                                            tool_display = Some(display);
                                        } else if tool_display.is_none() {
                                            tool_display = Some(display);
                                        }
                                        continue;
                                    }
                                }

                                let display = format!("> Using tool: {name}");
                                if first_type.is_none() {
                                    // Decode here, from the full value: the preview
                                    // below is a display string and is invalid JSON
                                    // once the cut appends `...`.
                                    first_type = Some(StreamLineType::AssistantToolUse {
                                        tool_use_id: str_field(block, "id"),
                                        file_path: decode_file_path(&name, input_json),
                                        protocol: decode_protocol_tool(&name, input_json),
                                        input_preview: bounded_json_preview(
                                            input_json,
                                            MAX_TOOL_INPUT_DISPLAY,
                                        ),
                                        tool_name: name,
                                    });
                                    tool_display = Some(display);
                                } else if tool_display.is_none() {
                                    tool_display = Some(display);
                                }
                            }
                            _ => {}
                        }
                    }

                    match first_type {
                        Some(ref st) => match st {
                            StreamLineType::AssistantText { .. } => {
                                let display = if all_text.is_empty() {
                                    None
                                } else {
                                    Some(all_text)
                                };
                                (first_type.unwrap(), display)
                            }
                            StreamLineType::AssistantToolUse { .. } => {
                                (first_type.unwrap(), tool_display)
                            }
                            StreamLineType::AssistantTodoWrite { .. } => {
                                (first_type.unwrap(), tool_display)
                            }
                            _ => (StreamLineType::Unknown, None),
                        },
                        None => (StreamLineType::Unknown, None),
                    }
                }
                None => (StreamLineType::Unknown, None),
            }
        }
        "user" => {
            // Check for tool_result content
            let content = value.pointer("/message/content").and_then(|c| c.as_array());

            // Same P4 attribution rule as the `assistant` arm: a subagent's
            // tool_results are not the root agent's tool_results.
            if let Some(parent) = subagent_parent_id(&value) {
                return subagent_message(parent, content);
            }

            if let Some(blocks) = content {
                for block in blocks {
                    let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if block_type == "tool_result" {
                        let preview = extract_tool_result_preview(block);
                        let truncated = truncate_field(&preview, MAX_TOOL_RESULT_DISPLAY);
                        let display = format!("  Tool result: {truncated}");
                        return (
                            StreamLineType::ToolResult {
                                tool_use_id: str_field(block, "tool_use_id"),
                                content_preview: preview,
                                is_error: block
                                    .get("is_error")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false),
                            },
                            Some(display),
                        );
                    }
                }
            }

            (StreamLineType::Unknown, None)
        }
        "result" => {
            let duration_ms = value.get("duration_ms").and_then(|d| d.as_u64());
            let total_cost_usd = value.get("total_cost_usd").and_then(|c| c.as_f64());
            let total_input_tokens = value.get("total_input_tokens").and_then(|t| t.as_u64());
            let total_output_tokens = value.get("total_output_tokens").and_then(|t| t.as_u64());
            // Prompt-cache token breakdown. Canonical location is the `usage`
            // object; fall back to top-level fields, and (per CLI 2.1.152) to the
            // nested `cache_creation` ephemeral breakdown when cache writes are
            // reported only there.
            let usage = value.get("usage");
            let cache_read_input_tokens = usage
                .and_then(|u| u.get("cache_read_input_tokens"))
                .or_else(|| value.get("cache_read_input_tokens"))
                .and_then(serde_json::Value::as_u64);
            let cache_creation_input_tokens = usage
                .and_then(|u| u.get("cache_creation_input_tokens"))
                .or_else(|| value.get("cache_creation_input_tokens"))
                .and_then(serde_json::Value::as_u64)
                .or_else(|| {
                    usage
                        .and_then(|u| u.get("cache_creation"))
                        .map(|cc| {
                            let m5 = cc
                                .get("ephemeral_5m_input_tokens")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(0);
                            let h1 = cc
                                .get("ephemeral_1h_input_tokens")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(0);
                            m5 + h1
                        })
                        .filter(|&n| n > 0)
                });
            let model = value
                .get("model")
                .and_then(|m| m.as_str())
                .map(String::from);
            let session_id = value
                .get("session_id")
                .and_then(|s| s.as_str())
                .map(String::from);
            // The terminal fact. `is_error` is the CLI's own verdict on the
            // turn; `subtype` names why (`error_max_turns`, …). Both were
            // dropped on the floor until 2026-08-25 — see `terminal_verdict`.
            let is_error = value
                .get("is_error")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let subtype = value
                .get("subtype")
                .and_then(|s| s.as_str())
                .map(String::from);
            // The CLI's own words for WHY the turn broke. Measured against the
            // captured corpus (3,680 logs, 2026-08-25): error results arrive as
            // `"subtype":"success","is_error":true` with the reason in `result`
            // ("You've hit your limit · resets 7pm") — the subtype alone says
            // nothing. Kept only on error, bounded, so the fact stays small.
            let error_text = if is_error {
                value
                    .get("result")
                    .and_then(|s| s.as_str())
                    .map(|s| s.chars().take(500).collect::<String>())
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            };

            let mut display = String::new();
            if is_error {
                display.push_str(&format!(
                    "Turn ended with error: {}",
                    error_text
                        .as_deref()
                        .or(subtype.as_deref())
                        .unwrap_or("unspecified")
                ));
            } else if let Some(ms) = duration_ms {
                let secs = ms as f64 / 1000.0;
                display.push_str(&format!("Completed in {secs:.1}s"));
            } else {
                display.push_str("Completed");
            }
            if let Some(cost) = total_cost_usd {
                display.push_str(&format!(" (cost: ${cost:.4})"));
            }

            (
                StreamLineType::Result {
                    duration_ms,
                    total_cost_usd,
                    total_input_tokens,
                    total_output_tokens,
                    cache_read_input_tokens,
                    cache_creation_input_tokens,
                    model,
                    session_id,
                    is_error,
                    subtype,
                    error_text,
                },
                Some(display),
            )
        }
        _ => {
            // No recognized stream type -- check if this is a raw protocol message
            // on stdout. Reuses the already-parsed Value to avoid a second parse.
            if let Some(_protocol_msg) = extract_protocol_message_from_value(&value) {
                // Return as AssistantText so the runner's protocol detection path
                // picks it up and dispatches it, using the original line as text.
                (
                    StreamLineType::AssistantText {
                        text: trimmed.to_string(),
                    },
                    None,
                )
            } else {
                (StreamLineType::Unknown, None)
            }
        }
    }
}

/// Parse a Claude `TodoWrite` tool input into a list of structured todo items.
///
/// Returns `None` if `todos` is missing or not an array — the caller falls
/// back to the generic tool_use path so the event still surfaces somewhere.
/// Items missing required fields are silently skipped (defensive vs. partial
/// emissions or future schema additions).
fn extract_todo_items(input: &serde_json::Value) -> Option<Vec<TodoItem>> {
    let arr = input.get("todos")?.as_array()?;
    let mut items = Vec::with_capacity(arr.len());
    for entry in arr {
        let content = match entry.get("content").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => continue,
        };
        let status = entry
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending")
            .to_string();
        // Claude emits camelCase `activeForm` over the wire; the field is
        // optional and only present while an item is in progress.
        let active_form = entry
            .get("activeForm")
            .or_else(|| entry.get("active_form"))
            .and_then(|v| v.as_str())
            .map(String::from);
        items.push(TodoItem {
            content,
            status,
            active_form,
        });
    }
    Some(items)
}

/// Extract a text preview from a tool_result content block.
fn extract_tool_result_preview(block: &serde_json::Value) -> String {
    // tool_result content can be a string or array of content blocks
    if let Some(content) = block.get("content") {
        if let Some(s) = content.as_str() {
            return s.to_string();
        }
        if let Some(arr) = content.as_array() {
            let mut parts = Vec::new();
            for item in arr {
                if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                    parts.push(text.to_string());
                }
            }
            return parts.join(" ");
        }
    }
    // Fallback: stringify the whole block
    block.to_string()
}

/// Helper: extract an optional string field from a JSON value.
fn str_field(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key).and_then(|f| f.as_str()).map(String::from)
}

/// Helper: extract a required string field, defaulting to "" if missing.
fn str_field_or(v: &serde_json::Value, key: &str, default: &str) -> String {
    v.get(key)
        .and_then(|f| f.as_str())
        .unwrap_or(default)
        .to_string()
}

/// Helper: extract an optional string array field from a JSON value.
fn str_array_field(v: &serde_json::Value, key: &str) -> Option<Vec<String>> {
    v.get(key).and_then(|f| {
        f.as_array().map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(String::from))
                .collect()
        })
    })
}

/// Protocol message parsers keyed by their JSON wrapper field name.
#[allow(clippy::type_complexity)]
const PROTOCOL_KEYS: &[(&str, fn(&serde_json::Value) -> Option<ProtocolMessage>)] = &[
    ("user_message", parse_user_message),
    ("persona_action", parse_persona_action),
    ("emit_event", parse_emit_event),
    ("agent_memory", parse_agent_memory),
    ("manual_review", parse_manual_review),
    ("raise_incident", parse_raise_incident),
    ("resolve_incident", parse_resolve_incident),
    ("kpi_measurement", parse_kpi_measurement),
    ("execution_flow", parse_execution_flow),
    ("knowledge_annotation", parse_knowledge_annotation),
    ("propose_improvement", parse_propose_improvement),
    // ADDED after cycle 1 measured it missing. `propose_backlog` was reachable
    // ONLY as an `AssistantToolUse` (`runner/mod.rs`'s `PROTOCOL_TOOLS`) — and
    // no MCP server exposes a tool of that name, so the model could never call
    // one. The prompt (`prompt/assemble.rs`) nevertheless documents it under
    // "Protocol Tools (Preferred Output Method)", so a model that looked for
    // the tool, failed to find it and fell back to writing the JSON as text hit
    // this table — which did not list the key. Two scans emitted a
    // well-formed `{"propose_backlog": {...}}` and produced no `[BACKLOG]` log
    // line and no `dev_ideas` row, because `extract_protocol_message` returned
    // `None` for a verb it had simply never been told about.
    ("propose_backlog", parse_propose_backlog),
];

/// Virtual protocol TOOL names, each mapped to the `PROTOCOL_KEYS` entry that
/// decodes its input. This is the second door into the same table: a model
/// that calls `propose_backlog` as a tool and one that writes
/// `{"propose_backlog": {...}}` as a line are decoded by the same function,
/// with the same defaults, so the two doors cannot drift.
const PROTOCOL_TOOL_ALIASES: &[(&str, &str)] = &[
    ("emit_memory", "agent_memory"),
    ("emit_message", "user_message"),
    ("emit_event", "emit_event"),
    ("request_review", "manual_review"),
    ("raise_incident", "raise_incident"),
    ("propose_backlog", "propose_backlog"),
];

/// Decode a virtual protocol-tool call from its FULL input value.
///
/// `None` when `tool_name` is not a protocol tool. Called by
/// `parse_stream_line` while it still holds the whole `input`; the runner reads
/// the result from `StreamLineType::AssistantToolUse::protocol` instead of
/// re-parsing the 500-char display preview, which is invalid JSON for any
/// payload over the cap.
pub fn decode_protocol_tool(tool_name: &str, input: &serde_json::Value) -> Option<ProtocolMessage> {
    let (_, key) = PROTOCOL_TOOL_ALIASES
        .iter()
        .find(|(tool, _)| *tool == tool_name)?;
    let (_, parser_fn) = PROTOCOL_KEYS.iter().find(|(k, _)| k == key)?;
    parser_fn(input)
}

fn parse_user_message(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::UserMessage {
        title: str_field(msg, "title"),
        content: str_field_or(msg, "content", ""),
        content_type: str_field(msg, "content_type"),
        priority: str_field(msg, "priority"),
        // Optional, additive lane override ("message" | "report"). Absent for
        // every model that has not been taught it; the dispatcher classifies.
        channel: str_field(msg, "channel"),
    })
}

fn parse_persona_action(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::PersonaAction {
        target: str_field_or(msg, "target", ""),
        action: str_field(msg, "action"),
        input: msg.get("input").cloned(),
    })
}

fn parse_emit_event(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::EmitEvent {
        // The line door documents `type`; the `emit_event` tool's input names
        // it `event_type`. One decoder serves both, so it reads either.
        event_type: str_field(msg, "event_type")
            .or_else(|| str_field(msg, "type"))
            .unwrap_or_default(),
        data: msg.get("data").cloned(),
    })
}

fn parse_agent_memory(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::AgentMemory {
        title: str_field_or(msg, "title", ""),
        content: str_field_or(msg, "content", ""),
        category: str_field(msg, "category"),
        importance: msg
            .get("importance")
            .and_then(|v| v.as_i64())
            .map(|n| n as i32),
        tags: str_array_field(msg, "tags"),
    })
}

fn parse_manual_review(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    let decisions = msg.get("decisions").and_then(|v| v.as_array()).cloned();
    Some(ProtocolMessage::ManualReview {
        title: str_field_or(msg, "title", ""),
        description: str_field(msg, "description"),
        severity: str_field(msg, "severity"),
        context_data: str_field(msg, "context_data"),
        suggested_actions: str_array_field(msg, "suggested_actions"),
        decisions,
    })
}

fn parse_raise_incident(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::RaiseIncident {
        title: str_field_or(msg, "title", ""),
        detail: str_field(msg, "detail"),
        severity: str_field(msg, "severity"),
        kind: str_field(msg, "kind"),
    })
}

fn parse_resolve_incident(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::ResolveIncident {
        id: str_field_or(msg, "id", ""),
        note: str_field(msg, "note"),
    })
}

fn parse_kpi_measurement(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::KpiMeasurement {
        kpi_id: str_field_or(msg, "kpi_id", ""),
        value: msg.get("value").and_then(|v| v.as_f64())?,
        evidence: str_field(msg, "evidence"),
    })
}

fn parse_execution_flow(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    let flows = msg.get("flows").cloned().unwrap_or(serde_json::Value::Null);
    Some(ProtocolMessage::ExecutionFlow { flows })
}

fn parse_knowledge_annotation(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::KnowledgeAnnotation {
        scope: str_field_or(msg, "scope", "persona"),
        note: str_field_or(msg, "note", ""),
        confidence: msg.get("confidence").and_then(|v| v.as_f64()),
    })
}

/// Parse a `propose_backlog` block. Field names and the 1–5 scales match the
/// prompt's documented input shape verbatim
/// (`prompt/assemble.rs`, "### propose_backlog"). Both doors decode through
/// this one function (the tool door via `decode_protocol_tool`), so they cannot
/// drift into producing different rows from the same JSON.
///
/// A block with no usable `title` still parses; the dispatcher drops it with an
/// explicit `[BACKLOG] propose_backlog dropped — empty title` log
/// (`engine/dispatch.rs`), which is a visible outcome rather than a silent one.
/// Parse the OPTIONAL execution plan a backlog filing carries, from the
/// enclosing payload's `plan` key.
///
/// Shared by both producers that ask for one — the `propose_backlog` protocol
/// verb and the Idea Scanner's `scan_idea` line — so the two cannot drift into
/// accepting different shapes of the same contract.
///
/// **Every failure mode here drops the PLAN and keeps the FILING.** A filing
/// that arrives with a broken optional key is still a filing: losing a
/// persona's finding because it mis-shaped one object is strictly worse than
/// an unplanned item, which the door already grades `draft`
/// (`IdeaDraft::completeness`). The tolerances, each measured against what
/// models actually emit:
///
/// - no `plan` key at all → `None`, silently. Not every filer can plan;
/// - `plan` as the documented ARRAY of steps, or as the object the type itself
///   serialises to (`{"steps": [...]}`) — a model that has seen the Rust shape
///   reaches for the latter;
/// - `plan` as anything else (a string, a number, an object with no `steps`)
///   → dropped with a warning naming the item;
/// - a step with no usable `action` is skipped — a step that names no change
///   is not a step;
/// - a step with no `files` keeps its place with an empty scope. It is not
///   silently fine: `IdeaPlan::is_actionable` is false for it, so the item is
///   stored `draft` and cannot become work until something completes it.
///   Dropping the whole plan here would discard the steps that DID name files,
///   which is the input the wave computation needs;
/// - `done_when` is read from either spelling (`done_when` / `doneWhen`);
/// - `n` is IGNORED as given and renumbered from array position. The array
///   order is the execution order (`PlanStep::n`), so a model that numbers its
///   steps 1,3,2 has contradicted itself and position is the survivable half.
pub fn parse_idea_plan(msg: &serde_json::Value) -> Option<IdeaPlan> {
    let raw = msg.get("plan")?;
    let steps_raw = match raw {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(obj) => match obj.get("steps").and_then(|s| s.as_array()) {
            Some(items) => items,
            None => {
                tracing::warn!(
                    "Backlog filing carried a `plan` object with no `steps` array; plan dropped, item kept"
                );
                return None;
            }
        },
        _ => {
            tracing::warn!(
                "Backlog filing carried a `plan` that is neither an array nor an object; plan dropped, item kept"
            );
            return None;
        }
    };

    let mut steps: Vec<PlanStep> = Vec::new();
    for item in steps_raw {
        let Some(action) = str_field(item, "action")
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
        else {
            continue;
        };
        let mut files = str_array_field(item, "files").unwrap_or_default();
        files.retain(|f| !f.trim().is_empty());
        let done_when = str_field(item, "done_when")
            .or_else(|| str_field(item, "doneWhen"))
            .map(|d| d.trim().to_string())
            .unwrap_or_default();
        steps.push(PlanStep {
            n: (steps.len() + 1) as u32,
            action,
            files,
            done_when,
        });
    }

    if steps.is_empty() {
        tracing::warn!(
            "Backlog filing carried a `plan` with no usable step; plan dropped, item kept"
        );
        return None;
    }
    Some(IdeaPlan { steps })
}

fn parse_propose_backlog(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::ProposeBacklog {
        plan: parse_idea_plan(msg),
        title: str_field_or(msg, "title", "Backlog item"),
        description: str_field(msg, "description"),
        category: str_field(msg, "category"),
        impact: int_field(msg, "impact"),
        effort: int_field(msg, "effort"),
        risk: int_field(msg, "risk"),
        // `"platform"` when the item is about the Personas app itself rather
        // than the persona's own repo. Absent is `project`, so nothing an
        // older model emits changes meaning.
        target: str_field(msg, "target"),
        // G41 — the goal this finding serves. `goal` is the documented key;
        // `goalId` / `goal_id` are accepted because a model that has just read
        // a goal list printed with ids will reach for either.
        goal: str_field(msg, "goal")
            .or_else(|| str_field(msg, "goalId"))
            .or_else(|| str_field(msg, "goal_id")),
    })
}

/// Helper: extract an optional `i32` field. Tolerates a number written as a
/// JSON string (`"impact": "4"`), which models do often enough that refusing
/// it would drop otherwise-good items.
fn int_field(v: &serde_json::Value, key: &str) -> Option<i32> {
    let f = v.get(key)?;
    f.as_i64()
        .or_else(|| f.as_str()?.trim().parse::<i64>().ok())
        .map(|n| n as i32)
}

fn parse_propose_improvement(msg: &serde_json::Value) -> Option<ProtocolMessage> {
    Some(ProtocolMessage::ProposeImprovement {
        section: str_field_or(msg, "section", "instructions"),
        rationale: str_field_or(msg, "rationale", ""),
        current_excerpt: str_field(msg, "current_excerpt"),
        proposed_replacement: str_field_or(msg, "proposed_replacement", ""),
        confidence: msg
            .get("confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.5),
        evidence: str_field(msg, "evidence"),
    })
}

/// Check if a trimmed line is a known protocol JSON message.
///
/// Returns the parsed protocol message, or None if not a protocol message
/// or if parsing fails. Prefer `extract_protocol_message_from_value` when
/// the caller already has a parsed `serde_json::Value` to avoid redundant
/// deserialization.
#[allow(dead_code)]
pub fn extract_protocol_message(line: &str) -> Option<ProtocolMessage> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Fast prefix check before parsing: only deserialize if a known key is likely present
    let has_prefix = PROTOCOL_KEYS.iter().any(|&(key, _)| {
        trimmed.starts_with(&format!("{{\"{key}\":"))
            || trimmed.starts_with(&format!("{{\"{key}\" :"))
    });
    if !has_prefix {
        return None;
    }

    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    extract_protocol_message_from_value(&value)
}

/// Extract a protocol message from an already-parsed JSON value.
///
/// Use this when the caller already has a parsed `serde_json::Value` (e.g.,
/// from `parse_stream_line`) to avoid a redundant `serde_json::from_str`.
pub fn extract_protocol_message_from_value(value: &serde_json::Value) -> Option<ProtocolMessage> {
    for &(key, parser_fn) in PROTOCOL_KEYS {
        if let Some(msg) = value.get(key) {
            return parser_fn(msg);
        }
    }
    None
}

/// Scan accumulated assistant text for execution_flow JSON and return raw JSON string.
pub fn extract_execution_flows(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("{\"execution_flow\":")
            || trimmed.starts_with("{\"execution_flow\" :")
        {
            // Validate it's parseable JSON before returning
            if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Parse the outcome_assessment JSON from accumulated assistant text.
///
/// Returns `Some((accomplished, summary, business_outcome))` if found,
/// `None` otherwise. `business_outcome` is the LLM's self-rated value
/// delivery (`value_delivered`, `no_input_available`, `precondition_failed`,
/// `partial`); it is optional in the protocol — older personas that don't
/// emit it yield `None` and the runner keeps the column at its
/// `'unknown'` default.
pub fn parse_outcome_assessment(text: &str) -> Option<(bool, String, Option<String>)> {
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with("{\"outcome_assessment\":")
            || trimmed.starts_with("{\"outcome_assessment\" :")
        {
            let wrapper: serde_json::Value = serde_json::from_str(trimmed).ok()?;
            let msg = wrapper.get("outcome_assessment")?;
            let accomplished = msg.get("accomplished")?.as_bool()?;
            let summary = msg
                .get("summary")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let business_outcome = msg
                .get("business_outcome")
                .and_then(|s| s.as_str())
                .filter(|s| {
                    matches!(
                        *s,
                        "value_delivered"
                            | "no_input_available"
                            | "precondition_failed"
                            | "partial"
                    )
                })
                .map(|s| s.to_string());
            return Some((accomplished, summary, business_outcome));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Utility functions
// ---------------------------------------------------------------------------

/// Message stored on an execution whose stream ended without a `result` line.
/// Stable machine token in parentheses so dashboards and the healing
/// classifier can key on it while the prose changes.
pub const MISSING_TERMINAL_EVENT_MESSAGE: &str =
    "Stream ended without a result line (missing_terminal_event)";

/// What the stream's terminal fact says about the turn — computed from
/// `ExecutionMetrics` after the process exits, consumed by the runner BEFORE
/// it looks at the exit code.
///
/// The three arms are deliberately not a bool: a missing fact is a different
/// situation from a negative one, and the runner treats them differently
/// (Incomplete vs Failed).
#[derive(Debug, Clone, PartialEq)]
pub enum TerminalVerdict {
    /// A `result` line arrived and `is_error` was false.
    Clean,
    /// A `result` line arrived and the CLI reported the turn broke. `text` is
    /// the CLI's own reason (from the `result` field); `subtype` is only
    /// trustworthy when it names an `error_*` token — the corpus shows real
    /// errors arriving as `subtype: "success"` with `is_error: true`.
    ErrorReported {
        subtype: Option<String>,
        text: Option<String>,
    },
    /// No `result` line was seen. The exit code alone cannot prove the turn
    /// finished (killed mid-flight, truncated pipe, CLI crash after the last
    /// message).
    MissingTerminalFact,
}

/// Fold the result-line facts accumulated in `metrics` into one verdict.
pub fn terminal_verdict(metrics: &ExecutionMetrics) -> TerminalVerdict {
    if !metrics.result_seen {
        return TerminalVerdict::MissingTerminalFact;
    }
    if metrics.result_is_error {
        return TerminalVerdict::ErrorReported {
            subtype: metrics.result_subtype.clone(),
            text: metrics.result_error_text.clone(),
        };
    }
    TerminalVerdict::Clean
}

/// User-facing error text for an `is_error: true` result line, keyed on the
/// CLI's subtype so `error_max_turns` stops reading like a silent success.
/// The subtype token is kept verbatim in parentheses for classifiers.
pub fn terminal_error_message(subtype: Option<&str>, text: Option<&str>) -> String {
    // The CLI's own reason first — that is what the corpus shows carrying the
    // information ("You've hit your limit · resets 7pm"). An `error_*` subtype
    // token is appended verbatim for classifiers; `"success"` is not, because
    // on an error result it is noise (measured 2026-08-25: every captured
    // error result carried subtype "success").
    let named_subtype = subtype.filter(|s| s.starts_with("error_"));
    match (text, named_subtype) {
        (Some(t), Some(s)) => format!("Claude reported: {t} ({s})"),
        (Some(t), None) => format!("Claude reported: {t}"),
        (None, Some("error_max_turns")) => {
            "Turn limit reached before the task finished (error_max_turns)".to_string()
        }
        (None, Some("error_during_execution")) => {
            "Claude reported an error during execution (error_during_execution)".to_string()
        }
        (None, Some(other)) => format!("Claude reported the turn ended with an error ({other})"),
        (None, None) => "Claude reported the turn ended with an error".to_string(),
    }
}

/// Update accumulated execution metrics from a Result stream line.
pub fn update_metrics_from_result(metrics: &mut ExecutionMetrics, line_type: &StreamLineType) {
    if let StreamLineType::Result {
        total_cost_usd,
        total_input_tokens,
        total_output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens,
        model,
        session_id,
        is_error,
        subtype,
        error_text,
        ..
    } = line_type
    {
        metrics.result_seen = true;
        metrics.result_is_error = *is_error;
        metrics.result_subtype = subtype.clone();
        metrics.result_error_text = error_text.clone();
        if let Some(cost) = total_cost_usd {
            metrics.cost_usd = *cost;
        }
        if let Some(input) = total_input_tokens {
            metrics.input_tokens = *input;
        }
        if let Some(output) = total_output_tokens {
            metrics.output_tokens = *output;
        }
        if let Some(cr) = cache_read_input_tokens {
            metrics.cache_read_tokens = *cr;
        }
        if let Some(cc) = cache_creation_input_tokens {
            metrics.cache_creation_tokens = *cc;
        }
        if let Some(ref m) = model {
            metrics.model_used = Some(m.clone());
        }
        if let Some(ref sid) = session_id {
            metrics.session_id = Some(sid.clone());
        }
    }
}

/// Token usage of one streamed assistant message, as the CLI reported it on
/// the `assistant` line's `message.usage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MessageUsage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_creation: u64,
}

/// The fields of an `assistant` line [`StreamUsageTally::observe_line`] reads.
/// Every other key, `message.content` above all, is skipped unbuilt.
#[derive(Deserialize)]
struct UsageProbe {
    #[serde(rename = "type", default)]
    kind: Option<serde_json::Value>,
    #[serde(default)]
    parent_tool_use_id: Option<serde_json::Value>,
    #[serde(default)]
    message: Option<UsageProbeMessage>,
}

#[derive(Deserialize)]
struct UsageProbeMessage {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    model: Option<serde_json::Value>,
    #[serde(default)]
    usage: Option<serde_json::Value>,
}

/// Running record of what a CLI stream spent BEFORE its `result` line.
///
/// Cost and tokens used to come only from the final `result` line, which a
/// killed, timed-out or crashed run never emits, so every such run recorded
/// `$0.0000` and no tokens and read like a free crash. Every `assistant` line
/// already carries `message.usage`; this tallies it so the record can say what
/// the run actually consumed and how far it got.
///
/// The CLI repeats one message across several `assistant` lines (one per
/// content block), each carrying that message's usage, so usage is keyed by
/// `message.id` and the latest report per id wins rather than being summed.
#[derive(Debug, Default)]
pub struct StreamUsageTally {
    by_message: HashMap<String, MessageUsage>,
    root_turns: std::collections::HashSet<String>,
    model: Option<String>,
}

impl StreamUsageTally {
    /// Observe one raw stdout line. Anything that is not an `assistant` line
    /// with a message id is ignored, so it is safe to feed every line.
    pub fn observe_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.contains("\"assistant\"") {
            return;
        }
        // Typed, so `message.content` (the model's whole reply, a Write's whole
        // file body) is skipped by the deserializer instead of being built
        // into a `Value` tree a second time: `parse_stream_line` has already
        // parsed this same line once. Measured 2026-10-19, release, 57 KB
        // `Write` line: 49-51 us as a `Value`, 28-30 us typed; 151 B line
        // 1.5 us -> 0.48 us. The small fields stay `Value` so a field of an
        // unexpected type reads as absent, exactly as `as_str`/`as_u64` did.
        let Ok(line) = serde_json::from_str::<UsageProbe>(trimmed) else {
            return;
        };
        if line.kind.as_ref().and_then(|t| t.as_str()) != Some("assistant") {
            return;
        }
        let Some(message) = line.message else {
            return;
        };
        let Some(id) = message.id.as_ref().and_then(|i| i.as_str()) else {
            return;
        };
        let is_subagent = line
            .parent_tool_use_id
            .as_ref()
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        if !is_subagent {
            self.root_turns.insert(id.to_string());
        }
        if let Some(m) = message.model.as_ref().and_then(|m| m.as_str()) {
            if !m.is_empty() && m != "<synthetic>" {
                self.model = Some(m.to_string());
            }
        }
        if let Some(usage) = message.usage.as_ref() {
            let n = |k: &str| {
                usage
                    .get(k)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            };
            self.by_message.insert(
                id.to_string(),
                MessageUsage {
                    input: n("input_tokens"),
                    output: n("output_tokens"),
                    cache_read: n("cache_read_input_tokens"),
                    cache_creation: n("cache_creation_input_tokens"),
                },
            );
        }
    }

    /// Distinct root-agent assistant messages seen: how many turns the run
    /// took. Subagent messages are not the run's own turns.
    pub fn assistant_turns(&self) -> usize {
        self.root_turns.len()
    }

    /// The model the stream reported, when any assistant line named one.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn totals(&self) -> MessageUsage {
        self.by_message
            .values()
            .fold(MessageUsage::default(), |acc, u| MessageUsage {
                input: acc.input + u.input,
                output: acc.output + u.output,
                cache_read: acc.cache_read + u.cache_read,
                cache_creation: acc.cache_creation + u.cache_creation,
            })
    }
}

/// When the stream ended without its `result` line, fill tokens and an
/// ESTIMATED cost from the streamed per-message usage. Returns the estimated
/// cost when it did so, `None` when the CLI's own figures stand (a `result`
/// line arrived) or there was nothing to estimate from.
///
/// Pricing goes through the same model price table the execution preview
/// uses (`cost::estimate_*_cost`). Cache reads are priced at a tenth of the
/// input rate and cache writes at the input rate plus a quarter, the
/// provider's published cache multipliers. It is an estimate and the caller
/// must say so where it records it.
pub fn backfill_metrics_from_stream(
    metrics: &mut ExecutionMetrics,
    tally: &StreamUsageTally,
    fallback_model: Option<&str>,
) -> Option<f64> {
    if metrics.result_seen {
        return None;
    }
    let t = tally.totals();
    if t.input + t.output + t.cache_read + t.cache_creation == 0 {
        return None;
    }
    let model = tally
        .model()
        .map(str::to_string)
        .or_else(|| metrics.model_used.clone())
        .or_else(|| fallback_model.map(str::to_string))
        .unwrap_or_default();
    let input_rate_cost = |tokens: u64| crate::cost::estimate_input_cost(tokens, &model);
    let cost = input_rate_cost(t.input)
        + input_rate_cost(t.cache_read) * 0.1
        + input_rate_cost(t.cache_creation) * 1.25
        + crate::cost::estimate_output_cost(t.output, &model);
    metrics.input_tokens = t.input;
    metrics.output_tokens = t.output;
    metrics.cache_read_tokens = t.cache_read;
    metrics.cache_creation_tokens = t.cache_creation;
    metrics.cost_usd = cost;
    if metrics.model_used.is_none() && !model.is_empty() {
        metrics.model_used = Some(model);
    }
    Some(cost)
}

/// Check if stderr text indicates a session/usage limit error.
///
/// Deliberately does NOT match plain "rate limit" / "too many requests":
/// those are transient 429s that `error_taxonomy::classify_error` routes to
/// `ErrorCategory::RateLimit` (auto-retried with backoff). This function flags
/// only account-level usage caps, which set `session_limit_reached` and take
/// the `SessionLimit` healing path.
pub fn is_session_limit_error(stderr: &str) -> bool {
    mentions_usage_limit(&stderr.to_lowercase())
}

/// The ONE usage-limit vocabulary shared by [`is_session_limit_error`] and
/// [`parse_usage_limit`] (they drifted apart twice). `hit your limit` is the
/// CLI's captured plan-cap wording ("You've hit your limit · resets 7pm");
/// the curly-apostrophe form is irrelevant because the match starts after it.
/// Takes already-lowercased text.
fn mentions_usage_limit(lower: &str) -> bool {
    const TOKENS: &[&str] = &[
        "usage limit",
        "weekly limit",
        "hour limit",
        "session limit",
        "quota exceeded",
        "hit your limit",
    ];
    TOKENS.iter().any(|t| lower.contains(t))
}

/// Parse provider usage-limit details (scope + reset time) from an error text.
///
/// Recognized shapes, all observed from the Claude Code CLI / Anthropic API:
/// - `Claude AI usage limit reached|1736187600` — pipe-delimited unix reset ts
/// - `5-hour limit reached ∙ resets 3am` / `usage limit reached` — window, no
///   parseable timestamp (callers fall back to "now + 5h")
/// - `weekly limit reached` / any limit message mentioning "week" — weekly cap
///
/// Returns `None` when the text doesn't look like a usage-limit error at all.
pub fn parse_usage_limit(text: &str) -> Option<personas_core::error_taxonomy::UsageLimitInfo> {
    use personas_core::error_taxonomy::{UsageLimitInfo, UsageLimitScope};

    let lower = text.to_lowercase();
    // `quota exceeded` added 2026-08-16. `is_session_limit_error`, three lines
    // up in this same file, has always included it; this function did not — and
    // that single phrase is the difference between a durable `RetryAt` scheduled
    // at the provider's own reset time (20 live retries, 50% success) and
    // `CreateIssue` forever.
    //
    // Two predicates over the same vocabulary, adjacent in one file, disagreeing
    // by one token. This is the leaf's whole thesis in miniature: the recovery a
    // failure gets is decided by which predicate happened to see it.
    let mentions_limit = mentions_usage_limit(&lower);
    if !mentions_limit {
        return None;
    }

    let scope = if lower.contains("week") {
        UsageLimitScope::Weekly
    } else {
        UsageLimitScope::Window
    };

    // Extract a unix reset timestamp from the classic pipe format (a `|`
    // immediately followed by a 9-12 digit run), falling back to the
    // "resets at <rfc3339>" phrasing the runner itself persists in
    // error_message — that makes the stored message round-trippable when
    // healing analysis re-parses it later.
    let from_pipe = text.split('|').skip(1).filter_map(|chunk| {
        let digits: String = chunk.chars().take_while(|c| c.is_ascii_digit()).collect();
        if (9..=12).contains(&digits.len()) {
            digits.parse::<i64>().ok()
        } else {
            None
        }
    });
    // Case-sensitive on purpose: this matches the runner's own persisted
    // wording, and indexing `text` with an index from `lower` would be
    // unsound (lowercasing can shift byte offsets).
    let from_rfc3339 = text.find("resets at ").and_then(|idx| {
        let token = text[idx + "resets at ".len()..].split_whitespace().next()?;
        chrono::DateTime::parse_from_rfc3339(token)
            .ok()
            .map(|ts| ts.timestamp())
    });
    let resets_at = from_pipe
        .chain(from_rfc3339)
        .filter_map(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .find(|ts| {
            // Garbage guard: only trust timestamps in the future and within
            // 8 days (covers the weekly cap plus slack).
            let now = chrono::Utc::now();
            *ts > now && *ts < now + chrono::Duration::days(8)
        });

    Some(UsageLimitInfo { scope, resets_at })
}

/// Count tool usage occurrences from a list of parsed stream line types.
///
/// `AssistantTodoWrite` is counted as the synthetic tool name `"TodoWrite"`
/// so usage stats stay accurate after the parser stops routing it through the
/// generic `AssistantToolUse` path.
pub fn count_tool_usage(lines: &[StreamLineType]) -> HashMap<String, u32> {
    let mut counts = HashMap::new();
    for line in lines {
        match line {
            StreamLineType::AssistantToolUse { tool_name, .. } => {
                *counts.entry(tool_name.clone()).or_insert(0) += 1;
            }
            StreamLineType::AssistantTodoWrite { .. } => {
                *counts.entry("TodoWrite".to_string()).or_insert(0) += 1;
            }
            _ => {}
        }
    }
    counts
}

// =============================================================================
// File change extraction from tool_use events
// =============================================================================

/// Type of file change detected from a tool use event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileChangeType {
    Read,
    Write,
    Edit,
}

/// A file change extracted from a tool use event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub change_type: FileChangeType,
}

/// The kind of file change a tool makes, or `None` if it is not a file tool.
pub fn file_change_type(tool_name: &str) -> Option<FileChangeType> {
    match tool_name {
        "Read" | "read" | "read_file" => Some(FileChangeType::Read),
        "Write" | "write" | "write_file" | "create_file" => Some(FileChangeType::Write),
        "Edit" | "edit" | "edit_file" | "MultiEdit" | "multi_edit" => Some(FileChangeType::Edit),
        "NotebookEdit" | "notebook_edit" => Some(FileChangeType::Edit),
        _ => None,
    }
}

/// The target path of a file tool, read from its FULL input value.
///
/// Called by `parse_stream_line` while it holds the whole `input`. The display
/// preview cannot serve: keys serialize sorted, so a Write prints `content`
/// before `file_path`, and the 500-char cut removes the path.
fn decode_file_path(tool_name: &str, input: &serde_json::Value) -> Option<String> {
    file_change_type(tool_name)?;
    input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(|p| p.as_str())
        .filter(|p| !p.is_empty())
        .map(String::from)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod file_change_tests {
    use super::*;

    fn decode(tool_name: &str, input: &str) -> Option<String> {
        decode_file_path(tool_name, &serde_json::from_str(input).unwrap())
    }

    #[test]
    fn test_decode_edit() {
        let input = r#"{"file_path":"/src/main.rs","old_string":"foo","new_string":"bar"}"#;
        assert_eq!(decode("Edit", input).as_deref(), Some("/src/main.rs"));
        assert_eq!(file_change_type("Edit"), Some(FileChangeType::Edit));
    }

    #[test]
    fn test_decode_write() {
        let input = r#"{"file_path":"/new.txt","content":"hello"}"#;
        assert_eq!(decode("Write", input).as_deref(), Some("/new.txt"));
        assert_eq!(file_change_type("Write"), Some(FileChangeType::Write));
    }

    #[test]
    fn test_decode_read_with_path_key() {
        assert_eq!(
            decode("Read", r#"{"path":"/readme.md"}"#).as_deref(),
            Some("/readme.md")
        );
        assert_eq!(file_change_type("Read"), Some(FileChangeType::Read));
    }

    #[test]
    fn test_decode_unknown_tool() {
        assert!(decode("Bash", r#"{"command":"ls","path":"/x"}"#).is_none());
    }

    #[test]
    fn test_decode_no_or_empty_path() {
        assert!(decode("Edit", r#"{"old":"a","new":"b"}"#).is_none());
        assert!(decode("Edit", r#"{"file_path":""}"#).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_system_init() {
        let line = r#"{"type":"system","subtype":"init","model":"claude-sonnet-4-20250514","session_id":"sess-123"}"#;
        let (st, display) = parse_stream_line(line);

        match st {
            StreamLineType::SystemInit {
                model,
                session_id,
                plugin_errors,
            } => {
                assert_eq!(model, "claude-sonnet-4-20250514");
                assert_eq!(session_id, Some("sess-123".to_string()));
                assert!(
                    plugin_errors.is_empty(),
                    "older CLI init events without plugin_errors must parse as empty vec"
                );
            }
            _ => panic!("Expected SystemInit, got {st:?}"),
        }
        assert_eq!(
            display,
            Some("Session started (claude-sonnet-4-20250514)".to_string())
        );
    }

    #[test]
    fn test_parse_system_init_with_plugin_errors_string_array() {
        let line = r#"{"type":"system","subtype":"init","model":"claude-sonnet-4","session_id":"s1","plugin_errors":["foo-plugin: unsatisfied dep","bar-plugin: missing manifest"]}"#;
        let (st, display) = parse_stream_line(line);

        match st {
            StreamLineType::SystemInit { plugin_errors, .. } => {
                assert_eq!(plugin_errors.len(), 2);
                assert_eq!(plugin_errors[0], "foo-plugin: unsatisfied dep");
                assert_eq!(plugin_errors[1], "bar-plugin: missing manifest");
            }
            _ => panic!("Expected SystemInit, got {st:?}"),
        }
        assert_eq!(
            display,
            Some("Session started (claude-sonnet-4) — 2 plugin error(s)".to_string())
        );
    }

    #[test]
    fn test_parse_system_init_with_plugin_errors_object_array() {
        // Fallback shape: CLI may emit objects with name/reason fields.
        let line = r#"{"type":"system","subtype":"init","model":"claude-opus-4","session_id":"s2","plugin_errors":[{"name":"foo","reason":"dep missing"},{"name":"bar","reason":"bad manifest"}]}"#;
        let (st, _) = parse_stream_line(line);

        match st {
            StreamLineType::SystemInit { plugin_errors, .. } => {
                assert_eq!(plugin_errors.len(), 2);
                assert_eq!(plugin_errors[0], "foo: dep missing");
                assert_eq!(plugin_errors[1], "bar: bad manifest");
            }
            _ => panic!("Expected SystemInit, got {st:?}"),
        }
    }

    #[test]
    fn test_parse_assistant_text() {
        let line =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hello world"}]}}"#;
        let (st, display) = parse_stream_line(line);

        match st {
            StreamLineType::AssistantText { text } => {
                assert_eq!(text, "Hello world");
            }
            _ => panic!("Expected AssistantText, got {st:?}"),
        }
        assert_eq!(display, Some("Hello world".to_string()));
    }

    #[test]
    fn test_parse_assistant_tool_use() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"read_file","id":"t1","input":{}}]}}"#;
        let (st, display) = parse_stream_line(line);

        match st {
            StreamLineType::AssistantToolUse {
                tool_name,
                input_preview,
                ..
            } => {
                assert_eq!(tool_name, "read_file");
                assert_eq!(input_preview, "{}");
            }
            _ => panic!("Expected AssistantToolUse, got {st:?}"),
        }
        assert_eq!(display, Some("> Using tool: read_file".to_string()));
    }

    #[test]
    fn test_parse_assistant_todowrite() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"TodoWrite","id":"t1","input":{"todos":[{"content":"Read parser.rs","status":"completed","activeForm":"Reading parser.rs"},{"content":"Add TodoWrite parsing","status":"in_progress","activeForm":"Adding TodoWrite parsing"},{"content":"Wire UI panel","status":"pending"}]}}]}}"#;
        let (st, display) = parse_stream_line(line);

        match st {
            StreamLineType::AssistantTodoWrite { items } => {
                assert_eq!(items.len(), 3);
                assert_eq!(items[0].content, "Read parser.rs");
                assert_eq!(items[0].status, "completed");
                assert_eq!(items[0].active_form.as_deref(), Some("Reading parser.rs"));
                assert_eq!(items[1].status, "in_progress");
                assert_eq!(items[2].status, "pending");
                assert!(items[2].active_form.is_none());
            }
            _ => panic!("Expected AssistantTodoWrite, got {st:?}"),
        }
        assert_eq!(display, Some("> Plan updated: 3 item(s)".to_string()));

        // count_tool_usage should record TodoWrite occurrences.
        let counts = count_tool_usage(&[
            StreamLineType::AssistantTodoWrite { items: vec![] },
            StreamLineType::AssistantTodoWrite { items: vec![] },
        ]);
        assert_eq!(counts.get("TodoWrite"), Some(&2));
    }

    #[test]
    fn test_parse_assistant_todowrite_falls_back_when_shape_unknown() {
        // Missing `todos` key — parser must fall through to the generic
        // tool_use path so the event still surfaces.
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"TodoWrite","id":"t1","input":{"unexpected":"shape"}}]}}"#;
        let (st, _display) = parse_stream_line(line);

        match st {
            StreamLineType::AssistantToolUse { tool_name, .. } => {
                assert_eq!(tool_name, "TodoWrite");
            }
            other => panic!("Expected fallback AssistantToolUse, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_result_with_metrics() {
        let line = r#"{"type":"result","duration_ms":5200,"total_cost_usd":0.0123,"total_input_tokens":1500,"total_output_tokens":800,"usage":{"cache_read_input_tokens":1200,"cache_creation_input_tokens":300},"model":"claude-sonnet-4-20250514","session_id":"sess-456"}"#;
        let (st, display) = parse_stream_line(line);

        match st {
            StreamLineType::Result {
                duration_ms,
                total_cost_usd,
                total_input_tokens,
                total_output_tokens,
                cache_read_input_tokens,
                cache_creation_input_tokens,
                model,
                session_id,
                is_error,
                subtype,
                error_text,
            } => {
                assert!(!is_error);
                assert_eq!(subtype, None);
                assert_eq!(error_text, None);
                assert_eq!(duration_ms, Some(5200));
                assert_eq!(total_cost_usd, Some(0.0123));
                assert_eq!(total_input_tokens, Some(1500));
                assert_eq!(total_output_tokens, Some(800));
                assert_eq!(cache_read_input_tokens, Some(1200));
                assert_eq!(cache_creation_input_tokens, Some(300));
                assert_eq!(model, Some("claude-sonnet-4-20250514".to_string()));
                assert_eq!(session_id, Some("sess-456".to_string()));
            }
            _ => panic!("Expected Result, got {st:?}"),
        }
        let disp = display.unwrap();
        assert!(disp.contains("Completed in 5.2s"));
        assert!(disp.contains("cost: $0.0123"));
    }

    #[test]
    fn test_parse_tool_result() {
        let line = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"File contents here: some data"}]}}"#;
        let (st, display) = parse_stream_line(line);

        match st {
            StreamLineType::ToolResult {
                content_preview, ..
            } => {
                assert_eq!(content_preview, "File contents here: some data");
            }
            _ => panic!("Expected ToolResult, got {st:?}"),
        }
        let disp = display.unwrap();
        assert!(disp.starts_with("  Tool result: "));
    }

    /// A failed tool call (`is_error: true` on the `tool_result` block) must
    /// reach the runner as a failure, not as an indistinguishable success.
    #[test]
    fn test_parse_tool_result_carries_is_error() {
        // Captured CLI bytes, not an invented envelope (model-output-streaming.md
        // §9.2): one failed call, one explicit success, one success with
        // `is_error` absent.
        let lines: Vec<&str> = include_str!("../tests/fixtures/stream_tool_result_lines.jsonl")
            .lines()
            .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
            .collect();
        let expected = [
            ("toolu_01VHndxqAqm7CWUJKw2Nnrbc", true),
            ("toolu_017SyhnhzhUqLgJuEuZ6VYGg", false),
            ("toolu_018dF9xuxgUq8BgBt9hyT6v3", false),
        ];
        assert_eq!(lines.len(), expected.len(), "fixture line count");
        for (line, (want_id, want_error)) in lines.iter().zip(expected) {
            match parse_stream_line(line).0 {
                StreamLineType::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => {
                    assert_eq!(tool_use_id.as_deref(), Some(want_id));
                    assert_eq!(is_error, want_error, "is_error for {want_id}");
                }
                other => panic!("expected ToolResult, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_parse_non_json_line() {
        let line = "This is just regular text output";
        let (st, display) = parse_stream_line(line);

        assert_eq!(st, StreamLineType::Unknown);
        // Non-JSON lines are suppressed to prevent verbose duplicate output
        assert_eq!(display, None);
    }

    #[test]
    fn test_parse_empty_line() {
        let (st, display) = parse_stream_line("");
        assert_eq!(st, StreamLineType::Unknown);
        assert_eq!(display, None);

        let (st2, display2) = parse_stream_line("   ");
        assert_eq!(st2, StreamLineType::Unknown);
        assert_eq!(display2, None);
    }

    #[test]
    fn test_parse_assistant_multi_content() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Let me check that."},{"type":"tool_use","name":"bash","id":"t2","input":{"command":"ls"}}]}}"#;
        let (st, display) = parse_stream_line(line);

        // First content block is text, so should return AssistantText
        match st {
            StreamLineType::AssistantText { text } => {
                assert_eq!(text, "Let me check that.");
            }
            _ => panic!("Expected AssistantText for first block, got {st:?}"),
        }
        // Display should contain the text
        let disp = display.unwrap();
        assert!(disp.contains("Let me check that."));
    }

    #[test]
    fn test_extract_user_message() {
        let line = r#"{"user_message": {"title": "Status Update", "content": "Task completed", "content_type": "success", "priority": "normal"}}"#;
        let msg = extract_protocol_message(line).unwrap();

        match msg {
            ProtocolMessage::UserMessage {
                title,
                content,
                content_type,
                priority,
                channel,
            } => {
                assert_eq!(title, Some("Status Update".to_string()));
                assert_eq!(content, "Task completed");
                assert_eq!(content_type, Some("success".to_string()));
                assert_eq!(priority, Some("normal".to_string()));
                assert_eq!(channel, None, "absent `channel` stays None");
            }
            _ => panic!("Expected UserMessage, got {msg:?}"),
        }
    }

    /// The optional lane override is additive: when the model emits it, the
    /// parser carries it through untouched for the dispatcher to honor.
    #[test]
    fn test_extract_user_message_channel_override() {
        let line = r#"{"user_message": {"content": "done", "channel": "report"}}"#;
        let msg = extract_protocol_message(line).unwrap();
        match msg {
            ProtocolMessage::UserMessage { channel, .. } => {
                assert_eq!(channel, Some("report".to_string()));
            }
            _ => panic!("Expected UserMessage, got {msg:?}"),
        }
    }

    #[test]
    fn test_extract_persona_action() {
        let line = r#"{"persona_action": {"target": "reviewer-bot", "action": "run", "input": {"files": ["main.rs"]}}}"#;
        let msg = extract_protocol_message(line).unwrap();

        match msg {
            ProtocolMessage::PersonaAction {
                target,
                action,
                input,
            } => {
                assert_eq!(target, "reviewer-bot");
                assert_eq!(action, Some("run".to_string()));
                assert!(input.is_some());
                let inp = input.unwrap();
                assert!(inp.get("files").is_some());
            }
            _ => panic!("Expected PersonaAction, got {msg:?}"),
        }
    }

    #[test]
    fn test_extract_emit_event() {
        let line = r#"{"emit_event": {"type": "build_completed", "data": {"success": true}}}"#;
        let msg = extract_protocol_message(line).unwrap();

        match msg {
            ProtocolMessage::EmitEvent { event_type, data } => {
                assert_eq!(event_type, "build_completed");
                assert!(data.is_some());
                let d = data.unwrap();
                assert_eq!(d.get("success").and_then(|v| v.as_bool()), Some(true));
            }
            _ => panic!("Expected EmitEvent, got {msg:?}"),
        }
    }

    #[test]
    fn test_extract_agent_memory() {
        let line = r#"{"agent_memory": {"title": "API Pattern", "content": "Use REST conventions", "category": "learning", "importance": 8, "tags": ["api", "patterns"]}}"#;
        let msg = extract_protocol_message(line).unwrap();

        match msg {
            ProtocolMessage::AgentMemory {
                title,
                content,
                category,
                importance,
                tags,
            } => {
                assert_eq!(title, "API Pattern");
                assert_eq!(content, "Use REST conventions");
                assert_eq!(category, Some("learning".to_string()));
                assert_eq!(importance, Some(8));
                assert_eq!(tags, Some(vec!["api".to_string(), "patterns".to_string()]));
            }
            _ => panic!("Expected AgentMemory, got {msg:?}"),
        }
    }

    #[test]
    fn test_extract_raise_incident() {
        let line = r#"{"raise_incident": {"title": "Stripe key missing", "detail": "STRIPE_API_KEY unset; cannot charge", "severity": "high", "kind": "missing_credential"}}"#;
        let msg = extract_protocol_message(line).unwrap();
        match msg {
            ProtocolMessage::RaiseIncident {
                title,
                detail,
                severity,
                kind,
            } => {
                assert_eq!(title, "Stripe key missing");
                assert_eq!(
                    detail.as_deref(),
                    Some("STRIPE_API_KEY unset; cannot charge")
                );
                assert_eq!(severity.as_deref(), Some("high"));
                assert_eq!(kind.as_deref(), Some("missing_credential"));
            }
            _ => panic!("Expected RaiseIncident, got {msg:?}"),
        }
    }

    #[test]
    fn test_extract_raise_incident_minimal() {
        // Only title required; optional fields default to None (handler then
        // applies severity=high / kind=persona_blocker at dispatch time).
        let line = r#"{"raise_incident": {"title": "Upstream API down"}}"#;
        match extract_protocol_message(line).unwrap() {
            ProtocolMessage::RaiseIncident {
                title,
                detail,
                severity,
                kind,
            } => {
                assert_eq!(title, "Upstream API down");
                assert!(detail.is_none());
                assert!(severity.is_none());
                assert!(kind.is_none());
            }
            other => panic!("Expected RaiseIncident, got {other:?}"),
        }
    }

    #[test]
    fn test_extract_propose_backlog_from_text() {
        // The EXACT shape the prompt documents ("### propose_backlog" in
        // `prompt/assemble.rs`), emitted as text because no MCP tool of that
        // name exists to call. Before this key was added, this line parsed to
        // `None` and the item vanished.
        let line = r#"{"propose_backlog": {"title": "Extract the retry helper", "description": "three copies in the engine", "category": "refactor", "impact": 4, "effort": 2, "risk": 1}}"#;
        match extract_protocol_message(line).expect("a documented verb must parse") {
            ProtocolMessage::ProposeBacklog {
                title,
                description,
                category,
                impact,
                effort,
                risk,
                ..
            } => {
                assert_eq!(title, "Extract the retry helper");
                assert_eq!(description.as_deref(), Some("three copies in the engine"));
                assert_eq!(category.as_deref(), Some("refactor"));
                assert_eq!((impact, effort, risk), (Some(4), Some(2), Some(1)));
            }
            other => panic!("Expected ProposeBacklog, got {other:?}"),
        }
    }

    #[test]
    fn test_propose_backlog_tolerates_missing_and_stringified_scales() {
        let line = r#"{"propose_backlog": {"title": "Add a test", "impact": "3"}}"#;
        match extract_protocol_message(line).expect("parses") {
            ProtocolMessage::ProposeBacklog {
                title,
                description,
                impact,
                effort,
                ..
            } => {
                assert_eq!(title, "Add a test");
                assert!(description.is_none());
                assert_eq!(impact, Some(3), "a stringified score is still a score");
                assert_eq!(effort, None, "an absent score stays absent, never 0");
            }
            other => panic!("Expected ProposeBacklog, got {other:?}"),
        }
    }

    /// G22: a persona may say whose backlog its item belongs on. Absent is
    /// `project`, so every payload emitted before this field existed keeps its
    /// exact meaning.
    #[test]
    fn test_propose_backlog_carries_an_explicit_target() {
        let marked = r#"{"propose_backlog": {"title": "Bind capability parameters before dispatch", "target": "platform"}}"#;
        match extract_protocol_message(marked).expect("parses") {
            ProtocolMessage::ProposeBacklog { target, .. } => {
                assert_eq!(target.as_deref(), Some("platform"))
            }
            other => panic!("Expected ProposeBacklog, got {other:?}"),
        }

        let unmarked = r#"{"propose_backlog": {"title": "SEPA pacs.008 validation"}}"#;
        match extract_protocol_message(unmarked).expect("parses") {
            ProtocolMessage::ProposeBacklog { target, .. } => assert_eq!(target, None),
            other => panic!("Expected ProposeBacklog, got {other:?}"),
        }
    }

    /// The plan is the half of the filing the EXECUTING model reads. It parses
    /// into `PlanStep`s in the order given, with the paths that make a wave
    /// computable and the observable condition that ends each step.
    #[test]
    fn propose_backlog_parses_a_well_formed_plan() {
        let line = r#"{"propose_backlog": {"title": "Extract the retry helper", "impact": 3, "effort": 2, "risk": 1, "plan": [{"n": 1, "action": "Add the shared retry helper", "files": ["src/lib/retry.rs"], "done_when": "`cargo test retry_helper` passes"}, {"n": 2, "action": "Retire the three copies", "files": ["src/a.rs", "src/lib/retry.rs"], "done_when": "`rg 'fn retry_' src/` returns one hit"}]}}"#;
        match extract_protocol_message(line).expect("parses") {
            ProtocolMessage::ProposeBacklog { plan, .. } => {
                let plan = plan.expect("the plan parsed");
                assert_eq!(plan.steps.len(), 2);
                assert_eq!(plan.steps[0].n, 1);
                assert_eq!(plan.steps[0].action, "Add the shared retry helper");
                assert_eq!(plan.steps[0].files, vec!["src/lib/retry.rs".to_string()]);
                assert_eq!(plan.steps[0].done_when, "`cargo test retry_helper` passes");
                assert_eq!(plan.steps[1].n, 2);
                assert_eq!(
                    plan.file_scope(),
                    vec!["src/lib/retry.rs".to_string(), "src/a.rs".to_string()],
                    "the wave's input is the de-duplicated union of every step's paths"
                );
                assert!(
                    plan.is_actionable(),
                    "every step names a path, so this plan can be scheduled"
                );
            }
            other => panic!("Expected ProposeBacklog, got {other:?}"),
        }
    }

    /// **A filing that arrives with a broken plan is still a filing.** Losing a
    /// persona's finding because it mis-shaped one OPTIONAL key is strictly
    /// worse than an unplanned item, which the write door already grades
    /// `draft` rather than refusing.
    #[test]
    fn a_broken_plan_is_dropped_and_the_filing_survives() {
        let cases = [
            (
                r#"{"propose_backlog": {"title": "Nothing to plan with"}}"#,
                "no `plan` key at all — not every filer can plan",
            ),
            (
                r#"{"propose_backlog": {"title": "Prose instead of steps", "plan": "first do the thing, then the other"}}"#,
                "`plan` is a string, not an array",
            ),
            (
                r#"{"propose_backlog": {"title": "An object with no steps", "plan": {"summary": "later"}}}"#,
                "`plan` is an object carrying no `steps`",
            ),
            (
                r#"{"propose_backlog": {"title": "An empty plan", "plan": []}}"#,
                "`plan` is an empty array",
            ),
            (
                r#"{"propose_backlog": {"title": "Steps that name no change", "plan": [{"files": ["a.rs"], "done_when": "it works"}]}}"#,
                "no step carries a usable `action`",
            ),
        ];
        for (line, why) in cases {
            match extract_protocol_message(line)
                .unwrap_or_else(|| panic!("the filing must survive: {why}"))
            {
                ProtocolMessage::ProposeBacklog { title, plan, .. } => {
                    assert!(!title.is_empty(), "the item is kept: {why}");
                    assert!(plan.is_none(), "only the plan is dropped: {why}");
                }
                other => panic!("Expected ProposeBacklog, got {other:?}"),
            }
        }
    }

    /// Two step-level tolerances, both deliberate:
    ///
    /// - `n` is renumbered from ARRAY POSITION. The array order is the
    ///   execution order, so a model that numbers 3,1 has contradicted itself
    ///   and position is the survivable half;
    /// - a step with no `files` keeps its place with an empty scope rather than
    ///   taking the whole plan down with it — dropping the plan would discard
    ///   the steps that DID name paths. It is not silently fine: the plan is
    ///   not actionable, so the door stores the item `draft`.
    #[test]
    fn a_plan_survives_out_of_order_steps_and_a_step_that_names_no_file() {
        let line = r#"{"propose_backlog": {"title": "Half-planned", "plan": [{"n": 3, "action": "Decide the shape", "done_when": "the ADR is merged"}, {"n": 1, "action": "Write it", "files": ["src/a.rs"], "doneWhen": "`cargo test shape` passes"}]}}"#;
        match extract_protocol_message(line).expect("parses") {
            ProtocolMessage::ProposeBacklog { plan, .. } => {
                let plan = plan.expect("the plan survived");
                assert_eq!(plan.steps.len(), 2);
                assert_eq!(plan.steps[0].n, 1, "renumbered from position, not from `n`");
                assert_eq!(plan.steps[0].action, "Decide the shape");
                assert!(
                    plan.steps[0].files.is_empty(),
                    "a step with no `files` keeps its place with an empty scope"
                );
                assert_eq!(plan.steps[1].n, 2);
                assert_eq!(
                    plan.steps[1].done_when, "`cargo test shape` passes",
                    "`doneWhen` is read as well as `done_when`"
                );
                assert!(
                    !plan.is_actionable(),
                    "a plan with a scope-less step cannot be scheduled, so the item is a draft"
                );
            }
            other => panic!("Expected ProposeBacklog, got {other:?}"),
        }
    }

    #[test]
    fn test_extract_regular_text() {
        assert!(extract_protocol_message("Just some regular text").is_none());
        assert!(extract_protocol_message("console.log('hello')").is_none());
        assert!(extract_protocol_message("").is_none());
        assert!(extract_protocol_message("{}").is_none());
        assert!(extract_protocol_message(r#"{"other_key": "value"}"#).is_none());
    }

    #[test]
    fn test_extract_malformed_json() {
        // Starts with the right prefix but is not valid JSON
        assert!(extract_protocol_message(r#"{"user_message": not json}"#).is_none());
        assert!(extract_protocol_message(r#"{"persona_action": {broken"#).is_none());
        assert!(extract_protocol_message(r#"{"emit_event": }"#).is_none());
        assert!(extract_protocol_message(r#"{"agent_memory": [1,2,3]"#).is_none());
    }

    #[test]
    fn test_extract_execution_flows_present() {
        let text = r#"Starting work...
{"execution_flow": {"flows": [{"step": 1, "action": "analyze"}, {"step": 2, "action": "implement"}]}}
Finished."#;

        let flow = extract_execution_flows(text);
        assert!(flow.is_some());
        let flow_str = flow.unwrap();
        assert!(flow_str.contains("execution_flow"));
        assert!(flow_str.contains("analyze"));
    }

    #[test]
    fn test_extract_execution_flows_absent() {
        let text = "No flows here\nJust text\nNothing special";
        assert!(extract_execution_flows(text).is_none());
    }

    #[test]
    fn test_is_session_limit_error() {
        // Should match — account-level usage caps
        assert!(is_session_limit_error("Error: session limit reached"));
        assert!(is_session_limit_error(
            "Usage Limit: you have exceeded your quota"
        ));
        assert!(is_session_limit_error(
            "Quota exceeded for this billing period"
        ));

        // Case insensitive
        assert!(is_session_limit_error("SESSION LIMIT HIT"));

        // Transient 429s are NOT session limits — they take the retryable
        // RateLimit path via error_taxonomy::classify_error.
        assert!(!is_session_limit_error("rate limit exceeded"));
        assert!(!is_session_limit_error(
            "Too many requests, please slow down"
        ));

        // Should not match
        assert!(!is_session_limit_error("Command not found"));
        assert!(!is_session_limit_error("File not found"));
        assert!(!is_session_limit_error(""));
        assert!(!is_session_limit_error("Everything is fine"));
    }

    #[test]
    fn test_parse_usage_limit() {
        use personas_core::error_taxonomy::UsageLimitScope;

        // Classic pipe format with a unix reset timestamp (must be in the
        // future for the garbage guard, so build one relative to now).
        let future = (chrono::Utc::now() + chrono::Duration::hours(3)).timestamp();
        let msg = format!("Claude AI usage limit reached|{future}");
        let parsed = parse_usage_limit(&msg).expect("should parse");
        assert_eq!(parsed.scope, UsageLimitScope::Window);
        assert_eq!(parsed.resets_at.expect("ts").timestamp(), future,);

        // Stale/garbage timestamps are discarded but the limit still parses.
        let parsed = parse_usage_limit("usage limit reached|1000000000").expect("should parse");
        assert!(parsed.resets_at.is_none());

        // Window phrasing without a timestamp.
        let parsed = parse_usage_limit("5-hour limit reached - resets 3am").expect("should parse");
        assert_eq!(parsed.scope, UsageLimitScope::Window);
        assert!(parsed.resets_at.is_none());

        // Weekly cap.
        let parsed = parse_usage_limit("You've hit your weekly limit").expect("should parse");
        assert_eq!(parsed.scope, UsageLimitScope::Weekly);

        // "usage limit" + week mention → weekly.
        let parsed =
            parse_usage_limit("usage limit reached, resets next week").expect("should parse");
        assert_eq!(parsed.scope, UsageLimitScope::Weekly);

        // Not usage-limit shaped.
        assert!(parse_usage_limit("rate limit exceeded").is_none());
        assert!(parse_usage_limit("Command not found").is_none());
        assert!(parse_usage_limit("").is_none());
    }

    #[test]
    fn test_parent_tool_use_id_attributes_messages_to_subagents() {
        // Root agent: `parent_tool_use_id` is null -> normal AssistantText.
        let root = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"root says hi"}]}}"#;
        match parse_stream_line(root).0 {
            StreamLineType::AssistantText { text } => assert_eq!(text, "root says hi"),
            other => panic!("expected AssistantText, got {other:?}"),
        }

        // Subagent text -> SubagentMessage, attributed to the parent Task call.
        let sub = r#"{"type":"assistant","parent_tool_use_id":"toolu_01","message":{"content":[{"type":"text","text":"ALPHA"}]}}"#;
        let (line_type, display) = parse_stream_line(sub);
        match line_type {
            StreamLineType::SubagentMessage {
                parent_tool_use_id,
                text,
                tool_name,
            } => {
                assert_eq!(parent_tool_use_id, "toolu_01");
                assert_eq!(text, "ALPHA");
                assert_eq!(tool_name, None);
            }
            other => panic!("expected SubagentMessage, got {other:?}"),
        }
        // The display must carry the `  subagent` prefix — `classifyLine` keys off
        // it to keep subagent chatter out of the chat bubble.
        assert!(display.unwrap().starts_with("  subagent"));

        // A subagent's tool call carries the name, not the root tool timeline.
        let sub_tool = r#"{"type":"assistant","parent_tool_use_id":"toolu_01","message":{"content":[{"type":"tool_use","name":"Grep","input":{}}]}}"#;
        match parse_stream_line(sub_tool).0 {
            StreamLineType::SubagentMessage {
                text, tool_name, ..
            } => {
                assert!(text.is_empty());
                assert_eq!(tool_name.as_deref(), Some("Grep"));
            }
            other => panic!("expected SubagentMessage, got {other:?}"),
        }

        // A subagent's tool_result must NOT surface as the root agent's ToolResult.
        let sub_result = r#"{"type":"user","parent_tool_use_id":"toolu_01","message":{"content":[{"type":"tool_result","content":"42 matches"}]}}"#;
        match parse_stream_line(sub_result).0 {
            StreamLineType::SubagentMessage {
                parent_tool_use_id, ..
            } => {
                assert_eq!(parent_tool_use_id, "toolu_01");
            }
            other => panic!("expected SubagentMessage, got {other:?}"),
        }

        // A root tool_result is unaffected.
        let root_result = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"42 matches"}]}}"#;
        assert!(matches!(
            parse_stream_line(root_result).0,
            StreamLineType::ToolResult { .. }
        ));
    }

    #[test]
    fn test_parse_task_started_and_notification() {
        // Fixtures captured from a real Task fan-out (p4_fanout_DESIGN.md Phase 0).
        let started = r#"{"type":"system","subtype":"task_started","task_id":"a036","tool_use_id":"toolu_01","description":"Reply ALPHA","subagent_type":"claude","task_type":"local_agent"}"#;
        match parse_stream_line(started).0 {
            StreamLineType::TaskStarted {
                task_id,
                tool_use_id,
                subagent_type,
                description,
            } => {
                assert_eq!(task_id, "a036");
                assert_eq!(tool_use_id, "toolu_01");
                assert_eq!(subagent_type, "claude");
                assert_eq!(description, "Reply ALPHA");
            }
            other => panic!("expected TaskStarted, got {other:?}"),
        }
        let notif = r#"{"type":"system","subtype":"task_notification","task_id":"a036","tool_use_id":"toolu_01","status":"completed","usage":{"total_tokens":14235,"tool_uses":0,"duration_ms":1598}}"#;
        match parse_stream_line(notif).0 {
            StreamLineType::TaskNotification {
                task_id,
                status,
                total_tokens,
                duration_ms,
                ..
            } => {
                assert_eq!(task_id, "a036");
                assert_eq!(status, "completed");
                assert_eq!(total_tokens, Some(14235));
                assert_eq!(duration_ms, Some(1598));
            }
            other => panic!("expected TaskNotification, got {other:?}"),
        }
    }

    #[test]
    fn test_update_metrics_from_result() {
        let mut metrics = ExecutionMetrics::default();
        assert_eq!(metrics.cost_usd, 0.0);
        assert_eq!(metrics.input_tokens, 0);

        let result = StreamLineType::Result {
            duration_ms: Some(3000),
            total_cost_usd: Some(0.05),
            total_input_tokens: Some(2000),
            total_output_tokens: Some(500),
            cache_read_input_tokens: Some(1700),
            cache_creation_input_tokens: Some(300),
            model: Some("claude-sonnet-4-20250514".to_string()),
            session_id: Some("sess-789".to_string()),
            is_error: false,
            subtype: Some("success".to_string()),
            error_text: None,
        };

        update_metrics_from_result(&mut metrics, &result);
        assert!(metrics.result_seen);
        assert!(!metrics.result_is_error);
        assert_eq!(metrics.result_subtype.as_deref(), Some("success"));

        assert_eq!(metrics.cost_usd, 0.05);
        assert_eq!(metrics.input_tokens, 2000);
        assert_eq!(metrics.output_tokens, 500);
        assert_eq!(metrics.cache_read_tokens, 1700);
        assert_eq!(metrics.cache_creation_tokens, 300);
        assert_eq!(
            metrics.model_used,
            Some("claude-sonnet-4-20250514".to_string())
        );
        assert_eq!(metrics.session_id, Some("sess-789".to_string()));

        // Non-Result type should not change metrics
        let text_line = StreamLineType::AssistantText {
            text: "hello".into(),
        };
        update_metrics_from_result(&mut metrics, &text_line);
        // Values unchanged
        assert_eq!(metrics.cost_usd, 0.05);
        assert_eq!(metrics.input_tokens, 2000);
    }

    #[test]
    fn test_parse_outcome_assessment_accomplished() {
        let text = "Doing work...\n{\"outcome_assessment\": {\"accomplished\": true, \"summary\": \"All tasks completed\"}}\nDone.";
        let result = parse_outcome_assessment(text);
        assert!(result.is_some());
        let (accomplished, summary, biz) = result.unwrap();
        assert!(accomplished);
        assert_eq!(summary, "All tasks completed");
        assert_eq!(biz, None);
    }

    #[test]
    fn test_parse_outcome_assessment_not_accomplished() {
        let text = "Trying...\n{\"outcome_assessment\": {\"accomplished\": false, \"summary\": \"API was unreachable\", \"blockers\": [\"connection refused\"]}}\n";
        let result = parse_outcome_assessment(text);
        assert!(result.is_some());
        let (accomplished, summary, biz) = result.unwrap();
        assert!(!accomplished);
        assert_eq!(summary, "API was unreachable");
        assert_eq!(biz, None);
    }

    #[test]
    fn test_parse_outcome_assessment_with_business_outcome() {
        let text = "...\n{\"outcome_assessment\": {\"accomplished\": true, \"summary\": \"Generated proposal for Acme Corp\", \"business_outcome\": \"value_delivered\"}}\n";
        let (_, _, biz) = parse_outcome_assessment(text).unwrap();
        assert_eq!(biz, Some("value_delivered".to_string()));
    }

    #[test]
    fn test_parse_outcome_assessment_business_outcome_no_input() {
        let text = "...\n{\"outcome_assessment\": {\"accomplished\": true, \"summary\": \"No PDF provided — emitted readiness report\", \"business_outcome\": \"no_input_available\"}}\n";
        let (_, _, biz) = parse_outcome_assessment(text).unwrap();
        assert_eq!(biz, Some("no_input_available".to_string()));
    }

    #[test]
    fn test_parse_outcome_assessment_rejects_unknown_business_outcome() {
        // Unknown strings are silently dropped — keeps the column at 'unknown'.
        let text = "...\n{\"outcome_assessment\": {\"accomplished\": true, \"summary\": \"x\", \"business_outcome\": \"made_up_value\"}}\n";
        let (_, _, biz) = parse_outcome_assessment(text).unwrap();
        assert_eq!(biz, None);
    }

    #[test]
    fn test_parse_outcome_assessment_absent() {
        let text = "Just some output\nNo assessment here\nDone.";
        assert!(parse_outcome_assessment(text).is_none());
    }

    #[test]
    fn test_parse_result_is_error_from_captured_bytes() {
        // Captured from a real run (2026-08-25 corpus, 3,680 logs): an error
        // result arrives as `subtype: "success"` + `is_error: true`, with the
        // reason in `result`. Loaded from a committed artifact rather than
        // invented inline — see model-output-streaming.md §9.2.
        let line = include_str!("../fixtures/stream/result-is-error-usage-limit.json").trim();
        let (st, display) = parse_stream_line(line);
        match st {
            StreamLineType::Result {
                is_error,
                subtype,
                error_text,
                ..
            } => {
                assert!(is_error);
                assert_eq!(subtype.as_deref(), Some("success"));
                assert!(
                    error_text
                        .as_deref()
                        .unwrap_or("")
                        .contains("hit your limit"),
                    "error_text carries the CLI's reason: {error_text:?}"
                );
            }
            _ => panic!("Expected Result, got {st:?}"),
        }
        assert!(display.unwrap().contains("hit your limit"));
    }

    #[test]
    fn usage_limit_predicates_recognise_captured_hit_your_limit_shape() {
        let line = include_str!("../fixtures/stream/result-is-error-usage-limit.json").trim();
        let text = match parse_stream_line(line).0 {
            StreamLineType::Result { error_text, .. } => error_text.expect("error_text"),
            other => panic!("Expected Result, got {other:?}"),
        };
        assert!(parse_usage_limit(&text).is_some(), "raw: {text}");
        assert!(is_session_limit_error(&text), "raw: {text}");
        let persisted = format!("Claude reported: {text}");
        assert!(parse_usage_limit(&persisted).is_some());
        assert!(is_session_limit_error(&persisted));
        // The two predicates share one vocabulary.
        for phrase in ["5-hour limit reached", "weekly limit reached"] {
            assert_eq!(
                parse_usage_limit(phrase).is_some(),
                is_session_limit_error(phrase),
                "{phrase}"
            );
            assert!(is_session_limit_error(phrase), "{phrase}");
        }
        assert!(!is_session_limit_error(
            "rate limit exceeded, too many requests"
        ));
    }

    #[test]
    fn terminal_verdict_distinguishes_missing_from_negative() {
        let mut m = ExecutionMetrics::default();
        assert_eq!(terminal_verdict(&m), TerminalVerdict::MissingTerminalFact);

        let ok = StreamLineType::Result {
            duration_ms: Some(10),
            total_cost_usd: None,
            total_input_tokens: None,
            total_output_tokens: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            model: None,
            session_id: None,
            is_error: false,
            subtype: Some("success".into()),
            error_text: None,
        };
        update_metrics_from_result(&mut m, &ok);
        assert_eq!(terminal_verdict(&m), TerminalVerdict::Clean);

        let bad = StreamLineType::Result {
            duration_ms: None,
            total_cost_usd: None,
            total_input_tokens: None,
            total_output_tokens: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            model: None,
            session_id: None,
            is_error: true,
            subtype: Some("error_max_turns".into()),
            error_text: None,
        };
        update_metrics_from_result(&mut m, &bad);
        assert_eq!(
            terminal_verdict(&m),
            TerminalVerdict::ErrorReported {
                subtype: Some("error_max_turns".into()),
                text: None,
            }
        );
    }

    #[test]
    fn terminal_error_message_prefers_the_cli_reason_and_names_error_subtypes() {
        // The CLI's own reason wins; a real-world "success" subtype on an
        // error result is dropped as noise rather than printed.
        let m = terminal_error_message(Some("success"), Some("You've hit your limit · resets 7pm"));
        assert!(m.contains("hit your limit"));
        assert!(!m.contains("success"));
        // An error_* subtype token stays verbatim for classifiers.
        assert!(terminal_error_message(Some("error_max_turns"), None).contains("error_max_turns"));
        assert!(terminal_error_message(Some("error_during_execution"), None)
            .contains("error_during_execution"));
        assert!(
            terminal_error_message(Some("error_odd"), Some("boom")).contains("boom (error_odd)")
        );
        assert!(!terminal_error_message(None, None).contains("("));
    }

    /// Real captured CLI `assistant` lines. Hand-written envelopes are what the
    /// streaming golden path forbids: their author is the parser's author, so
    /// they can only assert what the parser already assumes.
    const CAPTURED_ASSISTANT_LINES: &str =
        include_str!("../tests/fixtures/stream_assistant_lines.jsonl");

    /// The model id the captured lines carry, read from the fixture itself: it is a
    /// fact about the capture, not about which model the app currently defaults to.
    fn captured_model() -> String {
        captured_assistant_lines()
            .find_map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).ok()?;
                v.pointer("/message/model")?.as_str().map(str::to_string)
            })
            .expect("the fixture carries a model")
    }

    fn captured_assistant_lines() -> impl Iterator<Item = &'static str> {
        CAPTURED_ASSISTANT_LINES
            .lines()
            .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
    }

    #[test]
    fn stream_usage_tally_backfills_a_run_that_never_got_its_result_line() {
        let mut tally = StreamUsageTally::default();
        for line in captured_assistant_lines() {
            tally.observe_line(line);
        }
        // Noise the tally must ignore (the captured `user` line above is the
        // real half of this; a torn line is the other).
        tally.observe_line("not json at all");

        // Two ROOT messages: the first is repeated across two content-block
        // lines carrying the same usage, and the subagent message is not a turn.
        assert_eq!(tally.assistant_turns(), 2);
        assert_eq!(tally.model(), Some(captured_model().as_str()));

        let mut m = ExecutionMetrics::default();
        let cost = backfill_metrics_from_stream(&mut m, &tally, None).expect("estimated");
        // Summed once per message id, subagent spend included (the account pays
        // for it), the repeated message counted once.
        assert_eq!(m.input_tokens, 2 + 2257 + 3);
        assert_eq!(m.output_tokens, 8 + 8 + 8);
        assert_eq!(m.cache_read_tokens, 25_560 + 39_035 + 12_615);
        assert_eq!(m.cache_creation_tokens, 13_475 + 2_042 + 1_403);
        assert!(cost > 0.0);
        assert_eq!(m.cost_usd, cost);
        assert_eq!(m.model_used.as_deref(), Some(captured_model().as_str()));
        // The run's terminal fact is untouched: still no result line.
        assert!(!m.result_seen);
    }

    #[test]
    fn stream_usage_backfill_never_overrides_the_cli_result_figures() {
        let mut tally = StreamUsageTally::default();
        for line in captured_assistant_lines() {
            tally.observe_line(line);
        }
        let mut m = ExecutionMetrics {
            result_seen: true,
            cost_usd: 0.42,
            input_tokens: 5,
            ..Default::default()
        };
        assert_eq!(backfill_metrics_from_stream(&mut m, &tally, None), None);
        assert_eq!(m.cost_usd, 0.42);
        assert_eq!(m.input_tokens, 5);
        // And nothing to estimate from is not an estimate of zero.
        let mut empty = ExecutionMetrics::default();
        assert_eq!(
            backfill_metrics_from_stream(&mut empty, &StreamUsageTally::default(), None),
            None
        );
    }
}

#[cfg(test)]
mod sink_reversibility_tests {
    use super::*;
    use crate::cli_process::Clip;

    /// The prefix of a record, as the reader actually holds it.
    fn clipped_prefix() -> String {
        let filler = "x".repeat(2048);
        format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":[{{\"tool_use_id\":\"toolu_01\",\"type\":\"tool_result\",\"content\":\"{filler}"
        )
    }

    /// A whole record: nothing was clipped.
    fn whole_record() -> &'static str {
        r#"{"type":"system","subtype":"init","model":"claude-sonnet-4-20250514","session_id":"sess-123"}"#
    }

    /// Arm A, held as the record of what the in-band mutation costs: the
    /// reader glues its own marker onto the prefix, the parser's non-JSON arm
    /// classifies the result `Unknown` with NO display, and a record the child
    /// really produced leaves no trace anywhere.
    #[test]
    fn arm_a_an_in_band_marker_makes_the_record_vanish() {
        let mutant = format!("{}{}", clipped_prefix(), "...[truncated]");
        let (st, display) = parse_stream_line(&mutant);
        assert!(matches!(st, StreamLineType::Unknown));
        assert!(
            display.is_none(),
            "arm A is supposed to lose it silently; if this now has a display the baseline moved"
        );
    }

    /// TARGET T1 (separate when it moves): told out of band that the line is a
    /// prefix, the parsing sink refuses it and says so, rather than being
    /// handed a mutant and dropping it.
    #[test]
    fn t1_a_clipped_record_surfaces_instead_of_vanishing() {
        let prefix = clipped_prefix();
        let at = prefix.len();
        let (st, display) =
            parse_stream_line_bounded(&prefix, Some(Clip::SizeCap { at_bytes: at }));
        assert!(matches!(st, StreamLineType::Unknown));
        let display = display.expect("a clipped record must not vanish");
        assert!(
            display.contains("[clipped]"),
            "not marked as clipped: {display}"
        );
        assert!(
            display.contains("user"),
            "the envelope kind was lost: {display}"
        );
        assert!(
            display.contains(&at.to_string()),
            "how much of it exists was lost: {display}"
        );
    }

    /// TARGET T1, the silence-window half: the same policy, a different reason.
    #[test]
    fn t1_a_silence_clipped_record_surfaces_too() {
        let prefix = clipped_prefix();
        let at = prefix.len();
        let (_st, display) =
            parse_stream_line_bounded(&prefix, Some(Clip::SilenceWindow { at_bytes: at }));
        assert!(display.expect("must not vanish").contains("[clipped]"));
    }

    /// TARGET T2 (agree when it does NOT move) — the assertion that kills the
    /// over-correction. An unclipped line must be classified and displayed
    /// EXACTLY as before; a policy that marks everything as suspect fails here
    /// even though it passes T1.
    #[test]
    fn t2_an_unclipped_record_is_byte_for_byte_the_old_behaviour() {
        for line in [
            whole_record(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            "not json at all, a plain-text duplicate",
            "",
        ] {
            let (st_old, d_old) = parse_stream_line(line);
            let (st_new, d_new) = parse_stream_line_bounded(line, None);
            assert_eq!(
                format!("{st_old:?}"),
                format!("{st_new:?}"),
                "classification drifted for: {line}"
            );
            assert_eq!(d_old, d_new, "display drifted for: {line}");
            assert!(
                d_new
                    .as_deref()
                    .map(|d| !d.contains("[clipped]"))
                    .unwrap_or(true),
                "an unclipped line was marked clipped: {line}"
            );
        }
    }
}

/// A tool call is decoded ONCE, here, from the full `input` value — never
/// re-parsed downstream from `input_preview`, which is a display string cut at
/// `MAX_TOOL_INPUT_DISPLAY` and therefore invalid JSON for every real Write,
/// most Edits and every non-trivial protocol-tool payload.
#[cfg(test)]
mod tool_call_decode_tests {
    use super::*;
    use serde_json::json;

    fn assistant_tool_use(id: &str, name: &str, input: serde_json::Value) -> String {
        json!({
            "type": "assistant",
            "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}
        })
        .to_string()
    }

    fn tool_use_parts(
        st: StreamLineType,
    ) -> (
        Option<String>,
        String,
        String,
        Option<String>,
        Option<ProtocolMessage>,
    ) {
        match st {
            StreamLineType::AssistantToolUse {
                tool_use_id,
                tool_name,
                input_preview,
                file_path,
                protocol,
            } => (tool_use_id, tool_name, input_preview, file_path, protocol),
            other => panic!("expected AssistantToolUse, got {other:?}"),
        }
    }

    /// case 1: keys serialize sorted, so `content` prints before `file_path`
    /// and the 500-char cut removes the path along with the JSON's validity.
    #[test]
    fn decode_write_over_the_preview_cap_keeps_its_file_path() {
        let input = json!({"file_path": "/src/a.rs", "content": "x".repeat(2_000)});
        let (_, _, preview, file_path, protocol) =
            tool_use_parts(parse_stream_line(&assistant_tool_use("toolu_W", "Write", input)).0);
        assert!(preview.ends_with("..."), "the display preview is still cut");
        assert_eq!(file_path.as_deref(), Some("/src/a.rs"));
        assert_eq!(protocol, None);
    }

    /// case 2: a 900-char Edit input.
    #[test]
    fn decode_edit_over_the_preview_cap_keeps_its_file_path() {
        let input = json!({
            "file_path": "/src/lib.rs",
            "old_string": "o".repeat(420),
            "new_string": "n".repeat(420),
        });
        assert!(input.to_string().len() >= 880);
        let (_, _, _, file_path, _) =
            tool_use_parts(parse_stream_line(&assistant_tool_use("toolu_E", "Edit", input)).0);
        assert_eq!(file_path.as_deref(), Some("/src/lib.rs"));
    }

    /// case 3: the virtual protocol-tool door decodes from the full input.
    #[test]
    fn decode_propose_backlog_tool_over_the_preview_cap_carries_its_plan() {
        let input = json!({
            "title": "Harden the parser",
            "description": "d".repeat(1_200),
            "impact": 4,
            "plan": [
                {"action": "one", "files": ["a.rs"], "done_when": "a"},
                {"action": "two", "files": ["b.rs"], "done_when": "b"},
                {"action": "three", "files": ["c.rs"], "done_when": "c"},
            ],
        });
        let (_, _, _, file_path, protocol) = tool_use_parts(
            parse_stream_line(&assistant_tool_use("toolu_P", "propose_backlog", input)).0,
        );
        assert_eq!(file_path, None);
        match protocol {
            Some(ProtocolMessage::ProposeBacklog {
                title,
                plan: Some(plan),
                description,
                ..
            }) => {
                assert_eq!(title, "Harden the parser");
                assert_eq!(plan.steps.len(), 3);
                assert_eq!(description.map(|d| d.len()), Some(1_200));
            }
            other => panic!("expected ProposeBacklog with a 3-step plan, got {other:?}"),
        }
    }

    /// case 4: one decoder, two doors — the tool door and the JSON-line door
    /// produce the same message from the same payload, `"4"` included.
    #[test]
    fn decode_tool_door_and_json_line_door_agree() {
        let payload = json!({"title": "t", "impact": "4", "effort": 2, "risk": 1});
        let (_, _, _, _, via_tool) = tool_use_parts(
            parse_stream_line(&assistant_tool_use(
                "toolu_4",
                "propose_backlog",
                payload.clone(),
            ))
            .0,
        );
        let via_line = extract_protocol_message(&json!({"propose_backlog": payload}).to_string());
        assert!(via_tool.is_some());
        assert_eq!(via_tool, via_line);
        match via_tool {
            Some(ProtocolMessage::ProposeBacklog { impact, .. }) => assert_eq!(impact, Some(4)),
            other => panic!("expected ProposeBacklog, got {other:?}"),
        }
    }

    /// case 5: the tool_use id rides the call, and the result carries it back.
    #[test]
    fn decode_tool_use_id_pairs_call_and_result() {
        let (id, _, _, _, _) = tool_use_parts(
            parse_stream_line(&assistant_tool_use(
                "toolu_A",
                "Bash",
                json!({"command": "ls"}),
            ))
            .0,
        );
        assert_eq!(id.as_deref(), Some("toolu_A"));

        let result = json!({
            "type": "user",
            "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_A", "content": "ok"}]}
        })
        .to_string();
        match parse_stream_line(&result).0 {
            StreamLineType::ToolResult {
                tool_use_id,
                content_preview,
                is_error,
            } => {
                assert_eq!(tool_use_id.as_deref(), Some("toolu_A"));
                assert_eq!(content_preview, "ok");
                // The CLI omits `is_error` on success: absent reads as false.
                assert!(!is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// [guard] the display preview keeps its cap, TodoWrite keeps its own
    /// variant, and an ordinary tool decodes to neither a path nor a message.
    #[test]
    fn decode_guard_preview_cap_todowrite_and_plain_tools_unchanged() {
        let input = json!({"file_path": "/src/a.rs", "content": "x".repeat(2_000)});
        let (_, _, preview, _, _) =
            tool_use_parts(parse_stream_line(&assistant_tool_use("t", "Write", input)).0);
        assert_eq!(preview.chars().count(), MAX_TOOL_INPUT_DISPLAY + 3);
        assert!(preview.ends_with("..."));

        let todo = assistant_tool_use(
            "t",
            "TodoWrite",
            json!({"todos": [{"content": "c", "status": "pending"}]}),
        );
        assert!(matches!(
            parse_stream_line(&todo).0,
            StreamLineType::AssistantTodoWrite { .. }
        ));

        let (_, name, _, file_path, protocol) = tool_use_parts(
            parse_stream_line(&assistant_tool_use(
                "t",
                "Bash",
                json!({"command": "cat /src/a.rs"}),
            ))
            .0,
        );
        assert_eq!(name, "Bash");
        assert_eq!(file_path, None);
        assert_eq!(protocol, None);
    }
}

#[cfg(test)]
mod bounded_preview_tests {
    use super::*;

    /// The preview the parser produced before it stopped serializing whole
    /// inputs. Kept as the oracle: the capped writer must cut on the same char.
    fn whole_then_cut(value: &serde_json::Value, max_chars: usize) -> String {
        truncate_field(&serde_json::to_string(value).unwrap(), max_chars)
    }

    #[test]
    fn the_capped_preview_matches_the_whole_serialization_cut() {
        let cases = vec![
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!({"file_path": "/a.rs"}),
            serde_json::json!({"file_path": "/a.rs", "content": "x".repeat(60_000)}),
            serde_json::json!({"content": "fn main() {\n\t\"q\"\n}".repeat(3_000)}),
            // Multi-byte text straddling every byte offset of the cap.
            serde_json::json!({"content": "\u{1F600}\u{00E9}\u{4E2D}a".repeat(2_000)}),
            serde_json::json!({"a": "\u{1F600}".repeat(MAX_TOOL_INPUT_DISPLAY)}),
            serde_json::json!({"nested": [{"k": "v".repeat(700)}, 1, 2.5, true]}),
        ];
        for value in &cases {
            for max in [0usize, 1, 7, 499, 500, 501] {
                assert_eq!(
                    bounded_json_preview(value, max),
                    whole_then_cut(value, max),
                    "max={max} value head={:.80}",
                    value.to_string()
                );
            }
        }
        // Exactly at the boundary: a serialization of max chars is not cut.
        let exact = serde_json::Value::String("y".repeat(498));
        assert_eq!(serde_json::to_string(&exact).unwrap().len(), 500);
        assert_eq!(
            bounded_json_preview(&exact, 500),
            whole_then_cut(&exact, 500)
        );
        assert!(!bounded_json_preview(&exact, 500).ends_with("..."));
    }

    #[test]
    fn a_huge_write_still_previews_its_head_and_decodes_its_path() {
        let line = serde_json::json!({"type":"assistant","message":{"id":"m1","content":[
            {"type":"tool_use","id":"t1","name":"Write",
             "input":{"file_path":"/big.rs","content":"z".repeat(60_000)}}
        ]}})
        .to_string();
        let (st, display) = parse_stream_line(&line);
        assert_eq!(display.as_deref(), Some("> Using tool: Write"));
        let StreamLineType::AssistantToolUse {
            input_preview,
            file_path,
            ..
        } = st
        else {
            panic!("expected a tool use, got {st:?}");
        };
        assert_eq!(input_preview.chars().count(), MAX_TOOL_INPUT_DISPLAY + 3);
        assert!(input_preview.contains("zzzz"), "{input_preview:.80}");
        assert_eq!(file_path.as_deref(), Some("/big.rs"));
    }
}

#[cfg(test)]
mod usage_probe_tests {
    use super::*;

    /// `observe_line` as it read every line before the typed probe: a whole
    /// `Value` tree. Kept as the oracle the probe must agree with.
    fn observe_as_value(t: &mut StreamUsageTally, line: &str) {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.contains("\"assistant\"") {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return;
        };
        if value.get("type").and_then(|t| t.as_str()) != Some("assistant") {
            return;
        }
        let Some(message) = value.get("message") else {
            return;
        };
        let Some(id) = message.get("id").and_then(|i| i.as_str()) else {
            return;
        };
        if subagent_parent_id(&value).is_none() {
            t.root_turns.insert(id.to_string());
        }
        if let Some(m) = message.get("model").and_then(|m| m.as_str()) {
            if !m.is_empty() && m != "<synthetic>" {
                t.model = Some(m.to_string());
            }
        }
        if let Some(usage) = message.get("usage") {
            let n = |k: &str| {
                usage
                    .get(k)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            };
            t.by_message.insert(
                id.to_string(),
                MessageUsage {
                    input: n("input_tokens"),
                    output: n("output_tokens"),
                    cache_read: n("cache_read_input_tokens"),
                    cache_creation: n("cache_creation_input_tokens"),
                },
            );
        }
    }

    fn odd_lines() -> Vec<String> {
        let big = "q\"\\n".repeat(20_000);
        vec![
            // a root turn whose content is a whole file body
            serde_json::json!({"type":"assistant","parent_tool_use_id":null,"message":{
                "id":"m1","model":"claude-x","content":[{"type":"tool_use","id":"t",
                "name":"Write","input":{"file_path":"/a","content":big}}],
                "usage":{"input_tokens":3,"output_tokens":4,"cache_read_input_tokens":5,
                "cache_creation_input_tokens":6}}})
            .to_string(),
            // a subagent turn: counted for usage, not as a root turn
            r#"{"type":"assistant","parent_tool_use_id":"toolu_1","message":{"id":"s1","model":"claude-y","content":[],"usage":{"input_tokens":1}}}"#.into(),
            // empty parent id means root
            r#"{"type":"assistant","parent_tool_use_id":"","message":{"id":"r2","usage":{"output_tokens":2}}}"#.into(),
            // fields of unexpected types read as absent
            r#"{"type":"assistant","parent_tool_use_id":7,"message":{"id":"w1","model":5,"usage":{"input_tokens":-1,"output_tokens":2.5,"cache_read_input_tokens":"9"}}}"#.into(),
            r#"{"type":"assistant","message":{"id":"w2","model":"<synthetic>","usage":"none"}}"#.into(),
            r#"{"type":"assistant","message":{"id":"w3","model":""}}"#.into(),
            // rejected shapes
            r#"{"type":"assistant","message":{"id":9,"usage":{"input_tokens":1}}}"#.into(),
            r#"{"type":"assistant","message":"assistant"}"#.into(),
            r#"{"type":"assistant","message":null}"#.into(),
            r#"{"type":"assistant"}"#.into(),
            r#"{"type":["assistant"],"message":{"id":"x"}}"#.into(),
            r#"{"type":"user","message":{"id":"assistant","usage":{"input_tokens":1}}}"#.into(),
            r#"{"type":"assistant","message":{"id":"t1","usage":{"input_tokens":1}"#.into(),
            "not json \"assistant\"".into(),
            String::new(),
        ]
    }

    #[test]
    fn the_typed_probe_tallies_exactly_what_the_value_walk_did() {
        let captured = include_str!("../tests/fixtures/stream_assistant_lines.jsonl");
        let lines: Vec<String> = captured
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .map(str::to_string)
            .chain(odd_lines())
            .collect();
        let mut probe = StreamUsageTally::default();
        let mut oracle = StreamUsageTally::default();
        for line in &lines {
            probe.observe_line(line);
            observe_as_value(&mut oracle, line);
            assert_eq!(probe.by_message, oracle.by_message, "after {line:.120}");
            assert_eq!(probe.root_turns, oracle.root_turns, "after {line:.120}");
            assert_eq!(probe.model, oracle.model, "after {line:.120}");
        }
        assert!(probe.by_message.len() >= 5, "the corpus exercised nothing");
        assert!(probe.by_message.contains_key("s1"));
        assert!(!probe.root_turns.contains("s1"));
        assert_eq!(
            probe.by_message["w1"],
            MessageUsage {
                input: 0,
                output: 0,
                cache_read: 0,
                cache_creation: 0
            }
        );
    }
}
