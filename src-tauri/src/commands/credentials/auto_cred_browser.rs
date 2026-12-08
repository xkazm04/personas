//! Auto-credential browser automation via Claude CLI with Playwright MCP.
//!
//! Spawns Claude CLI with the `@anthropic/claude-code-playwright` MCP adapter
//! and a prompt instructing it to navigate the connector's dashboard, create
//! API credentials, and extract the resulting values.
//!
//! Progress events are emitted to the frontend so the UI can display a live
//! log of browser actions.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{Emitter, Manager, State};
use tokio::sync::mpsc;
use ts_rs::TS;

use crate::commands::credentials::ai_artifact_flow::spawn_claude_and_collect;
use crate::engine::event_registry::event_name;
use crate::engine::types::StreamLineType;
use crate::error::AppError;
use crate::AppState;

/// Event names for auto-cred browser progress.
const STATUS_EVENT: &str = event_name::AUTO_CRED_BROWSER_STATUS;
const PROGRESS_EVENT: &str = event_name::AUTO_CRED_BROWSER_PROGRESS;

/// Event emitted when a URL should be opened in the user's browser.
const OPEN_URL_EVENT: &str = event_name::AUTO_CRED_OPEN_URL;

/// Call class of the browser automation task -- a tool-using agent task.
/// Model and effort come from the class table (`personas_core::model_class`).
const BROWSER_CLASS: personas_core::model_class::CallClass =
    personas_core::model_class::CallClass::AgentTask;

/// Hard timeout for the browser-automation CLI process (10 minutes). When a
/// session stalls at a "waiting for user action" auth/login step, the stdout
/// read loop blocks indefinitely; this deadline guarantees the process is
/// killed (and its Chromium children swept) instead of hanging forever and
/// orphaning the CLI. Kept just under the frontend IPC timeout
/// (`BROWSER_SESSION_TIMEOUT_MS`, 11 min) so the backend always wins the race
/// and returns a clean error rather than the frontend abandoning a live process.
const BROWSER_TIMEOUT_SECS: u64 = 600;

/// Timeout for guided mode (10 minutes -- user interacts manually). Same hard
/// cap as the browser path so a guided session can't hang indefinitely either.
const GUIDED_TIMEOUT_SECS: u64 = 600;

/// Protocol prefix: when Claude outputs `OPEN_URL:https://...`, the frontend opens it.
const OPEN_URL_PREFIX: &str = "OPEN_URL:";

/// Protocol prefix: when Claude needs user input during guided mode.
const USER_INPUT_PREFIX: &str = "USER_INPUT:";

/// Maximum number of tool invocations per session to prevent infinite loops
/// from a misbehaving MCP server or looping browser automation.
const MAX_TOOL_INVOCATIONS: u32 = 500;

const PROGRESS_FLUSH_INTERVAL_MS: u64 = 16;

#[derive(Debug, Clone, Serialize)]
struct AutoCredProgressFrame {
    session_id: String,
    #[serde(rename = "type")]
    kind: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

impl AutoCredProgressFrame {
    fn new(
        session_id: impl Into<String>,
        kind: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            kind: kind.into(),
            message: message.into(),
            url: None,
        }
    }

    fn with_url(
        session_id: impl Into<String>,
        kind: impl Into<String>,
        message: impl Into<String>,
        url: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            kind: kind.into(),
            message: message.into(),
            url: Some(url.into()),
        }
    }
}

type ProgressSender = mpsc::UnboundedSender<AutoCredProgressFrame>;

fn queue_progress(sender: &ProgressSender, frame: AutoCredProgressFrame) {
    let _ = sender.send(frame);
}

fn spawn_progress_coalescer(
    app: tauri::AppHandle,
) -> (ProgressSender, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<AutoCredProgressFrame>();
    let handle = tokio::spawn(async move {
        let mut frames = Vec::new();
        let mut interval =
            tokio::time::interval(std::time::Duration::from_millis(PROGRESS_FLUSH_INTERVAL_MS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                maybe_frame = rx.recv() => {
                    match maybe_frame {
                        Some(frame) => frames.push(frame),
                        None => {
                            if !frames.is_empty() {
                                let _ = app.emit(PROGRESS_EVENT, std::mem::take(&mut frames));
                            }
                            break;
                        }
                    }
                }
                _ = interval.tick(), if !frames.is_empty() => {
                    let _ = app.emit(PROGRESS_EVENT, std::mem::take(&mut frames));
                }
            }
        }
    });
    (tx, handle)
}

#[derive(Debug, Deserialize, TS)]
#[ts(export)]
pub struct AutoCredBrowserRequest {
    pub session_id: String,
    pub connector_name: String,
    pub connector_label: String,
    pub docs_url: Option<String>,
    pub setup_instructions: Option<String>,
    pub fields: Vec<AutoCredField>,
    /// If provided, replay this saved procedure instead of discovering fresh.
    pub saved_procedure: Option<String>,
    /// Force guided mode even if Playwright is available.
    pub force_guided: Option<bool>,
    /// Universal mode: service URL to navigate to (no pre-defined connector).
    pub service_url: Option<String>,
    /// Universal mode: free-text description of what credentials are needed.
    pub service_description: Option<String>,
}

#[derive(Debug, Deserialize, TS)]
#[ts(export)]
pub struct AutoCredField {
    pub key: String,
    pub label: String,
    #[allow(dead_code)]
    pub field_type: String,
    pub required: bool,
    pub placeholder: Option<String>,
    pub help_text: Option<String>,
}

#[derive(Debug, Serialize, TS)]
#[ts(export)]
pub struct AutoCredBrowserResult {
    pub session_id: String,
    pub extracted_values: serde_json::Value,
    pub procedure_log: String,
    /// True when values were salvaged via partial extraction (not all fields found).
    pub partial: bool,
    /// Universal mode: dynamically discovered field definitions.
    pub discovered_fields: Option<serde_json::Value>,
    /// Universal mode: auto-generated connector definition.
    pub discovered_connector: Option<serde_json::Value>,
}

/// Structured error info serialized as JSON in the Err(String) variant.
#[derive(Debug, Serialize)]
pub struct AutoCredErrorInfo {
    pub kind: String,
    pub message: String,
    pub guidance: String,
    pub retryable: bool,
    pub context: Option<SessionContext>,
}

/// Last-mile context captured during the browser session.
#[derive(Debug, Clone, Serialize, Default)]
pub struct SessionContext {
    pub last_url: Option<String>,
    pub last_actions: Vec<String>,
    pub tool_call_count: u32,
    pub duration_secs: Option<f64>,
    pub had_waiting_prompt: bool,
    /// Last meaningful assistant text -- used to derive better error messages.
    pub last_assistant_text: Option<String>,
}

/// Tracks emitted log messages to prevent duplicates in the browser session UI.
///
/// Claude CLI `stream-json` sends cumulative `assistant` events -- each contains
/// ALL text from the current turn, not just the delta. This tracker computes
/// deltas so the UI only receives new content.
#[derive(Default)]
struct StreamDedup {
    /// Full assistant text accumulated in the current turn.
    /// Reset when a non-AssistantText event arrives (tool use, tool result, etc.).
    assistant_text_acc: String,
    /// Whether we've emitted the SystemInit event already.
    system_init_emitted: bool,
}

impl StreamDedup {
    /// Given a new cumulative assistant text from stream-json, return only the
    /// NEW portion (delta) that hasn't been emitted yet. Returns None if there's
    /// nothing new.
    fn assistant_delta(&mut self, full_text: &str) -> Option<String> {
        let trimmed = full_text.trim();
        if trimmed.is_empty() {
            return None;
        }

        // If the new text starts with what we've accumulated, extract the delta
        if trimmed.starts_with(&self.assistant_text_acc) {
            let delta = trimmed[self.assistant_text_acc.len()..].trim_start();
            if delta.is_empty() {
                return None; // exact duplicate
            }
            self.assistant_text_acc = trimmed.to_string();
            return Some(delta.to_string());
        }

        // If the accumulated text starts with the new text, it's a subset -> skip
        if self.assistant_text_acc.starts_with(trimmed) {
            return None;
        }

        // Completely new text (new turn or different content) -- emit all and reset
        self.assistant_text_acc = trimmed.to_string();
        Some(trimmed.to_string())
    }

    /// Reset the assistant text accumulator (call when the turn changes,
    /// e.g. after tool results).
    fn reset_turn(&mut self) {
        self.assistant_text_acc.clear();
    }

    /// Check and mark SystemInit as emitted. Returns true the first time only.
    fn should_emit_system_init(&mut self) -> bool {
        if self.system_init_emitted {
            return false;
        }
        self.system_init_emitted = true;
        true
    }

    /// Check whether a log message should be emitted (dedup by exact string within a turn).
    /// Returns true the first time a given message is seen, false on duplicates.
    /// Reset via `reset_turn`.
    #[cfg(test)]
    fn should_emit_message(&mut self, msg: &str) -> bool {
        // Reuse assistant_delta: if the message is new content, emit it.
        self.assistant_delta(msg).is_some()
    }
}

/// Write a subprocess crash/error report to the crash_logs directory so it
/// appears in System Checks -> Crash Logs alongside Rust panics.
#[allow(clippy::too_many_arguments)]
fn write_subprocess_crash_report(
    app: &tauri::AppHandle,
    pool: &crate::db::DbPool,
    session_id: &str,
    connector: &str,
    mode: &AutoCredMode,
    error_kind: &str,
    error_msg: &str,
    ctx: Option<&SessionContext>,
) {
    let crash_dir = match app.path().app_data_dir() {
        Ok(dir) => dir.join("crash_logs"),
        Err(_) => return,
    };
    let _ = std::fs::create_dir_all(&crash_dir);

    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let path = crash_dir.join(format!("autocred_{timestamp}.log"));

    let mut report = format!(
        "=== AUTO-CRED SESSION CRASH ===\n\
         Time: {}\n\
         Version: {}\n\
         Session: {}\n\
         Connector: {}\n\
         Mode: {:?}\n\
         Error Kind: {}\n\n\
         Error:\n{}\n",
        chrono::Local::now().to_rfc3339(),
        env!("CARGO_PKG_VERSION"),
        session_id,
        connector,
        mode,
        error_kind,
        error_msg,
    );

    if let Some(ctx) = ctx {
        report.push_str("\n--- Session Context ---\n");
        if let Some(ref url) = ctx.last_url {
            report.push_str(&format!("Last URL: {url}\n"));
        }
        if let Some(secs) = ctx.duration_secs {
            report.push_str(&format!("Duration: {secs:.1}s\n"));
        }
        report.push_str(&format!("Tool calls: {}\n", ctx.tool_call_count));
        report.push_str(&format!("Had waiting prompt: {}\n", ctx.had_waiting_prompt));
        if !ctx.last_actions.is_empty() {
            report.push_str(&format!("Last actions: {}\n", ctx.last_actions.join(", ")));
        }
        if let Some(ref text) = ctx.last_assistant_text {
            report.push_str(&format!("\nLast assistant output:\n{text}\n"));
        }
    }

    // Final chokepoint: no crash-log file is ever written without the shared
    // secret sanitizer running over the ENTIRE report. `last_assistant_text` and
    // the raw output tail are already scrubbed at capture, but a session may put
    // a credential anywhere in this report — pattern-scrub the whole thing.
    let report = scrub_secrets(&report, &[]);

    let write_ok = std::fs::write(&path, &report).is_ok();
    tracing::debug!(path = %path.display(), "Auto-cred crash report written");

    // Best-effort audit trail: record THAT a crash log was written (never its
    // contents — detail carries only the connector + error kind, and
    // `insert_warn` sanitizes it again). Mirrors the append-only credential
    // audit-log pattern used across the vault.
    if write_ok {
        crate::db::repos::resources::audit_log::insert_warn(
            pool,
            "__autocred_session__",
            connector,
            "autocred_crash_report",
            Some(&format!("kind={error_kind}; session={session_id}")),
        );
    }
}

/// Redact known secret literals from `text`, then run the shared secret-pattern
/// sanitizer. `known` holds exact credential values we already hold in memory at
/// write time (e.g. the values just extracted) — those are replaced verbatim
/// BEFORE the pattern pass, so even a high-entropy token the regex cannot
/// recognize never reaches a plaintext crash log, a UI narration frame, or a
/// persisted procedure row. Callers that have no held literals pass `&[]` and
/// still get the pattern-based `sanitize_secrets` pass.
fn scrub_secrets(text: &str, known: &[String]) -> String {
    let mut out = text.to_string();
    for secret in known {
        let s = secret.trim();
        // Skip trivially short values to avoid over-redacting common substrings.
        if s.chars().count() >= 6 {
            out = out.replace(s, "[redacted]");
        }
    }
    crate::utils::sanitization::sanitize_secrets(&out)
}

/// Collect the string leaf values of an `extracted_values` JSON object so they
/// can be redacted as literals from any text we are about to persist/emit.
fn collect_secret_literals(values: &serde_json::Value) -> Vec<String> {
    values
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn structured_error(
    kind: &str,
    message: &str,
    guidance: &str,
    retryable: bool,
    ctx: Option<SessionContext>,
) -> String {
    serde_json::to_string(&AutoCredErrorInfo {
        kind: kind.to_string(),
        message: message.to_string(),
        guidance: guidance.to_string(),
        retryable,
        context: ctx,
    })
    .unwrap_or_else(|_| message.to_string())
}

/// Render the `- \`key\` (Label) [REQUIRED] placeholder: ... -- help_text` field
/// description block shared by all four prompt builders.
fn render_fields_desc(fields: &[AutoCredField]) -> String {
    fields
        .iter()
        .map(|f| {
            let mut desc = format!("- `{}` ({})", f.key, f.label);
            if f.required {
                desc.push_str(" [REQUIRED]");
            }
            if let Some(ref ph) = f.placeholder {
                desc.push_str(&format!(" placeholder: {ph}"));
            }
            if let Some(ref ht) = f.help_text {
                desc.push_str(&format!(" -- {ht}"));
            }
            desc
        })
        .collect::<Vec<String>>()
        .join("\n")
}

/// Resolve the universal-mode `(service_url, service_description)` defaults
/// shared by `build_universal_browser_prompt` and `build_universal_guided_prompt`.
fn service_targets(req: &AutoCredBrowserRequest) -> (&str, &str) {
    let service_url = req
        .service_url
        .as_deref()
        .unwrap_or("the service's website");
    let service_desc = req
        .service_description
        .as_deref()
        .unwrap_or("API credentials");
    (service_url, service_desc)
}

/// Build the prompt for Claude to drive Playwright and extract credentials.
fn build_browser_prompt(req: &AutoCredBrowserRequest) -> String {
    let fields_desc = render_fields_desc(&req.fields);

    let docs_section = if let Some(ref url) = req.docs_url {
        format!("Start by navigating to: {url}")
    } else {
        format!(
            "Find the {} developer/API settings page.",
            req.connector_label
        )
    };

    let instructions_section = if let Some(ref instructions) = req.setup_instructions {
        format!("\n## Setup Instructions\n{instructions}\n")
    } else {
        String::new()
    };

    let procedure_section = if let Some(ref procedure) = req.saved_procedure {
        format!("\n## Saved Procedure (follow these exact steps)\n{procedure}\n")
    } else {
        String::new()
    };

    format!(
        r#"You are an automated credential setup assistant. Your job is to use the Playwright browser tools to create API credentials for {connector_label} ({connector_name}).

## Goal
Navigate to the {connector_label} API/developer dashboard, create a new API key or credential, and extract the generated values.

## Starting Point
{docs_section}
{instructions_section}{procedure_section}
## Required Fields to Extract
{fields}

## Instructions
1. Use `mcp__playwright__browser_navigate` to open the starting URL.
2. Use `mcp__playwright__browser_snapshot` to read the page content.
3. Navigate through the credential creation flow using `mcp__playwright__browser_click` and `mcp__playwright__browser_type` as needed.
4. When you encounter a login page, CAPTCHA, or 2FA prompt, output a message like "WAITING: Login required -- please authenticate in the browser" and use `mcp__playwright__browser_wait_for_navigation` to wait for the user.
5. After creating the credential, extract all field values.
6. Output the final result as a JSON object with exactly this format:

```json
{{
  "extracted_values": {{
    "field_key": "extracted_value",
    ...
  }},
  "procedure_log": "Step-by-step description of what was done"
}}
```

IMPORTANT:
- Output ONLY the JSON block at the end, no other text after it.
- If a field value is not available, use an empty string.
- Be methodical: snapshot the page before and after each action.
- If you hit a dead end, try alternative navigation paths.
- When you need the user to open a URL in their browser, output: OPEN_URL:https://the-url-here
  The app will automatically open it in their default browser.
"#,
        connector_label = req.connector_label,
        connector_name = req.connector_name,
        docs_section = docs_section,
        instructions_section = instructions_section,
        procedure_section = procedure_section,
        fields = fields_desc,
    )
}

/// Build the prompt for the guided (non-browser) fallback mode.
/// Claude guides the user step-by-step through manual credential creation.
fn build_guided_prompt(req: &AutoCredBrowserRequest) -> String {
    let fields_desc = render_fields_desc(&req.fields);

    let docs_section = if let Some(ref url) = req.docs_url {
        format!("The setup page is at: {url}\nFirst output: OPEN_URL:{url}")
    } else {
        format!(
            "Find the {} developer/API settings page and output the URL with the OPEN_URL: prefix.",
            req.connector_label
        )
    };

    let instructions_section = if let Some(ref instructions) = req.setup_instructions {
        format!("\n## Setup Instructions (from documentation)\n{instructions}\n")
    } else {
        String::new()
    };

    format!(
        r#"You are a guided credential setup assistant for {connector_label} ({connector_name}).

Browser automation is NOT available. Instead, you will guide the user step-by-step through creating API credentials manually in their own browser.

## Communication Protocol

You have special output prefixes that trigger actions in the desktop app:

1. **OPEN_URL:https://example.com** -- Opens the URL in the user's default browser.
   Use this whenever you reference a URL the user should visit.
   Output it on its own line, with no surrounding text on that line.

2. **WAITING: <message>** -- Indicates you're waiting for the user to complete a step.
   After outputting a WAITING message, the app will pause for user confirmation.

## Starting Point
{docs_section}
{instructions_section}
## Required Fields to Extract
{fields}

## Your Task

Guide the user through these exact steps:

1. First, output the OPEN_URL for the service's API/developer dashboard.
2. Provide clear, numbered instructions for creating an API key or token.
3. For each step, tell the user exactly what to click, fill in, or select.
4. When the user needs to perform an action, output a WAITING message.
5. After the user has created the credential, ask them to copy each field value.
6. Once you have all values, output the final result as JSON:

```json
{{
  "extracted_values": {{
    "field_key": "value_from_user",
    ...
  }},
  "procedure_log": "Step-by-step description of what was done"
}}
```

IMPORTANT:
- Always use OPEN_URL: prefix for any URL you mention (each on its own line).
- Be specific: name exact buttons, menu items, and page sections.
- For services with multiple auth methods, prefer API tokens over OAuth.
- Output ONLY the JSON block at the very end, no other text after it.
- If a field value is not available, use an empty string.
"#,
        connector_label = req.connector_label,
        connector_name = req.connector_name,
        docs_section = docs_section,
        instructions_section = instructions_section,
        fields = fields_desc,
    )
}

/// Build the prompt for universal mode (no pre-defined connector).
/// Claude discovers fields dynamically and auto-generates a connector definition.
fn build_universal_browser_prompt(req: &AutoCredBrowserRequest) -> String {
    let (service_url, service_desc) = service_targets(req);

    format!(
        r##"You are an automated credential discovery and extraction assistant. Your job is to use the Playwright browser tools to find and create API credentials for a web service.

## Goal
Navigate to the service, locate the developer settings or API key management page, create a new API key or credential, and extract ALL the generated values.

## Service Information
- URL: {service_url}
- Description: {service_desc}

## Instructions
1. Use `mcp__playwright__browser_navigate` to open: {service_url}
2. Use `mcp__playwright__browser_snapshot` to read the page content.
3. Look for links or menus related to: API, Developer, Settings, Integrations, API Keys, Access Tokens, or similar.
4. Navigate to the credential/API key creation page.
5. When you encounter a login page, CAPTCHA, or 2FA prompt, output a message like "WAITING: Login required -- please authenticate in the browser" and use `mcp__playwright__browser_wait_for_navigation` to wait for the user.
6. Create a new API key or credential. Note what permissions/scopes are available.
7. Extract ALL generated values (API key, secret, token, client ID, etc.).
8. Determine the field schema based on what was discovered.

## Output Format
Output the final result as a JSON object with exactly this format:

```json
{{
  "extracted_values": {{
    "field_key": "extracted_value"
  }},
  "discovered_fields": [
    {{
      "key": "api_key",
      "label": "API Key",
      "type": "password",
      "required": true,
      "help_text": "Description of this field"
    }}
  ],
  "connector_definition": {{
    "name": "service_name",
    "label": "Service Name",
    "category": "api",
    "color": "#hexcolor",
    "healthcheck_url": "https://api.example.com/health-or-verify-endpoint"
  }},
  "procedure_log": "Step-by-step description of what was done"
}}
```

IMPORTANT:
- Output ONLY the JSON block at the end, no other text after it.
- Use snake_case for field keys (e.g. api_key, client_secret).
- Set field type to "password" for secrets/tokens, "text" for identifiers.
- Mark fields as required if they are essential for API access.
- Choose an appropriate color hex for the service brand.
- If a field value is not available, use an empty string.
- Be methodical: snapshot the page before and after each action.
- If you hit a dead end, try alternative navigation paths.
- When you need the user to open a URL in their browser, output: OPEN_URL:https://the-url-here
"##,
        service_url = service_url,
        service_desc = service_desc,
    )
}

/// Build the guided prompt for universal mode (no browser automation).
fn build_universal_guided_prompt(req: &AutoCredBrowserRequest) -> String {
    let (service_url, service_desc) = service_targets(req);

    format!(
        r##"You are a guided credential discovery assistant. Browser automation is NOT available. You will guide the user step-by-step through finding and creating API credentials for a web service.

## Communication Protocol

You have special output prefixes that trigger actions in the desktop app:

1. **OPEN_URL:https://example.com** -- Opens the URL in the user's default browser.
   Use this whenever you reference a URL the user should visit.
   Output it on its own line, with no surrounding text on that line.

2. **WAITING: <message>** -- Indicates you're waiting for the user to complete a step.
   After outputting a WAITING message, the app will pause for user confirmation.

## Service Information
- URL: {service_url}
- Description: {service_desc}

## Your Task

1. First, output OPEN_URL:{service_url} to open the service in the user's browser.
2. Guide them to find the API/developer settings, API keys, or access token page.
3. Provide clear, numbered instructions for creating a new API key or token.
4. For each step, tell the user exactly what to click, fill in, or select.
5. When the user needs to perform an action, output a WAITING message.
6. After credentials are created, ask the user to copy each value.
7. Based on what was discovered, determine the field schema.

## Output Format
Once you have all values, output the final result as JSON:

```json
{{
  "extracted_values": {{
    "field_key": "value_from_user"
  }},
  "discovered_fields": [
    {{
      "key": "api_key",
      "label": "API Key",
      "type": "password",
      "required": true,
      "help_text": "Description of this field"
    }}
  ],
  "connector_definition": {{
    "name": "service_name",
    "label": "Service Name",
    "category": "api",
    "color": "#hexcolor",
    "healthcheck_url": "https://api.example.com/health-or-verify-endpoint"
  }},
  "procedure_log": "Step-by-step description of what was done"
}}
```

IMPORTANT:
- Always use OPEN_URL: prefix for any URL you mention (each on its own line).
- Be specific: name exact buttons, menu items, and page sections.
- For services with multiple auth methods, prefer API tokens over OAuth.
- Output ONLY the JSON block at the very end, no other text after it.
- Use snake_case for field keys, "password" type for secrets, "text" for identifiers.
"##,
        service_url = service_url,
        service_desc = service_desc,
    )
}

/// Determine the mode (playwright or guided) and return the appropriate config.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoCredMode {
    Playwright,
    Guided,
}

/// Start a browser automation session to create credentials.
///
/// Returns `Result<_, AppError>`. The structured `AutoCredErrorInfo` payload
/// (kind/message/guidance/retryable/context) is preserved byte-for-byte: it is
/// still JSON-serialized via `structured_error()` and carried as the message of
/// `AppError::External`, whose `Display` is a pure passthrough (`"{0}"`) — so
/// the `error` field of the IPC envelope the frontend receives is identical to
/// the old `Result<_, String>` payload. `parseAutoCredError` on the frontend
/// reads `err.error` (via `isTauriError`) instead of `err.message` now, but the
/// JSON body itself is unchanged.
#[tauri::command]
pub async fn start_auto_cred_browser(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    request: AutoCredBrowserRequest,
) -> Result<AutoCredBrowserResult, AppError> {
    crate::ipc_auth::require_privileged(&state, "start_auto_cred_browser").await?;
    let registry = Arc::clone(&state.process_registry);
    let session_id = request.session_id.clone();
    let force_guided = request.force_guided.unwrap_or(false);

    // Determine mode: try Playwright first, fall back to guided
    let mode = if force_guided {
        tracing::info!(session_id = %session_id, "Guided mode forced by request");
        AutoCredMode::Guided
    } else if check_playwright_available_async().await {
        AutoCredMode::Playwright
    } else {
        tracing::info!(session_id = %session_id, "Playwright MCP not available, falling back to guided mode");
        AutoCredMode::Guided
    };

    // Build CLI args on the class route (one `--model`, one `--effort`).
    let route = BROWSER_CLASS.route();
    let mut cli_args =
        crate::engine::cli_process::headless_claude_args(route.model, route.effort, &[]);

    // Clean up stale MCP config temp files from any previous crashed sessions
    // before creating a new one.
    cleanup_stale_mcp_temp_files();

    // Keep the MCP config file alive for the entire function scope -- dropping
    // the NamedTempFile auto-deletes it, so it must outlive spawn_claude_and_collect.
    let mut _mcp_config_file: Option<tempfile::NamedTempFile> = None;
    // This session's own browser profile. Its unique directory name is the
    // only thing the end-of-session orphan sweep may match; it is reaped (and
    // the directory deleted) after the CLI exits. On an early return it drops,
    // which deletes the directory too.
    let mut browser_profile: Option<SessionBrowserProfile> = None;

    // Universal mode: service_url is set → use discovery prompts
    let is_universal = request.service_url.is_some();

    let (prompt, timeout) = match mode {
        AutoCredMode::Playwright => {
            // Add Playwright MCP server configuration via secure temp file.
            // `build_playwright_mcp_config` stays `Result<_, String>` -- it's
            // also called from companion/session.rs (out of scope here) --
            // so bridge its error into the AppError this command now returns.
            let profile = SessionBrowserProfile::create().map_err(AppError::External)?;
            let mcp_file = build_playwright_mcp_config_with_profile(Some(profile.path()))
                .map_err(AppError::External)?;
            browser_profile = Some(profile);
            cli_args.args.push("--mcp-config".to_string());
            cli_args
                .args
                .push(mcp_file.path().to_string_lossy().to_string());
            _mcp_config_file = Some(mcp_file);

            // Restrict to only Playwright tools
            cli_args.args.push("--allowedTools".to_string());
            cli_args.args.push("mcp__playwright__*".to_string());

            let prompt = if is_universal {
                build_universal_browser_prompt(&request)
            } else {
                build_browser_prompt(&request)
            };
            (prompt, BROWSER_TIMEOUT_SECS)
        }
        AutoCredMode::Guided => {
            // No MCP needed -- guided mode uses only text output
            // Disallow all tools so Claude focuses on generating instructions
            cli_args.args.push("--allowedTools".to_string());
            cli_args.args.push("".to_string());

            let prompt = if is_universal {
                build_universal_guided_prompt(&request)
            } else {
                build_guided_prompt(&request)
            };
            (prompt, GUIDED_TIMEOUT_SECS)
        }
    };

    // Emit initial status
    let _ = app.emit(
        STATUS_EVENT,
        json!({
            "session_id": session_id,
            "status": "running",
            "mode": mode,
        }),
    );
    let (progress_tx, progress_task) = spawn_progress_coalescer(app.clone());
    queue_progress(
        &progress_tx,
        AutoCredProgressFrame::new(
            session_id.clone(),
            "info",
            match mode {
                AutoCredMode::Playwright => format!(
                    "Starting browser automation for {}...",
                    request.connector_label
                ),
                AutoCredMode::Guided => format!(
                    "Starting guided setup for {} (no browser automation available)...",
                    request.connector_label
                ),
            },
        ),
    );

    // Collect field keys for partial extraction fallback
    let field_keys: Vec<String> = request.fields.iter().map(|f| f.key.clone()).collect();

    let app_clone = app.clone();
    let sid = session_id.clone();
    let progress_tx_ref = progress_tx.clone();

    // Session context accumulator -- shared with the streaming callback
    let ctx_acc = Arc::new(Mutex::new(SessionContext::default()));
    let ctx_ref = Arc::clone(&ctx_acc);

    // Deduplication tracker -- prevents duplicate log entries in the UI.
    // Claude CLI stream-json sends cumulative assistant events (each contains
    // ALL text from the turn), so we compute deltas to only emit new content.
    let dedup = Arc::new(Mutex::new(StreamDedup::default()));
    let dedup_ref = Arc::clone(&dedup);

    let result = spawn_claude_and_collect(
        &cli_args,
        prompt,
        timeout,
        |line_type, raw| {
            match line_type {
                StreamLineType::SystemInit { model, .. } => {
                    if let Ok(mut dd) = dedup_ref.lock() {
                        if !dd.should_emit_system_init() {
                            return; // already emitted
                        }
                    }
                    queue_progress(
                        &progress_tx_ref,
                        AutoCredProgressFrame::new(
                            sid.clone(),
                            "info",
                            format!("Connected to Claude ({model})"),
                        ),
                    );
                }
                StreamLineType::AssistantText { text } => {
                    // Capture last meaningful assistant text for error context
                    let trimmed_full = text.trim();
                    if !trimmed_full.is_empty() {
                        if let Ok(mut ctx) = ctx_ref.lock() {
                            // Keep the last ~500 chars of meaningful text
                            let snippet = if trimmed_full.len() > 500 {
                                &trimmed_full[trimmed_full.len() - 500..]
                            } else {
                                trimmed_full
                            };
                            // Sanitize before storing: this text feeds the crash
                            // report AND the user-facing failure guidance, and may
                            // echo a credential the page just displayed.
                            ctx.last_assistant_text = Some(scrub_secrets(snippet, &[]));
                        }
                    }

                    // Compute delta -- only process NEW text not yet emitted
                    let delta = if let Ok(mut dd) = dedup_ref.lock() {
                        dd.assistant_delta(text)
                    } else {
                        Some(text.trim().to_string())
                    };

                    if let Some(delta_text) = delta {
                        // Process each line in the delta independently
                        for line in delta_text.lines() {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }

                            // Skip trivially short deltas (just punctuation from cumulative streaming)
                            if trimmed.len() <= 3
                                && trimmed.chars().all(|c| c.is_ascii_punctuation())
                            {
                                continue;
                            }

                            // Check for OPEN_URL: protocol -- can appear at start OR inline
                            if let Some(url_start) = trimmed.find(OPEN_URL_PREFIX) {
                                let url = trimmed[url_start + OPEN_URL_PREFIX.len()..].trim();
                                // The URL may have trailing text; extract just the URL part
                                let url_end =
                                    url.find(|c: char| c.is_whitespace()).unwrap_or(url.len());
                                let url =
                                    url[..url_end].trim_end_matches(['.', ',', ';', ')', ']']);
                                if url.starts_with("http://") || url.starts_with("https://") {
                                    let _ = app_clone.emit(
                                        OPEN_URL_EVENT,
                                        json!({
                                            "session_id": sid,
                                            "url": url,
                                            "auto_open": true,
                                        }),
                                    );
                                    queue_progress(
                                        &progress_tx_ref,
                                        AutoCredProgressFrame::with_url(
                                            sid.clone(),
                                            "url",
                                            format!("Opening: {url}"),
                                            url,
                                        ),
                                    );
                                    // If there was text before OPEN_URL:, emit it as action
                                    if url_start > 0 {
                                        let prefix_text = trimmed[..url_start].trim();
                                        if !prefix_text.is_empty() {
                                            queue_progress(
                                                &progress_tx_ref,
                                                AutoCredProgressFrame::new(
                                                    sid.clone(),
                                                    "action",
                                                    scrub_secrets(prefix_text, &[]),
                                                ),
                                            );
                                        }
                                    }
                                    continue;
                                }
                            }

                            if trimmed.starts_with("WAITING:") {
                                if let Ok(mut ctx) = ctx_ref.lock() {
                                    ctx.had_waiting_prompt = true;
                                }
                                queue_progress(
                                    &progress_tx_ref,
                                    AutoCredProgressFrame::new(
                                        sid.clone(),
                                        "warning",
                                        scrub_secrets(trimmed, &[]),
                                    ),
                                );
                            } else if trimmed.starts_with(USER_INPUT_PREFIX) {
                                queue_progress(
                                    &progress_tx_ref,
                                    AutoCredProgressFrame::new(
                                        sid.clone(),
                                        "input_request",
                                        scrub_secrets(
                                            trimmed.strip_prefix(USER_INPUT_PREFIX).unwrap().trim(),
                                            &[],
                                        ),
                                    ),
                                );
                            } else {
                                queue_progress(
                                    &progress_tx_ref,
                                    AutoCredProgressFrame::new(
                                        sid.clone(),
                                        "action",
                                        scrub_secrets(trimmed, &[]),
                                    ),
                                );

                                // Extract any inline URLs and emit open-url events (auto_open for these)
                                for url in extract_urls(trimmed) {
                                    let _ = app_clone.emit(
                                        OPEN_URL_EVENT,
                                        json!({
                                            "session_id": sid,
                                            "url": url,
                                            "auto_open": false,
                                        }),
                                    );
                                }
                            }
                        }
                    }
                }
                StreamLineType::AssistantToolUse { tool_name, .. } => {
                    // Track context only -- no progress events for routine tool calls
                    // to avoid noisy log entries like "Navigating...", "Working..."
                    if let Ok(mut ctx) = ctx_ref.lock() {
                        ctx.tool_call_count += 1;
                        // Guard against infinite browser automation loops. This
                        // check previously only queued a warning — the read loop
                        // kept consuming the stream until the model stopped on
                        // its own or the 600s session timeout fired, so a
                        // misbehaving loop could burn most of that budget before
                        // "the limit" took effect. Actively kill the child here
                        // (mirrors `cancel_auto_cred_browser`) so the session is
                        // torn down at the boundary. `==` (not `>=`) fires this
                        // exactly once per session, at the crossing.
                        if ctx.tool_call_count == MAX_TOOL_INVOCATIONS {
                            queue_progress(
                                &progress_tx_ref,
                                AutoCredProgressFrame::new(
                                    sid.clone(),
                                    "warning",
                                    format!(
                                        "Tool invocation limit reached ({}). Stopping session.",
                                        MAX_TOOL_INVOCATIONS
                                    ),
                                ),
                            );
                            if let Some(pid) = registry.take_pid("auto_cred") {
                                kill_pid(pid);
                            }
                        }

                        let action = match tool_name.as_str() {
                            "mcp__playwright__browser_navigate" => "Navigating",
                            "mcp__playwright__browser_snapshot" => "Reading page",
                            "mcp__playwright__browser_click" => "Clicking",
                            "mcp__playwright__browser_type" => "Typing",
                            _ => "Working",
                        };
                        if ctx.last_actions.len() >= 5 {
                            ctx.last_actions.remove(0);
                        }
                        ctx.last_actions.push(action.to_string());

                        // Extract URL from navigate tool calls
                        if tool_name == "mcp__playwright__browser_navigate" {
                            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) {
                                if let Some(url) = parsed
                                    .pointer("/tool_use/input/url")
                                    .or_else(|| parsed.pointer("/input/url"))
                                    .and_then(|v| v.as_str())
                                {
                                    ctx.last_url = Some(url.to_string());
                                }
                            }
                        }
                    }
                }
                StreamLineType::ToolResult { .. } => {
                    // A tool result means a new assistant turn is about to start.
                    // Reset the dedup tracker so the next assistant text is treated
                    // as fresh content.
                    if let Ok(mut dd) = dedup_ref.lock() {
                        dd.reset_turn();
                    }
                }
                StreamLineType::Result {
                    duration_ms,
                    total_cost_usd,
                    ..
                } => {
                    if let Some(ms) = duration_ms {
                        if let Ok(mut ctx) = ctx_ref.lock() {
                            ctx.duration_secs = Some(*ms as f64 / 1000.0);
                        }
                    }
                    let mut msg = "Browser session complete".to_string();
                    if let Some(ms) = duration_ms {
                        let secs = *ms as f64 / 1000.0;
                        msg = format!("Browser session complete ({secs:.1}s");
                        if let Some(cost) = total_cost_usd {
                            msg.push_str(&format!(", ${cost:.4}"));
                        }
                        msg.push(')');
                    }
                    queue_progress(
                        &progress_tx_ref,
                        AutoCredProgressFrame::new(sid.clone(), "info", msg),
                    );
                }
                _ => {}
            }
        },
        Some((&registry, "auto_cred")),
    )
    .await;

    drop(progress_tx_ref);
    drop(progress_tx);
    let _ = progress_task.await;

    // Clear PID on completion
    registry.clear_pid("auto_cred");

    // Snapshot the accumulated session context
    let session_ctx = ctx_acc.lock().ok().map(|g| g.clone());

    // Clean up THIS session's browser processes spawned by the Playwright MCP
    // server.  The CLI itself is already reaped by spawn_claude_and_collect,
    // but Chromium children may linger. Guided mode launched no browser.
    if let Some(profile) = browser_profile.take() {
        profile.reap();
    }

    // Check if the tool invocation limit was reached
    let hit_tool_limit = session_ctx
        .as_ref()
        .map(|c| c.tool_call_count >= MAX_TOOL_INVOCATIONS)
        .unwrap_or(false);

    if hit_tool_limit {
        let err = structured_error(
            "tool_limit",
            &format!("Browser session exceeded the maximum of {} tool invocations.", MAX_TOOL_INVOCATIONS),
            "The automation may be stuck in a loop. Try with more specific instructions or set up manually.",
            true,
            session_ctx,
        );
        let _ = app.emit(
            STATUS_EVENT,
            json!({
                "session_id": session_id,
                "status": "failed",
                "error": &err,
            }),
        );
        return Err(AppError::External(err));
    }

    match result {
        Err(error_msg) => {
            // Classify the spawn error
            let (kind, guidance, retryable) = if error_msg.contains("CLI not found") {
                (
                    "cli_not_found",
                    "Install Claude CLI from https://docs.anthropic.com/en/docs/claude-code",
                    false,
                )
            } else if error_msg.contains("timed out after") {
                ("timeout", "The browser session exceeded 5 minutes. The page may require manual interaction or the service is slow. Try again or set up manually.", true)
            } else if error_msg.contains("conflicting CLAUDECODE") {
                (
                    "env_conflict",
                    "Restart the app to clear the environment conflict, then try again.",
                    false,
                )
            } else if error_msg.contains("exited with error") {
                ("cli_error", "Claude CLI encountered an error. Check that your API key is valid and you have available credits.", true)
            } else {
                ("spawn_failed", "Could not start the Claude CLI process. Verify it is installed and accessible.", false)
            };

            // Write crash report for System Checks
            write_subprocess_crash_report(
                &app,
                &state.db,
                &session_id,
                &request.connector_name,
                &mode,
                kind,
                &error_msg,
                session_ctx.as_ref(),
            );

            let err = structured_error(kind, &error_msg, guidance, retryable, session_ctx);
            let _ = app.emit(
                STATUS_EVENT,
                json!({
                    "session_id": session_id,
                    "status": "failed",
                    "error": &err,
                }),
            );
            Err(AppError::External(err))
        }
        Ok(spawn_result) => {
            // Try to extract JSON from the output
            match extract_browser_result(&spawn_result.text_output) {
                Some((values, procedure_log, discovered_fields, discovered_connector)) => {
                    let _ = app.emit(
                        STATUS_EVENT,
                        json!({
                            "session_id": session_id,
                            "status": "completed",
                        }),
                    );
                    // We HOLD the just-extracted values here — redact them as
                    // literals from the procedure log before it can be persisted
                    // (save_playwright_procedure), then run the pattern pass. The
                    // extracted_values map itself is returned intact so the user
                    // can review/save it; only the free-text log is scrubbed.
                    let secret_literals = collect_secret_literals(&values);
                    let procedure_log = scrub_secrets(&procedure_log, &secret_literals);
                    Ok(AutoCredBrowserResult {
                        session_id,
                        extracted_values: values,
                        procedure_log,
                        partial: false,
                        discovered_fields,
                        discovered_connector,
                    })
                }
                None => {
                    // Attempt partial extraction before giving up
                    if let Some(partial_values) =
                        extract_partial_values(&spawn_result.text_output, &field_keys)
                    {
                        tracing::info!(
                            session_id = %session_id,
                            found_keys = ?partial_values.as_object().map(|m| m.len()).unwrap_or(0),
                            "Partial extraction recovered some values"
                        );
                        let _ = app.emit(
                            STATUS_EVENT,
                            json!({
                                "session_id": session_id,
                                "status": "completed",
                            }),
                        );
                        Ok(AutoCredBrowserResult {
                            session_id,
                            extracted_values: partial_values,
                            procedure_log: String::new(),
                            partial: true,
                            discovered_fields: None,
                            discovered_connector: None,
                        })
                    } else {
                        // Build guidance that includes the last assistant message
                        // so the user sees WHY the session failed, not a generic message.
                        let guidance = match &session_ctx {
                            Some(ctx) if ctx.last_assistant_text.is_some() => {
                                let last = ctx.last_assistant_text.as_deref().unwrap_or("");
                                // Take the last meaningful sentence(s) from assistant text
                                let summary = last
                                    .lines()
                                    .rev()
                                    .filter(|l| {
                                        let t = l.trim();
                                        !t.is_empty() && !t.starts_with('{') && !t.starts_with("```")
                                    })
                                    .take(3)
                                    .collect::<Vec<_>>()
                                    .into_iter()
                                    .rev()
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                if summary.len() > 20 {
                                    format!("Claude reported: {summary}. You may need to set up this credential manually.")
                                } else {
                                    "The session completed but couldn't produce the expected credentials. The service may require manual steps (login, CAPTCHA, specific account permissions). Check the session log for details.".to_string()
                                }
                            }
                            _ => "The session completed but couldn't produce the expected credentials. The service may require manual steps (CAPTCHA, 2FA, paid plan). Try setting up manually.".to_string(),
                        };
                        // Write crash report for System Checks -- include raw output tail
                        let output_tail = if spawn_result.text_output.len() > 1000 {
                            &spawn_result.text_output[spawn_result.text_output.len() - 1000..]
                        } else {
                            &spawn_result.text_output
                        };
                        // Sanitize the raw output tail before it enters the crash
                        // report — it is verbatim CLI stdout and routinely
                        // contains the credential the session was extracting.
                        let extraction_detail = format!(
                            "Failed to extract credential values.\nOutput length: {} bytes\n\nLast output:\n{}",
                            spawn_result.text_output.len(),
                            scrub_secrets(output_tail, &[]),
                        );
                        write_subprocess_crash_report(
                            &app,
                            &state.db,
                            &session_id,
                            &request.connector_name,
                            &mode,
                            "extraction_failed",
                            &extraction_detail,
                            session_ctx.as_ref(),
                        );

                        let err = structured_error(
                            "extraction_failed",
                            "Failed to extract credential values from browser session output.",
                            &guidance,
                            true,
                            session_ctx,
                        );
                        let _ = app.emit(
                            STATUS_EVENT,
                            json!({
                                "session_id": session_id,
                                "status": "failed",
                                "error": &err,
                            }),
                        );
                        tracing::warn!(
                            session_id = %session_id,
                            output_len = spawn_result.text_output.len(),
                            "Failed to extract auto-cred browser result"
                        );
                        Err(AppError::External(err))
                    }
                }
            }
        }
    }
}

/// Save a playwright procedure for a connector type.
#[tauri::command]
pub async fn save_playwright_procedure(
    state: State<'_, Arc<AppState>>,
    connector_name: String,
    procedure_json: String,
    field_keys: String,
) -> Result<serde_json::Value, AppError> {
    crate::ipc_auth::require_privileged(&state, "save_playwright_procedure").await?;
    // Defense-in-depth: the procedure body is meant to be replay STEPS, not
    // values, but it is persisted UNENCRYPTED — pattern-scrub it before write so
    // a stray token that leaked into the step text never lands in the table.
    let procedure_json = scrub_secrets(&procedure_json, &[]);
    let proc = crate::db::repos::resources::playwright_procedures::save(
        &state.db,
        &connector_name,
        &procedure_json,
        &field_keys,
    )?;

    Ok(json!({
        "id": proc.id,
        "connector_name": proc.connector_name,
        "is_active": proc.is_active,
    }))
}

/// Get the active playwright procedure for a connector.
#[tauri::command]
pub async fn get_playwright_procedure(
    state: State<'_, Arc<AppState>>,
    connector_name: String,
) -> Result<Option<serde_json::Value>, AppError> {
    crate::ipc_auth::require_privileged(&state, "get_playwright_procedure").await?;
    let proc =
        crate::db::repos::resources::playwright_procedures::get_active(&state.db, &connector_name)?;

    Ok(proc.map(|p| {
        json!({
            "id": p.id,
            "connector_name": p.connector_name,
            "procedure_json": p.procedure_json,
            "field_keys": p.field_keys,
            "is_active": p.is_active,
            "created_at": p.created_at,
        })
    }))
}

/// Build a temporary MCP config JSON for the Playwright server.
/// Claude CLI accepts `--mcp-config <path>` pointing to a JSON file.
///
/// Returns a `NamedTempFile` with a random filename. The caller MUST keep this
/// handle alive until the CLI process finishes -- dropping it deletes the file,
/// preventing stale credential configs from lingering on disk.
///
/// `pub(crate)`: also used by companion browser-test turns (companion/session.rs).
pub(crate) fn build_playwright_mcp_config() -> Result<tempfile::NamedTempFile, String> {
    build_playwright_mcp_config_with_profile(None)
}

/// [`build_playwright_mcp_config`] with an optional browser profile directory,
/// passed to the server as `--user-data-dir <dir>` (flag checked against
/// `@playwright/mcp@0.0.83 --help`). The auto-credential session gives its
/// browser a fresh, uniquely named profile so the end-of-session sweep can
/// find exactly that browser and nothing else on the machine.
fn build_playwright_mcp_config_with_profile(
    profile_dir: Option<&std::path::Path>,
) -> Result<tempfile::NamedTempFile, String> {
    use std::io::Write;

    let config = playwright_mcp_config_json(profile_dir);

    let mut tmp = tempfile::Builder::new()
        .prefix("personas_mcp_")
        .suffix(".json")
        .tempfile()
        .map_err(|e| format!("Failed to create temp MCP config: {e}"))?;

    tmp.write_all(
        serde_json::to_string_pretty(&config)
            .map_err(|e| format!("Failed to serialize MCP config: {e}"))?
            .as_bytes(),
    )
    .map_err(|e| format!("Failed to write temp MCP config: {e}"))?;

    tmp.flush()
        .map_err(|e| format!("Failed to flush temp MCP config: {e}"))?;

    Ok(tmp)
}

/// The MCP config document for the Playwright server. Pure, so the args it
/// hands the server can be asserted without touching the filesystem.
fn playwright_mcp_config_json(profile_dir: Option<&std::path::Path>) -> serde_json::Value {
    // Same pinned version as the build-turn connectors (supply-chain policy,
    // see webbuild::mcp::PLAYWRIGHT_MCP_VERSION).
    let pkg = format!(
        "@playwright/mcp@{}",
        crate::webbuild::mcp::PLAYWRIGHT_MCP_VERSION
    );
    let mut args = vec![pkg];
    if let Some(dir) = profile_dir {
        args.push("--user-data-dir".to_string());
        args.push(dir.to_string_lossy().to_string());
    }
    personas_core::mcp_config::mcp_config_json([(
        "playwright",
        personas_core::mcp_config::McpServer::stdio("npx", args),
    )])
}

/// Leaf-name prefix of the per-session browser profile directory. The full
/// leaf (prefix + a fresh UUID + tempfile's random suffix) is the identity
/// token the orphan sweep matches on.
const AUTOCRED_PROFILE_PREFIX: &str = "personas_autocred_profile_";

/// A per-session Playwright browser profile: a temp directory whose unique
/// leaf name is the only thing the orphan sweep is allowed to match.
/// Dropping it removes the directory (and the provider cookies in it).
struct SessionBrowserProfile {
    dir: tempfile::TempDir,
    marker: String,
}

impl SessionBrowserProfile {
    fn create() -> Result<Self, String> {
        let dir = tempfile::Builder::new()
            .prefix(&format!(
                "{AUTOCRED_PROFILE_PREFIX}{}_",
                uuid::Uuid::new_v4().simple()
            ))
            .tempdir()
            .map_err(|e| format!("Failed to create browser profile dir: {e}"))?;
        let marker = dir
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| "Browser profile dir has no name".to_string())?;
        if !is_safe_sweep_marker(&marker) {
            return Err(format!(
                "Browser profile dir name is not sweepable: {marker}"
            ));
        }
        Ok(Self { dir, marker })
    }

    fn path(&self) -> &std::path::Path {
        self.dir.path()
    }

    /// Kill this session's browser (and the MCP server that carries the same
    /// profile path in its argv), then delete the profile directory.
    fn reap(self) {
        cleanup_orphaned_browsers(&self.marker);
        let path = self.dir.path().to_path_buf();
        if let Err(e) = self.dir.close() {
            // Chromium can hold file locks for a moment after it is killed;
            // the directory is in the OS temp dir either way.
            tracing::warn!(path = %path.display(), error = %e, "Could not remove auto-cred browser profile dir");
        }
    }
}

/// A sweep marker is interpolated into a PowerShell `-like` pattern and a
/// `pkill -f` regex, so it must carry no wildcard, regex or quote characters,
/// and must be long enough that it cannot match anything but our own profile.
fn is_safe_sweep_marker(marker: &str) -> bool {
    marker.starts_with(AUTOCRED_PROFILE_PREFIX)
        && marker.len() >= AUTOCRED_PROFILE_PREFIX.len() + 32
        && marker
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The process-kill command for the orphan sweep: program and argv. Matches
/// only command lines containing `marker` (this session's unique profile dir
/// name) and never the sweeping process itself.
fn orphan_sweep_command(marker: &str) -> (&'static str, Vec<String>) {
    if cfg!(windows) {
        (
            "powershell",
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                format!(
                    "Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and $_.CommandLine -like '*{marker}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}"
                ),
            ],
        )
    } else {
        ("pkill", vec!["-f".to_string(), marker.to_string()])
    }
}

/// Remove stale `personas_mcp_*.json` temp files left behind by crashed or
/// killed sessions.  The `tempfile` crate's `NamedTempFile` auto-deletes on
/// Drop, but that won't run if the process is killed (e.g. SIGKILL, Task
/// Manager on Windows).  We sweep the OS temp dir at session start.
fn cleanup_stale_mcp_temp_files() {
    let tmp_dir = std::env::temp_dir();
    if let Ok(entries) = std::fs::read_dir(&tmp_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("personas_mcp_")
                && name_str.ends_with(".json")
                && std::fs::remove_file(entry.path()).is_ok()
            {
                tracing::debug!(file = %name_str, "Cleaned up stale MCP temp file");
            }
        }
    }
}

/// Best-effort cleanup of Chromium processes that were spawned by the
/// Playwright MCP server.  When the Claude CLI exits (normally or via timeout /
/// crash), the MCP server's Chromium child may remain running and consume
/// 200-500 MB of memory per instance.
///
/// This is a best-effort sweep BY IDENTITY: it kills only processes whose
/// command line contains `marker`, the unique leaf name of the profile
/// directory this session passed as `--user-data-dir` (see
/// [`SessionBrowserProfile`]). It used to match the bare words `playwright` +
/// `chromium`, which killed every Playwright browser on the machine - other
/// terminals' MCP sessions and Personas' own concurrent browser users.
/// Windows uses PowerShell Get-CimInstance (WMIC is absent on many ARM64
/// installs); Unix uses `pkill -f`.
fn cleanup_orphaned_browsers(marker: &str) {
    if !is_safe_sweep_marker(marker) {
        tracing::warn!("Refusing an orphan-browser sweep with a non-unique marker");
        return;
    }
    let (program, args) = orphan_sweep_command(marker);
    let mut cmd = std::process::Command::new(program);
    cmd.args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let _ = cmd.output();
}

/// Cached result of the Playwright probe (answer rarely changes in-session).
static PLAYWRIGHT_PROBE: std::sync::Mutex<Option<(std::time::Instant, bool)>> =
    std::sync::Mutex::new(None);

/// Async wrapper around the npx probe. The raw probe runs `npx --yes
/// @playwright/mcp@<PLAYWRIGHT_MCP_VERSION> --help`, which can hit the npm registry and take
/// seconds-to-minutes on a cold cache — running it inline pinned a tokio
/// worker and froze the auto-cred UI. Off-thread with a 15s ceiling and a
/// 5-minute cache shared by session start and the upfront UI check.
async fn check_playwright_available_async() -> bool {
    const TTL: std::time::Duration = std::time::Duration::from_secs(300);
    if let Some((at, ok)) = *PLAYWRIGHT_PROBE.lock().expect("probe cache poisoned") {
        if at.elapsed() < TTL {
            return ok;
        }
    }
    let ok = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::task::spawn_blocking(check_playwright_available),
    )
    .await
    .ok()
    .and_then(|joined| joined.ok())
    .unwrap_or(false);
    *PLAYWRIGHT_PROBE.lock().expect("probe cache poisoned") = Some((std::time::Instant::now(), ok));
    ok
}

/// Check if Playwright MCP is likely to work (npx and @playwright/mcp available).
fn check_playwright_available() -> bool {
    let npx_cmd = if cfg!(windows) { "cmd" } else { "npx" };
    let pkg = format!(
        "@playwright/mcp@{}",
        crate::webbuild::mcp::PLAYWRIGHT_MCP_VERSION
    );
    let npx_args: Vec<&str> = if cfg!(windows) {
        vec!["/C", "npx", "--yes", pkg.as_str(), "--help"]
    } else {
        vec!["--yes", pkg.as_str(), "--help"]
    };

    match std::process::Command::new(npx_cmd)
        .args(&npx_args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

/// Extract URLs from a text string.
fn extract_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut search_from = 0;
    while search_from < text.len() {
        let remaining = &text[search_from..];
        let start = if let Some(pos) = remaining.find("https://") {
            pos
        } else if let Some(pos) = remaining.find("http://") {
            pos
        } else {
            break;
        };

        let url_start = search_from + start;
        let url_text = &text[url_start..];
        // Find end of URL: stop at whitespace, ), ], >, ", markdown chars, or end of string
        let end = url_text
            .find(|c: char| {
                c.is_whitespace()
                    || c == ')'
                    || c == ']'
                    || c == '>'
                    || c == '"'
                    || c == '\''
                    || c == '`'
                    || c == '*'
                    || c == '_'
            })
            .unwrap_or(url_text.len());
        let url = &url_text[..end];
        // Strip trailing punctuation
        let url = url.trim_end_matches(['.', ',', ';']);
        if url.len() > 10 {
            urls.push(url.to_string());
        }
        search_from = url_start + end;
    }
    urls
}

/// Kill a subprocess (and its tree, on Windows) by PID. Shared by the
/// explicit user-facing cancel command and the `MAX_TOOL_INVOCATIONS`
/// runaway-session guard, which needs to actively tear the process down
/// rather than just warn once the limit is crossed.
fn kill_pid(pid: u32) {
    tracing::info!(pid, "Killing auto-cred CLI subprocess");
    #[cfg(windows)]
    {
        // On Windows, use taskkill to kill the process tree (works on x64 + ARM64)
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(all(not(windows), not(target_os = "android")))]
    {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
}

/// Cancel a running auto-cred browser session by killing the CLI subprocess.
#[tauri::command]
pub async fn cancel_auto_cred_browser(state: State<'_, Arc<AppState>>) -> Result<(), AppError> {
    let pid = state.process_registry.take_pid("auto_cred");
    if let Some(pid) = pid {
        kill_pid(pid);
    }
    Ok(())
}

/// Check if Playwright MCP is available -- exposed as a Tauri command
/// so the frontend can decide the UI mode upfront.
#[tauri::command]
pub async fn check_auto_cred_playwright_available() -> Result<bool, AppError> {
    Ok(check_playwright_available_async().await)
}

/// Best-effort partial extraction: scan text for any field values even without
/// a proper `extracted_values` JSON block.
fn extract_partial_values(text: &str, field_keys: &[String]) -> Option<serde_json::Value> {
    let mut found = serde_json::Map::new();

    // Strategy 1: Find any JSON objects and check for matching keys
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') {
            if let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if let Some(map) = obj.as_object() {
                    for key in field_keys {
                        if found.contains_key(key) {
                            continue;
                        }
                        if let Some(val) = map.get(key) {
                            if let Some(s) = val.as_str() {
                                if !s.is_empty() {
                                    found.insert(
                                        key.clone(),
                                        serde_json::Value::String(s.to_string()),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Strategy 2: Look for "key": "value" patterns in the full text
    for key in field_keys {
        if found.contains_key(key) {
            continue;
        }
        let pattern = format!("\"{key}\"");
        if let Some(pos) = text.find(&pattern) {
            let after = &text[pos + pattern.len()..];
            if let Some(colon_pos) = after.find(':') {
                let value_area = after[colon_pos + 1..].trim_start();
                if let Some(stripped) = value_area.strip_prefix('"') {
                    if let Some(end_quote) = stripped.find('"') {
                        let val = &stripped[..end_quote];
                        if !val.is_empty() {
                            found.insert(key.clone(), serde_json::Value::String(val.to_string()));
                        }
                    }
                }
            }
        }
    }

    if found.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(found))
    }
}

/// Extract the JSON result from Claude's text output.
/// Looks for a JSON block containing `extracted_values`.
/// Returns (values, procedure_log, discovered_fields, connector_definition).
fn extract_browser_result(
    text: &str,
) -> Option<(
    serde_json::Value,
    String,
    Option<serde_json::Value>,
    Option<serde_json::Value>,
)> {
    fn extract_from_parsed(
        parsed: &serde_json::Value,
    ) -> Option<(
        serde_json::Value,
        String,
        Option<serde_json::Value>,
        Option<serde_json::Value>,
    )> {
        let values = parsed.get("extracted_values")?;
        let log = parsed
            .get("procedure_log")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let discovered_fields = parsed.get("discovered_fields").cloned();
        let discovered_connector = parsed.get("connector_definition").cloned();
        Some((values.clone(), log, discovered_fields, discovered_connector))
    }

    // Try to find a JSON block in the output
    // Look for ```json ... ``` blocks first
    if let Some(start) = text.find("```json") {
        let json_start = start + 7;
        if let Some(end) = text[json_start..].find("```") {
            let json_str = text[json_start..json_start + end].trim();
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(json_str) {
                if let Some(result) = extract_from_parsed(&parsed) {
                    return Some(result);
                }
            }
        }
    }

    // Fallback: try to find raw JSON with extracted_values
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') && trimmed.contains("extracted_values") {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if let Some(result) = extract_from_parsed(&parsed) {
                    return Some(result);
                }
            }
        }
    }

    // Last resort: try to parse the entire output as JSON
    let trimmed = text.trim();
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(result) = extract_from_parsed(&parsed) {
            return Some(result);
        }
    }

    None
}

// -- Tests ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Orphan-browser sweep: identity, not pattern -------------------------
    // These tests build commands and never run them: no real process is killed.

    fn fake_marker() -> String {
        format!(
            "{AUTOCRED_PROFILE_PREFIX}{}_abc123",
            uuid::Uuid::new_v4().simple()
        )
    }

    #[test]
    fn sweep_command_matches_only_the_session_marker() {
        let marker = fake_marker();
        let (_, args) = orphan_sweep_command(&marker);
        let joined = args.join(" ");
        assert!(
            joined.contains(&marker),
            "sweep must match the session marker: {joined}"
        );
        assert!(
            !joined.contains("*playwright*") && !joined.contains("*chromium*"),
            "sweep must not match the bare playwright/chromium words: {joined}"
        );
        assert!(!joined.contains("chromium.*playwright"), "{joined}");
        if cfg!(windows) {
            assert!(
                joined.contains("-ne $PID"),
                "sweep must exclude itself: {joined}"
            );
        }
    }

    #[test]
    fn sweep_markers_are_unique_per_session() {
        let a = SessionBrowserProfile::create().expect("profile a");
        let b = SessionBrowserProfile::create().expect("profile b");
        assert_ne!(a.marker, b.marker);
        assert_ne!(
            orphan_sweep_command(&a.marker).1,
            orphan_sweep_command(&b.marker).1
        );
        assert!(is_safe_sweep_marker(&a.marker));
        assert!(a.path().is_dir());
    }

    #[test]
    fn dropping_a_profile_deletes_its_directory() {
        let profile = SessionBrowserProfile::create().expect("profile");
        let path = profile.path().to_path_buf();
        assert!(path.is_dir());
        drop(profile);
        assert!(
            !path.exists(),
            "profile dir (provider cookies) must not outlive the session"
        );
    }

    #[test]
    fn unsafe_or_generic_markers_are_refused() {
        assert!(!is_safe_sweep_marker("playwright"));
        assert!(!is_safe_sweep_marker("chromium"));
        assert!(!is_safe_sweep_marker(AUTOCRED_PROFILE_PREFIX));
        let wildcard = format!("{AUTOCRED_PROFILE_PREFIX}{}*", "a".repeat(40));
        assert!(!is_safe_sweep_marker(&wildcard));
        let quoted = format!("{AUTOCRED_PROFILE_PREFIX}{}'", "a".repeat(40));
        assert!(!is_safe_sweep_marker(&quoted));
        assert!(is_safe_sweep_marker(&fake_marker()));
    }

    #[test]
    fn playwright_config_passes_the_profile_as_user_data_dir() {
        let dir = std::path::Path::new("/tmp/personas_autocred_profile_x");
        let cfg = playwright_mcp_config_json(Some(dir));
        let args: Vec<String> = cfg["mcpServers"]["playwright"]["args"]
            .as_array()
            .expect("args array")
            .iter()
            .map(|v| v.as_str().unwrap_or_default().to_string())
            .collect();
        let pos = args
            .iter()
            .position(|a| a == "--user-data-dir")
            .expect("--user-data-dir passed");
        assert_eq!(args[pos + 1], dir.to_string_lossy());
        assert!(args[0].starts_with("@playwright/mcp@"));
    }

    #[test]
    fn shared_playwright_config_is_unchanged_without_a_profile() {
        // browser_bridge / companion callers keep their exact behaviour.
        let cfg = playwright_mcp_config_json(None);
        let args = cfg["mcpServers"]["playwright"]["args"]
            .as_array()
            .expect("args array");
        assert_eq!(args.len(), 1);
    }

    #[test]
    fn test_dedup_first_text_emits_all() {
        let mut dd = StreamDedup::default();
        let delta = dd.assistant_delta("Hello world");
        assert_eq!(delta, Some("Hello world".to_string()));
    }

    #[test]
    fn test_dedup_exact_duplicate_skipped() {
        let mut dd = StreamDedup::default();
        dd.assistant_delta("Hello world");
        let delta = dd.assistant_delta("Hello world");
        assert_eq!(delta, None);
    }

    #[test]
    fn test_dedup_cumulative_emits_delta() {
        let mut dd = StreamDedup::default();
        dd.assistant_delta("Step 1: Go to");
        let delta = dd.assistant_delta("Step 1: Go to GitHub settings.\n\nStep 2:");
        assert!(delta.is_some());
        let d = delta.unwrap();
        assert!(d.contains("GitHub settings"));
        assert!(d.contains("Step 2:"));
        // Original prefix should NOT be in the delta
        assert!(!d.starts_with("Step 1: Go to"));
    }

    #[test]
    fn test_dedup_subset_skipped() {
        let mut dd = StreamDedup::default();
        dd.assistant_delta("Full text here with more content");
        // A shorter version of already-seen text -> skip
        let delta = dd.assistant_delta("Full text here");
        assert_eq!(delta, None);
    }

    #[test]
    fn test_dedup_new_turn_after_reset() {
        let mut dd = StreamDedup::default();
        dd.assistant_delta("Turn 1 text");
        dd.reset_turn();
        let delta = dd.assistant_delta("Turn 2 text");
        assert_eq!(delta, Some("Turn 2 text".to_string()));
    }

    #[test]
    fn test_dedup_system_init_once() {
        let mut dd = StreamDedup::default();
        assert!(dd.should_emit_system_init());
        assert!(!dd.should_emit_system_init());
    }

    #[test]
    fn test_dedup_message_exact() {
        let mut dd = StreamDedup::default();
        assert!(dd.should_emit_message("Navigating..."));
        assert!(!dd.should_emit_message("Navigating..."));
        assert!(dd.should_emit_message("Reading page..."));
    }

    #[test]
    fn test_dedup_message_reset_clears() {
        let mut dd = StreamDedup::default();
        dd.should_emit_message("Navigating...");
        dd.reset_turn();
        // After reset, same message should emit again
        assert!(dd.should_emit_message("Navigating..."));
    }

    #[test]
    fn test_extract_urls_basic() {
        let urls = extract_urls("Visit https://github.com/settings/tokens for tokens.");
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://github.com/settings/tokens");
    }

    #[test]
    fn test_extract_urls_multiple() {
        let urls = extract_urls("Go to https://a.com and https://b.com/path");
        assert_eq!(urls.len(), 2);
    }

    #[test]
    fn test_extract_urls_strips_trailing_punct() {
        let urls = extract_urls("Check https://example.com/api.");
        assert_eq!(urls[0], "https://example.com/api");
    }

    // -- Log-hygiene tests -----------------------------------------------------

    /// A high-entropy token we HOLD as an extracted value must be redacted as a
    /// literal even though `sanitize_secrets` alone would not recognize it.
    #[test]
    fn test_scrub_secrets_redacts_held_literal() {
        let seeded = "Zx9Qw7Rt2Vk8Ln4Mp0Bd6Yh3Sf1Gc5".to_string();
        let procedure =
            format!("Step 3: created key and copied {seeded} into the field, then saved.");
        let scrubbed = scrub_secrets(&procedure, std::slice::from_ref(&seeded));
        assert!(
            !scrubbed.contains(&seeded),
            "held literal must never survive: {scrubbed}"
        );
        assert!(scrubbed.contains("[redacted]"));
    }

    /// Pattern pass catches a keyed/prefixed token even with no held literals —
    /// this is the protection for streaming frames and the crash-log tail, which
    /// run before the final extracted-values map exists.
    #[test]
    fn test_scrub_secrets_pattern_pass_catches_keyed_token() {
        // Assembled at runtime so the contiguous provider-shaped token never
        // appears verbatim in source (keeps the secret scanner quiet) while
        // still exercising the real `sk_live_` pattern.
        let token = concat!("sk_live", "_ABCDEFGHIJKLMNOP0000");
        let frame = format!(r#"Extracted "api_key": "{token}""#);
        let scrubbed = scrub_secrets(&frame, &[]);
        assert!(!scrubbed.contains(token));
        assert!(scrubbed.contains("[secret]"));
    }

    /// The extracted-values → literal collection helper only surfaces non-empty
    /// string leaves (the material we must redact from persisted logs).
    #[test]
    fn test_collect_secret_literals() {
        // Split prefix so the token isn't contiguous in source (secret scanner).
        let ghp = concat!("ghp", "_seededTokenValue123456");
        let values = serde_json::json!({
            "api_key": ghp,
            "region": "us-east-1",
            "empty": "",
            "count": 3,
        });
        let literals = collect_secret_literals(&values);
        assert!(literals.contains(&ghp.to_string()));
        assert!(literals.contains(&"us-east-1".to_string()));
        assert!(!literals.iter().any(|s| s.is_empty()));
        assert_eq!(literals.len(), 2);
    }

    /// End-to-end: a seeded token present in BOTH the free-text log and the
    /// extracted map is gone from the persisted-shape procedure log.
    #[test]
    fn test_procedure_log_scrub_removes_seeded_token() {
        let seeded = "aB3dE6fG9hJ2kL5mN8pQ1rS4tU7vW0x".to_string();
        let values = serde_json::json!({ "token": seeded });
        let log = format!("Navigated, generated token {seeded}, pasted into form.");
        let literals = collect_secret_literals(&values);
        let scrubbed = scrub_secrets(&log, &literals);
        assert!(!scrubbed.contains(&seeded));
    }
}
