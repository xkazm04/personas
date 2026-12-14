//! The dispatch path itself: scan the finalized assistant text, parse each
//! op line, validate it against [`super::catalog`], and either auto-fire it
//! or persist an approval card.
//!
//! Moved verbatim out of the former single-file `dispatcher.rs`. The two
//! entry points and the ordered sequence of arms inside `dispatch_with_sys`
//! are byte-for-byte what they were before the split — ordering there is
//! behaviour.

use super::approvals::{insert_approval, note_dispatcher_rejection};
use super::canvas_control::validate_canvas_control;
use super::catalog::{
    ALLOWED_ACTIONS, ALLOWED_LAB_MODES, ALLOWED_ROUTES, ANCHOR_IDS, COMPOSE_MAX_STEPS,
    COMPOSE_MIN_STEPS, GUIDED_TOPICS, READ_OPS, READ_OPS_QUERY_OPTIONAL, READ_OP_QUERY_MAX,
};
use super::envelope::{repair_op_json, OpEnvelope};
use super::read_ops::{
    describe_context, describe_persona, describe_skill, list_runner_tasks, list_teams,
    note_op_rejection, note_read_op_result, refuse_proposal,
};
use super::research;
use super::types::{
    CanvasControlDispatch, CanvasPanelCompose, ChatCard, ComposedWalkthrough, Dispatched,
    MintedReport, NoteStatusChange, PointAt, CANVAS_CONTROL_MAX_PER_TURN, CANVAS_PANEL_MAX_BLOCKS,
    CANVAS_PANEL_SPEC_VERSION,
};
use crate::db::UserDbPool;
use crate::error::AppError;

/// Move a note that just produced a `show_ship_goals` card to `in_progress`.
///
/// Best-effort by design. The card is already validated and about to render;
/// failing the whole op because a status stamp did not stick would cost the
/// operator the decomposition to save a piece of bookkeeping. A note that is
/// not `published` is left alone — `draft` means he never pressed the pad's
/// "turn into goals" button (she reached for the note herself, which is
/// allowed), and `in_progress` means a card is already out there.
///
/// Returns whether the note actually moved, so the caller can report the move
/// in [`Dispatched::notepad_status_changes`] and the pad is told.
fn mark_note_in_flight(db: &crate::db::DbPool, note_id: &str) -> bool {
    use crate::db::models::NoteStatus;
    let current = match crate::db::repos::dev_tools::get_note(db, note_id) {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(note_id, error = %e, "notepad: could not read note for goals dispatch");
            return false;
        }
    };
    if current.status != NoteStatus::Published {
        return false;
    }
    match crate::db::repos::dev_tools::set_status(
        db,
        note_id,
        NoteStatus::InProgress,
        Some("athena_goals"),
        Some(&format!("note:{note_id}")),
        None,
        None,
    ) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(note_id, error = %e, "notepad: goals dispatch status stamp failed");
            false
        }
    }
}

/// Scan assistant text for op JSON blocks, persist them as approval rows,
/// and return cleaned text + the list of created approvals.
///
/// We accept two formats:
///   - One JSON object per line, prefixed with `OP:` for readability:
///     `OP: {"op": "propose_action", ...}`
///   - Bare lines that start with `{"op":` are also accepted.
///     Both forms get stripped from the cleaned text. Markdown code fences
///     containing JSON are not parsed (those are display-only).
pub fn dispatch(
    pool: &UserDbPool,
    session_id: &str,
    assistant_text: &str,
) -> Result<Dispatched, AppError> {
    dispatch_with_sys(pool, None, session_id, assistant_text)
}

/// Same as [`dispatch`], plus a handle on the *system* DB so the read-only
/// `describe_*` / `list_teams` ops can answer from the tables that actually
/// hold personas, dev contexts and teams. `sys_db: None` keeps every other
/// arm working exactly as before and makes the four read ops report that
/// the lookup surface is unavailable (the bench harness path, which builds
/// only a user DB).
pub fn dispatch_with_sys(
    pool: &UserDbPool,
    sys_db: Option<&crate::db::DbPool>,
    session_id: &str,
    assistant_text: &str,
) -> Result<Dispatched, AppError> {
    let mut out = Dispatched::default();
    let mut cleaned_lines: Vec<&str> = Vec::with_capacity(assistant_text.lines().count());

    for line in assistant_text.lines() {
        let trimmed = line.trim_start();

        // PROGRESS line: `PROGRESS: <short update>` — a live narration beat
        // Athena emits mid-turn (Variant B in
        // docs/features/companion/conversation-orchestration.md). The
        // frontend detects + speaks these the instant their line completes
        // in the stream; here we only strip them from the persisted reply so
        // they never appear in the final bubble.
        if let Some(beat) = trimmed.strip_prefix("PROGRESS:") {
            let beat = beat.trim();
            if !beat.is_empty() {
                out.progress_beats.push(beat.to_string());
            }
            continue;
        }

        // TTS line: `TTS: "..."` — a short, spoken-friendly version of
        // this turn's reply. We accept either a JSON-quoted string or
        // a bare-text rest (more forgiving for short lines). Stripped
        // from display so the user sees only the visual reply.
        if let Some(rest) = trimmed.strip_prefix("TTS:") {
            let rest = rest.trim();
            // Try JSON-string parse first (handles escapes); fall back
            // to surrounding-quote strip; otherwise take rest as-is.
            let candidate = serde_json::from_str::<String>(rest)
                .ok()
                .unwrap_or_else(|| {
                    rest.trim_matches(|c: char| c == '"' || c == '\'')
                        .to_string()
                });
            let trimmed_text = candidate.trim().to_string();
            if !trimmed_text.is_empty() {
                // First TTS line wins; ignore subsequent ones to keep
                // the spoken version a single coherent utterance.
                if out.tts_text.is_none() {
                    out.tts_text = Some(trimmed_text);
                } else {
                    out.warnings
                        .push("multiple TTS lines, keeping first".into());
                }
            }
            continue;
        }

        // Quick-reply line: `QR: [...]` — list of preset user-message
        // labels Athena offers. Stripped from display, surfaced as
        // chip buttons on the assistant bubble.
        if let Some(rest) = trimmed.strip_prefix("QR:") {
            match serde_json::from_str::<Vec<String>>(rest.trim()) {
                Ok(opts) => {
                    for opt in opts {
                        let opt = opt.trim().to_string();
                        if !opt.is_empty() && out.quick_replies.len() < 6 {
                            out.quick_replies.push(opt);
                        }
                    }
                }
                Err(e) => {
                    out.warnings.push(format!("QR parse error: {e}"));
                    cleaned_lines.push(line);
                }
            }
            continue;
        }

        // Extract an op payload. Accept `OP:` at line start, a bare `{"op"` line,
        // OR an `OP: {…}` marker that appears mid-line — Athena sometimes prefixes
        // a word on the same line ("Building it. OP: {…}"), which would otherwise be
        // silently dropped. In the mid-line case the prose before the marker is kept
        // for display so only the op JSON is stripped.
        let payload = if let Some(rest) = trimmed.strip_prefix("OP:") {
            rest.trim()
        } else if trimmed.starts_with("{\"op\"") {
            trimmed
        } else if let Some(idx) = trimmed.find("OP:") {
            let after = trimmed[idx + 3..].trim_start();
            if after.starts_with('{') {
                let before = trimmed[..idx].trim_end();
                if !before.is_empty() {
                    cleaned_lines.push(before);
                }
                after
            } else {
                cleaned_lines.push(line);
                continue;
            }
        } else {
            cleaned_lines.push(line);
            continue;
        };

        // Parse the op JSON — with a bounded brace-completion fallback.
        // LLMs occasionally drop trailing `}`s on long single-line op JSON
        // (observed live 2026-07-04: an 1100-char `dev_improve` op missing
        // exactly its final envelope brace — the assistant prose claimed a
        // dispatch that never landed, the op vanished as a parse warning).
        // `repair_op_json` appends only the missing closing braces, only
        // when the line doesn't end inside a string literal — a syntactic
        // completion, never a semantic guess. Anything unrepairable keeps
        // the original parse error.
        let parsed = serde_json::from_str::<OpEnvelope>(payload).or_else(|orig_err| {
            match repair_op_json(payload) {
                Some(fixed) => serde_json::from_str::<OpEnvelope>(&fixed).map_err(|_| orig_err),
                None => Err(orig_err),
            }
        });
        match parsed {
            // open_route bypasses the approval flow: validate the route
            // and queue a navigation event. No card, no click. The chat
            // panel stays open; the sidebar switches behind it.
            // open_lab also bypasses approval — pure UI navigation
            // (jump to a persona's editor + select a lab mode).
            // compose_dashboard auto-fires too: validate the widgets
            // array, build a JSON spec body, queue it for session.rs
            // to persist + emit a navigate event. The dashboard write
            // is a small idempotent overwrite — friction-free.
            Ok(env) if env.op == "propose_action" && env.action == "compose_dashboard" => {
                let widgets = env.params.get("widgets");
                let widgets_arr = widgets.and_then(|v| v.as_array());
                if widgets_arr.is_none() || widgets_arr.unwrap().is_empty() {
                    out.warnings
                        .push("compose_dashboard: `widgets` must be a non-empty array".into());
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Athena dashboard");
                let now = chrono::Utc::now().to_rfc3339();
                let spec = serde_json::json!({
                    "title": title,
                    "widgets": widgets,
                    "updated_at": now,
                });
                out.dashboards.push(spec.to_string());
            }
            Ok(env)
                if env.op == "propose_action"
                    && matches!(
                        env.action.as_str(),
                        "show_persona_overview" | "show_connected_services" | "show_decisions"
                    ) =>
            {
                // Inline chat-cards. Map the action name to a cockpit widget kind
                // and forward the params blob as `config`. Auto-fire; no approval.
                let kind = match env.action.as_str() {
                    "show_persona_overview" => "persona_overview",
                    "show_connected_services" => "connected_services",
                    "show_decisions" => "decisions_panel",
                    _ => unreachable!(),
                };
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let config = env
                    .params
                    .get("config")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                out.chat_cards.push(ChatCard {
                    kind: kind.to_string(),
                    title,
                    config,
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_recent_decisions" => {
                // Compact recall card — surfaces 1-5 of the most recent
                // saved decisions for a given persona_context as small
                // chips. Lighter than a full show_decision_log card;
                // intended for "by the way, you decided..." inline
                // reminders. Widget fetches the actual rows on mount
                // via companion_list_design_decisions.
                let persona_context = env
                    .params
                    .get("persona_context")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if persona_context.is_empty() {
                    out.warnings.push(
                        "show_recent_decisions: `persona_context` (persona id, build session id, or intent string) is required so the widget knows what to fetch"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                let limit = env
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(3)
                    .clamp(1, 5);
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "recent_decisions".to_string(),
                    title,
                    config: serde_json::json!({
                        "persona_context": persona_context,
                        "limit": limit,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_design_capabilities" => {
                // Onboarding-style card for the design-family. Athena
                // emits this when a user asks "what can you help me
                // design?" — surfaces her vocabulary (walkthrough, use
                // cases, triggers, model tier, observability, ready
                // recap) so the user knows what to ask for. Content is
                // mostly hardcoded in the widget; the op carries just an
                // optional intro line Athena composes for context.
                let intro = env
                    .params
                    .get("intro")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "design_capabilities".to_string(),
                    title,
                    config: serde_json::json!({ "intro": intro }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_persona_ready" => {
                // End-of-design recap. Athena rolls up all the design
                // decisions (intent line, use cases, triggers, model
                // tier, observability) into one build-ready card with a
                // primary "Commit to build" button that fires the same
                // prefill flow as the walkthrough's build button.
                let intent_line = env
                    .params
                    .get("summary")
                    .and_then(|s| s.get("intent_line"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if intent_line.is_empty() {
                    out.warnings.push(
                        "show_persona_ready: summary.intent_line is required (the refined one-sentence persona purpose used for prefill)".into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                let recommended = env
                    .params
                    .get("recommended_action")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("interactive");
                if !matches!(
                    recommended,
                    "build_oneshot" | "interactive" | "use_template"
                ) {
                    out.warnings.push(format!(
                        "show_persona_ready: recommended_action must be build_oneshot|interactive|use_template, got `{recommended}`"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let summary = env
                    .params
                    .get("summary")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "persona_ready".to_string(),
                    title,
                    config: serde_json::json!({
                        "intent": intent,
                        "summary": summary,
                        "recommended_action": recommended,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_decision_log" => {
                // Decision-log card — audit trail of design choices Athena
                // made during the current conversation. Each entry has a
                // label (what was decided), choice (what was picked), and
                // rationale (one sentence why). Helps the user retrace
                // reasoning later — "why did we pick Sonnet?" — without
                // re-running the conversation.
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let decisions = env
                    .params
                    .get("decisions")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if decisions.is_empty() {
                    out.warnings.push(
                        "show_decision_log: `decisions` must be a non-empty array of {label, choice, rationale} objects"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                if decisions.len() > 12 {
                    out.warnings.push(format!(
                        "show_decision_log: {} decisions is too many — cap at 8 per card; split into multiple ops if needed",
                        decisions.len()
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let mut missing_field: Option<&'static str> = None;
                for d in &decisions {
                    for field in ["label", "choice", "rationale"] {
                        if d.get(field)
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .is_none()
                        {
                            missing_field = Some(field);
                            break;
                        }
                    }
                    if missing_field.is_some() {
                        break;
                    }
                }
                if let Some(field) = missing_field {
                    out.warnings.push(format!(
                        "show_decision_log: every decision needs a non-empty `{field}`"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Best-effort persist to companion_design_decision so
                // the audit trail survives session reloads. Errors are
                // logged but don't fail the dispatch — the chat-card
                // still renders even if the write doesn't land.
                let inputs: Vec<crate::companion::brain::decisions::DecisionInput<'_>> = decisions
                    .iter()
                    .filter_map(|d| {
                        let label = d.get("label").and_then(|v| v.as_str())?;
                        let choice = d.get("choice").and_then(|v| v.as_str())?;
                        let rationale = d.get("rationale").and_then(|v| v.as_str())?;
                        let decision_timestamp = d.get("timestamp").and_then(|v| v.as_str());
                        Some(crate::companion::brain::decisions::DecisionInput {
                            label,
                            choice,
                            rationale,
                            decision_timestamp,
                        })
                    })
                    .collect();
                // `intent` doubles as `persona_context` for now — it's
                // either a persona id, build session id, or the intent
                // string itself; all queryable for "decisions about X".
                let persona_context: Option<&str> = if intent.is_empty() {
                    None
                } else {
                    Some(intent)
                };
                if let Err(e) = crate::companion::brain::decisions::save_batch(
                    pool,
                    session_id,
                    persona_context,
                    &inputs,
                ) {
                    tracing::warn!(error = %e, "design-decision persist failed (chat-card still rendered)");
                }

                out.chat_cards.push(ChatCard {
                    kind: "decision_log".to_string(),
                    title,
                    config: serde_json::json!({
                        "intent": intent,
                        "decisions": decisions,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_observability_plan" => {
                // Observability plan card — the 7th readiness item from
                // cycle-6 doctrine. Two sections: error handling (what
                // escalates to manual review + how) and success metric
                // (which signal is tracked + target).
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let error_handling = env
                    .params
                    .get("error_handling")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                if !error_handling.is_object() {
                    out.warnings.push(
                        "show_observability_plan: `error_handling` must be an object {triggers: [string], escalation: string}"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                let success_metric = env
                    .params
                    .get("success_metric")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                if !success_metric.is_object() {
                    out.warnings.push(
                        "show_observability_plan: `success_metric` must be an object {kind, description, target?}"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                let metric_kind = success_metric
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !matches!(
                    metric_kind,
                    "count_by_status" | "cost_per_run" | "latency" | "custom"
                ) {
                    out.warnings.push(format!(
                        "show_observability_plan: success_metric.kind must be count_by_status|cost_per_run|latency|custom, got `{metric_kind}`"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "observability_plan".to_string(),
                    title,
                    config: serde_json::json!({
                        "intent": intent,
                        "error_handling": error_handling,
                        "success_metric": success_metric,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_model_tier_choice" => {
                // Model-tier recommendation card. Athena compares the
                // three tiers (haiku / sonnet / opus) for a specific
                // persona intent, marking one as recommended with the
                // rationale from cycle-6 doctrine's tier-selection
                // heuristics. Auto-fire (no approval) — it's an
                // explanation, not a write.
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let recommended = env
                    .params
                    .get("recommended")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if !matches!(recommended, "haiku" | "sonnet" | "opus") {
                    out.warnings.push(format!(
                        "show_model_tier_choice: `recommended` must be haiku|sonnet|opus, got `{recommended}`"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let tiers = env
                    .params
                    .get("tiers")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if tiers.is_empty() {
                    out.warnings.push(
                        "show_model_tier_choice: `tiers` must be a non-empty array of {tier, rationale}"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                // Each tier entry needs a valid tier slug and a non-
                // empty rationale; the recommended one is identified
                // by matching `tier` against the top-level `recommended`
                // field (we don't trust per-row `recommended` booleans
                // to be self-consistent).
                let mut bad_tier: Option<String> = None;
                for t in &tiers {
                    let slug = t.get("tier").and_then(|v| v.as_str()).unwrap_or("");
                    if !matches!(slug, "haiku" | "sonnet" | "opus") {
                        bad_tier = Some(slug.to_string());
                        break;
                    }
                    let rationale = t
                        .get("rationale")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if rationale.is_empty() {
                        bad_tier = Some(format!("{slug} (empty rationale)"));
                        break;
                    }
                }
                if let Some(bad) = bad_tier {
                    out.warnings.push(format!(
                        "show_model_tier_choice: invalid tier entry `{bad}`"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "model_tier_choice".to_string(),
                    title,
                    config: serde_json::json!({
                        "intent": intent,
                        "recommended": recommended,
                        "tiers": tiers,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_trigger_set" => {
                // Trigger-decomposition card. Same family as use_case_set:
                // Athena composes 1-4 trigger configurations applying
                // cycle-6 doctrine's "one trigger condition → one persona
                // response shape" grain test. Each entry has label,
                // source, condition; optional grain + idempotency notes.
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let triggers = env
                    .params
                    .get("triggers")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if triggers.is_empty() {
                    out.warnings.push(
                        "show_trigger_set: `triggers` must be a non-empty array of {label, source, condition} objects"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                if triggers.len() > 6 {
                    out.warnings.push(format!(
                        "show_trigger_set: {} triggers is too many — cap at 4 per card; split into multiple ops if needed",
                        triggers.len()
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                // Validate each trigger has the required fields up front
                // so the widget renders cleanly.
                let mut missing: Option<&'static str> = None;
                for tr in &triggers {
                    for field in ["label", "source", "condition"] {
                        if tr
                            .get(field)
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .is_none()
                        {
                            missing = Some(field);
                            break;
                        }
                    }
                    if missing.is_some() {
                        break;
                    }
                }
                if let Some(field) = missing {
                    out.warnings.push(format!(
                        "show_trigger_set: every trigger needs a non-empty `{field}`"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "trigger_set".to_string(),
                    title,
                    config: serde_json::json!({
                        "intent": intent,
                        "triggers": triggers,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_use_case_set" => {
                // Use-case decomposition card. Athena supplies an intent
                // + a list of 3-5 use cases tagged golden / variant /
                // out_of_scope, applying the use-case coverage rules
                // from the persona-design best-practices doctrine.
                // Auto-fire (no approval) — it's a structured suggestion
                // for the user to review.
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let use_cases = env
                    .params
                    .get("use_cases")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if use_cases.is_empty() {
                    out.warnings.push(
                        "show_use_case_set: `use_cases` must be a non-empty array of {label, role, description} objects"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                if use_cases.len() > 8 {
                    out.warnings.push(format!(
                        "show_use_case_set: {} use cases is too many — cap at 5 per card; split into multiple ops if needed",
                        use_cases.len()
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                // Validate role enum on every entry up front so a single
                // bad row doesn't slip through and confuse the widget.
                let mut bad_role: Option<String> = None;
                for uc in &use_cases {
                    let role = uc.get("role").and_then(|v| v.as_str()).unwrap_or("");
                    if !matches!(role, "golden" | "variant" | "out_of_scope") {
                        bad_role = Some(role.to_string());
                        break;
                    }
                }
                if let Some(role) = bad_role {
                    out.warnings.push(format!(
                        "show_use_case_set: `role` must be golden|variant|out_of_scope, got `{role}`"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "use_case_set".to_string(),
                    title,
                    config: serde_json::json!({
                        "intent": intent,
                        "use_cases": use_cases,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_browser_test_report" => {
                // Browser-test verdict card (Athena × browser tester arc,
                // Phase 3). Emitted at the END of a browser-test turn so the
                // result lands as a structured, scannable artifact instead of
                // prose-only. Auto-fire — the test itself was the gated act;
                // the report is just its output.
                let url = env
                    .params
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let steps = env
                    .params
                    .get("steps")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if steps.is_empty() || steps.len() > 12 {
                    out.warnings.push(format!(
                        "show_browser_test_report: `steps` must be 1-12 {{label, result, evidence?}} rows, got {}",
                        steps.len()
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let mut bad_result: Option<String> = None;
                for s in &steps {
                    let r = s.get("result").and_then(|v| v.as_str()).unwrap_or("");
                    if !matches!(r, "pass" | "fail" | "warn") {
                        bad_result = Some(r.to_string());
                        break;
                    }
                }
                if let Some(r) = bad_result {
                    out.warnings.push(format!(
                        "show_browser_test_report: `result` must be pass|fail|warn, got `{r}`"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let defects = env
                    .params
                    .get("defects")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if defects.len() > 8 {
                    out.warnings.push(format!(
                        "show_browser_test_report: cap `defects` at 8, got {}",
                        defects.len()
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let console_errors = env
                    .params
                    .get("console_errors")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().take(20).cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                let security_notes = env
                    .params
                    .get("security_notes")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().take(5).cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "browser_test_report".to_string(),
                    title,
                    config: serde_json::json!({
                        "url": url,
                        "project_name": env.params.get("project_name").and_then(|v| v.as_str()).unwrap_or(""),
                        // Goal-UAT linkage: when this report is a goal's acceptance
                        // gate, the directive injects goal_id so the card can close
                        // the gate on a clean pass.
                        "goal_id": env.params.get("goal_id").and_then(|v| v.as_str()).unwrap_or(""),
                        "steps": steps,
                        "defects": defects,
                        "console_errors": console_errors,
                        "security_notes": security_notes,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_template_suggestions" => {
                // Template-match card. Athena supplies the intent text; the
                // widget calls `companion_match_templates` on mount to
                // fetch the actual matches (we don't query the system DB
                // from here — dispatcher only has UserDbPool). Auto-fire,
                // no approval — the suggestions are a pointer, not an
                // action.
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if intent.is_empty() {
                    out.warnings.push(
                        "show_template_suggestions: `intent` (the user's described persona purpose) is required"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                let limit = env
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(3)
                    .clamp(1, 5);
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "template_suggestions".to_string(),
                    title,
                    config: serde_json::json!({
                        "intent": intent,
                        "limit": limit,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_persona_walkthrough" => {
                // Persona-design walkthrough — long-form markdown plan
                // Athena composes for a specific intent, pulling from the
                // `concepts/persona-design-best-practices.md` doctrine.
                // Auto-fire (no approval); it's a suggestion to read, not
                // an action to commit. Config is just `{ intent, content }`
                // — the widget renders the markdown as-is.
                let content = env
                    .params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if content.is_empty() {
                    out.warnings
                        .push("show_persona_walkthrough: `content` (markdown) is required".into());
                    cleaned_lines.push(line);
                    continue;
                }
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.chat_cards.push(ChatCard {
                    kind: "persona_walkthrough".to_string(),
                    title,
                    config: serde_json::json!({
                        "intent": intent,
                        "content": content,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "compose_cockpit" => {
                let widgets = env.params.get("widgets");
                let widgets_arr = widgets.and_then(|v| v.as_array());
                if widgets_arr.is_none() || widgets_arr.unwrap().is_empty() {
                    out.warnings
                        .push("compose_cockpit: `widgets` must be a non-empty array".into());
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Cockpit");
                let now = chrono::Utc::now().to_rfc3339();
                let spec = serde_json::json!({
                    "title": title,
                    "widgets": widgets,
                    "updated_at": now,
                });
                out.cockpits.push(spec.to_string());
            }
            Ok(env) if env.op == "propose_action" && env.action == "explain_in_cockpit" => {
                // Ephemeral explanation overlay (orb decision `0` flow). Unlike
                // compose_cockpit, widget kinds are validated here: an
                // explanation with a hallucinated kind renders as an error box
                // at the worst possible moment (the user just asked for help),
                // so unknown kinds are dropped with a warning instead.
                const EXPLAIN_KINDS: &[&str] = &[
                    "verdict",
                    "flow_steps",
                    "comparison_cards",
                    "timeline",
                    "stat_grid",
                    "log_excerpt",
                    "text_callout",
                    "metric_spark",
                    "issue_list",
                ];
                let widgets_arr = env
                    .params
                    .get("widgets")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let mut kept: Vec<serde_json::Value> = Vec::new();
                for w in widgets_arr {
                    let kind = w.get("kind").and_then(|k| k.as_str()).unwrap_or("");
                    if EXPLAIN_KINDS.contains(&kind) {
                        kept.push(w);
                    } else {
                        out.warnings.push(format!(
                            "explain_in_cockpit: dropped unknown widget kind `{kind}`"
                        ));
                    }
                }
                if kept.is_empty() {
                    out.warnings.push(
                        "explain_in_cockpit: `widgets` must be a non-empty array of known kinds"
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Explanation");
                let decision_id = env
                    .params
                    .get("decision_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let now = chrono::Utc::now().to_rfc3339();
                let spec = serde_json::json!({
                    "title": title,
                    "decision_id": decision_id,
                    "widgets": kept,
                    "updated_at": now,
                });
                out.explain_cockpits.push(spec.to_string());
            }
            // ─────────────────────────────────────────────────────────────
            // WP3 — composing a panel beside the Mastermind canvas.
            //
            // The canvas is the artifact she acts IN, so a composed surface
            // docks there rather than becoming another chat card. Auto-fire,
            // no approval: a SurfaceSpec renders information and PROPOSES
            // actions, and every one of those is consent-gated at click time
            // by SurfaceRenderer. What gets validated here is the two things
            // the frontend cannot re-check: that the slug is an island she
            // actually read out of the published scene (not a demo island,
            // not an invention), and that the spec is a v1 envelope with
            // blocks in it.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "compose_canvas_panel" => {
                let slug = env
                    .params
                    .get("slug")
                    .or_else(|| env.params.get("project"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                // Without the system DB there is no published scene to check
                // the slug against, and an unvalidated slug is exactly what
                // this op exists to prevent. Fail closed.
                let Some(db) = sys_db else {
                    out.warnings.push(
                        "compose_canvas_panel could not be validated: the canvas snapshot is \
                         not reachable from this turn. Tell the user rather than composing."
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                };
                let slug = match crate::companion::canvas::resolve_scene_slug(db, slug) {
                    Ok(s) => s,
                    Err(reason) => {
                        out.warnings.push(format!("compose_canvas_panel: {reason}"));
                        cleaned_lines.push(line);
                        continue;
                    }
                };
                let spec = env.params.get("spec");
                let blocks = spec
                    .and_then(|s| s.get("blocks"))
                    .and_then(|v| v.as_array());
                let envelope_ok =
                    spec.and_then(|s| s.get("surface")).and_then(|v| v.as_str()) == Some("v1");
                match (envelope_ok, blocks) {
                    (true, Some(b)) if !b.is_empty() && b.len() <= CANVAS_PANEL_MAX_BLOCKS => {
                        out.canvas_panels.push(CanvasPanelCompose {
                            slug,
                            spec_version: CANVAS_PANEL_SPEC_VERSION,
                            spec: spec.map(|s| s.to_string()).unwrap_or_default(),
                        });
                    }
                    (_, Some(b)) if b.len() > CANVAS_PANEL_MAX_BLOCKS => {
                        out.warnings.push(format!(
                            "compose_canvas_panel: {} blocks exceeds the cap of \
                             {CANVAS_PANEL_MAX_BLOCKS}. Compose the ones that matter.",
                            b.len()
                        ));
                        cleaned_lines.push(line);
                    }
                    _ => {
                        out.warnings.push(
                            "compose_canvas_panel: `spec` must be a SurfaceSpec v1 envelope — \
                             {\"surface\":\"v1\",\"title\":…,\"blocks\":[…]} with at least one block."
                                .into(),
                        );
                        cleaned_lines.push(line);
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // WP4 — steering the Mastermind canvas (`canvas_control`).
            //
            // The v2 door onto the frontend's canvas action grammar
            // (`canvasActionStore`): camera verbs plus the zoom-gated popover
            // opens. Auto-fire, no approval: every accepted kind is
            // reversible VIEW state and mutates nothing — the same consent
            // posture as compose. Rust validates what the frontend cannot:
            // that any slug names an island in the PUBLISHED scene, that the
            // kind is one the grammar speaks, and that bands / numbers are
            // well-formed. The settled result (band, camera, refusal) comes
            // back through `companion_canvas_control_result` as a System
            // episode on the next turn.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "canvas_control" => {
                if out.canvas_controls.len() >= CANVAS_CONTROL_MAX_PER_TURN {
                    out.warnings.push(format!(
                        "canvas_control: more than {CANVAS_CONTROL_MAX_PER_TURN} steering \
                         actions in one turn is camera thrash; the extras were dropped."
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let Some(db) = sys_db else {
                    out.warnings.push(
                        "canvas_control could not be validated: the canvas snapshot is not \
                         reachable from this turn. Tell the user rather than steering blind."
                            .into(),
                    );
                    cleaned_lines.push(line);
                    continue;
                };
                match validate_canvas_control(db, &env.params) {
                    Ok(action_json) => out.canvas_controls.push(CanvasControlDispatch {
                        action: action_json,
                    }),
                    Err(reason) => {
                        out.warnings.push(format!("canvas_control: {reason}"));
                        cleaned_lines.push(line);
                    }
                }
            }
            Ok(env) if env.op == "propose_action" && env.action == "open_lab" => {
                let persona_id = env
                    .params
                    .get("persona_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mode = env
                    .params
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if persona_id.is_empty() || mode.is_empty() {
                    out.warnings
                        .push("open_lab: missing `persona_id` or `mode`".into());
                    cleaned_lines.push(line);
                    continue;
                }
                if !ALLOWED_LAB_MODES.contains(&mode) {
                    out.warnings.push(format!(
                        "rejected lab mode `{mode}` (expected one of {ALLOWED_LAB_MODES:?})"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                out.lab_opens
                    .push((persona_id.to_string(), mode.to_string()));
            }
            // Phase F/G: `use_connector` is gated PER CAPABILITY (see the
            // `cap.requires_approval` branch near the end of this arm):
            // read-only capabilities auto-fire through the background-job
            // worker (no approval card — friction the user explicitly
            // rejected for list/get calls); write/mutation capabilities route
            // through an approval card instead. Validation happens here so a
            // hallucinated connector/capability surfaces as a system episode
            // (Athena reads it next turn) instead of a wasted job queue slot.
            //
            // Rejection visibility: every rejection path below also
            // writes a System episode via `note_dispatcher_rejection`
            // so Athena's *next* turn knows her last `use_connector`
            // got dropped — closes the silent-prod-no-op pattern the
            // 2026-05-27 stress run surfaced (5 turns claimed action
            // but produced no job because the dispatcher silently
            // stripped the OP).
            // `research` (athena-browser-react): a background web-research job
            // on the ASIDE tier. Auto-fire and read-only, so no card: it changes
            // nothing but the job table, and the findings return as a proactive
            // `job_completed` turn in THIS conversation. Accepted in the short
            // line the constitution teaches and in the standard envelope;
            // `research::research_request` reads either. What the user sees
            // this turn is whatever prose she wrote around the line.
            Ok(env) if research::is_research(&env) => {
                let (question, context) = match research::research_request(payload, &env) {
                    Ok(parsed) => parsed,
                    Err(reason) => {
                        out.warnings.push(format!("rejected research: {reason}"));
                        cleaned_lines.push(line);
                        continue;
                    }
                };
                let job_params = serde_json::json!({
                    "question": question,
                    "context": context,
                });
                let title = research::research_title(&question);
                if let Err(e) = crate::companion::jobs::enqueue_task(
                    pool,
                    crate::companion::jobs::research::KIND,
                    &job_params,
                    None,
                    Some(&title),
                    // parent_turn_id: the episode id is not known here, as for
                    // `use_connector` below.
                    None,
                    Some(session_id),
                ) {
                    out.warnings
                        .push(format!("research: background-job enqueue failed: {e}"));
                    cleaned_lines.push(line);
                    continue;
                }
                // Strip the OP line from display; her prose around it stays.
            }
            Ok(env) if env.op == "propose_action" && env.action == "use_connector" => {
                let connector_name = env
                    .params
                    .get("connector_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let capability = env
                    .params
                    .get("capability")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if connector_name.is_empty() || capability.is_empty() {
                    note_dispatcher_rejection(
                        pool,
                        session_id,
                        connector_name,
                        capability,
                        "missing `connector_name` or `capability` field",
                    );
                    out.warnings
                        .push("use_connector: missing `connector_name` or `capability`".into());
                    cleaned_lines.push(line);
                    continue;
                }
                // Verify the connector is pinned + enabled in the
                // sidebar before queuing — saves the worker from
                // running with no credentials accessible. Always-active
                // builtins (local_drive, personas_database, codebase,
                // …) bypass this check: they have no credentials to
                // pin and the user doesn't need to opt in.
                let bypass_pin_gate =
                    crate::companion::connectors::is_always_active_builtin(connector_name);
                if !bypass_pin_gate {
                    match crate::companion::connectors::list(pool) {
                        Ok(active) => {
                            let row = active.iter().find(|c| c.connector_name == connector_name);
                            match row {
                                Some(r) if !r.enabled => {
                                    let reason = format!(
                                        "`{connector_name}` is pinned but disabled — ask the user to toggle it on, or pivot to a wired+enabled connector"
                                    );
                                    note_dispatcher_rejection(
                                        pool,
                                        session_id,
                                        connector_name,
                                        capability,
                                        &reason,
                                    );
                                    out.warnings.push(format!("use_connector: {reason}"));
                                    cleaned_lines.push(line);
                                    continue;
                                }
                                None => {
                                    let reason = format!(
                                        "`{connector_name}` is not pinned in the sidebar — ask the user to pin it via the vault, or pivot to a wired connector"
                                    );
                                    note_dispatcher_rejection(
                                        pool,
                                        session_id,
                                        connector_name,
                                        capability,
                                        &reason,
                                    );
                                    out.warnings.push(format!("use_connector: {reason}"));
                                    cleaned_lines.push(line);
                                    continue;
                                }
                                _ => {} // pinned + enabled — proceed.
                            }
                        }
                        Err(e) => {
                            let reason =
                                format!("connector list query failed ({e}) — internal DB issue");
                            note_dispatcher_rejection(
                                pool,
                                session_id,
                                connector_name,
                                capability,
                                &reason,
                            );
                            out.warnings
                                .push(format!("use_connector: connector list failed: {e}"));
                            cleaned_lines.push(line);
                            continue;
                        }
                    }
                }
                // Validate capability against the registry.
                let caps = crate::companion::connectors::capabilities_for(connector_name);
                let cap_match = caps.and_then(|cs| cs.iter().find(|c| c.slug == capability));
                let Some(cap) = cap_match else {
                    let known_list: Vec<&str> = caps
                        .map(|cs| cs.iter().map(|c| c.slug).collect())
                        .unwrap_or_default();
                    let reason = format!(
                        "capability `{capability}` not in `{connector_name}` registry; known capabilities: {known_list:?}"
                    );
                    note_dispatcher_rejection(
                        pool,
                        session_id,
                        connector_name,
                        capability,
                        &reason,
                    );
                    out.warnings.push(format!("use_connector: {reason}"));
                    cleaned_lines.push(line);
                    continue;
                };

                // Approval-gated capabilities (writes to user-visible
                // external surfaces — post a message, send an email,
                // run a mutation) route through the approval card path
                // instead of auto-firing. Read-only capabilities
                // (list_*, get_*) auto-fire as before. The flag is
                // declared on `ConnectorCapability::requires_approval`.
                if cap.requires_approval {
                    match insert_approval(pool, session_id, &env) {
                        Ok(created) => out.approvals.push(created),
                        Err(e) => {
                            let reason = format!(
                                "approval-card insert for `{connector_name}.{capability}` failed: {e}"
                            );
                            note_dispatcher_rejection(
                                pool,
                                session_id,
                                connector_name,
                                capability,
                                &reason,
                            );
                            out.warnings.push(format!("use_connector: {reason}"));
                        }
                    }
                    // Strip the OP line from display; the approval
                    // card now carries the action.
                    continue;
                }

                // Auto-fire path: enqueue. Job worker picks it up within
                // seconds and appends a system episode with the result;
                // chat is never blocked.
                let job_params = serde_json::json!({
                    "connector_name": connector_name,
                    "capability": capability,
                    "args": env.params.get("args").cloned().unwrap_or(serde_json::json!({})),
                });
                let task_title = format!("Calling {connector_name}");
                if let Err(e) = crate::companion::jobs::enqueue_task(
                    pool,
                    "connector_use",
                    &job_params,
                    None,
                    Some(&task_title),
                    None, // parent_turn_id threaded in phase 2 (episode id not yet known here)
                    Some(session_id), // owning conversation (multiconv P1)
                ) {
                    let reason = format!(
                        "background-job enqueue failed for `{connector_name}.{capability}`: {e}"
                    );
                    note_dispatcher_rejection(
                        pool,
                        session_id,
                        connector_name,
                        capability,
                        &reason,
                    );
                    out.warnings.push(format!("use_connector: {reason}"));
                    cleaned_lines.push(line);
                    continue;
                }
                // Strip the OP line from display — Athena's prose
                // around it remains. Don't push to cleaned_lines.
            }
            // A2: autonomous continuation. Athena emits this when she
            // wants the system to give her another turn (after a short
            // delay) so she can keep working without user input. Only
            // honored when the session is in autonomous mode — session.rs
            // gates the actual schedule. We strip the line from display
            // either way so the user never sees the directive verbatim.
            Ok(env) if env.op == "propose_action" && env.action == "continue_autonomously" => {
                let rationale = env
                    .params
                    .get("rationale")
                    .and_then(|v| v.as_str())
                    .unwrap_or("(no rationale)");
                tracing::debug!(rationale = %rationale, "athena: continue_autonomously requested");
                out.requests_continuation = true;
                // Don't push to cleaned_lines — strip the directive.
            }
            Ok(env) if env.op == "propose_action" && env.action == "open_route" => {
                let route = env
                    .params
                    .get("route")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if route.is_empty() {
                    out.warnings.push("open_route: missing `route`".into());
                    cleaned_lines.push(line);
                    continue;
                }
                if !ALLOWED_ROUTES.contains(&route) {
                    out.warnings.push(format!("rejected route `{route}`"));
                    cleaned_lines.push(line);
                    continue;
                }
                out.navigations.push(route.to_string());
            }
            // ─────────────────────────────────────────────────────────────
            // WP2 — the editable multi-session fleet plan.
            //
            // Athena drafts what she would start (typed turn or spoken turn —
            // voice reaches the same `send()` path, so nothing here may assume
            // a typed origin), the CHAT card lets the user edit and confirm,
            // and only then does anything spawn. Auto-fire, no approval card:
            // the card itself IS the consent surface.
            //
            // Everything is validated HERE, at the door, against the same
            // boundaries `fleet_dispatch` enforces at fire time — so a plan
            // that renders is a plan that can actually run. Rejection follows
            // the arm convention: a warning Athena reads next turn, and the op
            // line stripped from the visible reply.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "show_fleet_plan" => {
                let intent = env
                    .params
                    .get("operation_intent")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let rows = env
                    .params
                    .get("rows")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                // The cwd rule needs the system DB (`dev_projects`). Without it
                // we cannot prove containment, so we fail CLOSED rather than
                // render an unvalidated plan whose Confirm button spawns
                // permission-skipping terminals.
                let Some(db) = sys_db else {
                    out.warnings.push(
                        "show_fleet_plan could not be validated: the project registry is not \
                         reachable from this turn. Tell the user rather than proposing a plan."
                            .into(),
                    );
                    continue;
                };
                match crate::commands::companion::approvals::validate_fleet_plan(db, intent, &rows)
                {
                    Ok((intent, plan)) => {
                        let rows_json: Vec<serde_json::Value> = plan
                            .iter()
                            .map(|r| {
                                serde_json::json!({
                                    "cwd": r.cwd,
                                    "objective": r.objective,
                                    "skill": r.skill,
                                    "label": r.label,
                                    "model": r.model,
                                    "effort": r.effort,
                                })
                            })
                            .collect();
                        out.chat_cards.push(ChatCard {
                            kind: "fleet_plan".to_string(),
                            title: env
                                .params
                                .get("title")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            config: serde_json::json!({
                                "operation_intent": intent,
                                "rows": rows_json,
                            }),
                        });
                    }
                    Err(reason) => {
                        out.warnings
                            .push(format!("rejected show_fleet_plan: {reason}"));
                        cleaned_lines.push(line);
                        continue;
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // WP3 — the editable ship milestone.
            //
            // The same contract as `show_fleet_plan` one arm up, aimed at the
            // Ship layer instead of the fleet: Athena proposes a WHOLE
            // milestone (name, goal, scope members), the chat card is where
            // the operator edits and drops rows, and nothing is written until
            // Confirm. Auto-fire, no approval card — the card IS the consent
            // surface — and NOT an `ALLOWED_ACTIONS` entry, so there is no
            // executor arm and no second list to drift.
            //
            // Every id is resolved HERE against the real registry, by the same
            // validator the confirm path re-runs. A milestone whose members
            // do not exist is not a milestone.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "show_ship_milestone" => {
                let project_slug = env
                    .params
                    .get("project_slug")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let name = env
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let goal = env
                    .params
                    .get("goal")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                // `goal` is the milestone's TITLE and is length-bounded as one;
                // the prose belongs here. Splitting them is what stops a
                // paragraph rendering where a heading goes — see
                // SHIP_MILESTONE_GOAL_MAX.
                let description = env
                    .params
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let rows = env
                    .params
                    .get("rows")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                // Resolving a project, its use cases and its goals all need the
                // system DB. Without it there is no way to tell a real id from
                // an invented one, so we fail CLOSED rather than render a card
                // whose Confirm button would write a milestone full of
                // hallucinated members.
                let Some(db) = sys_db else {
                    out.warnings.push(
                        "show_ship_milestone could not be validated: the project registry is \
                         not reachable from this turn. Tell the user rather than proposing a \
                         milestone."
                            .into(),
                    );
                    continue;
                };
                match crate::commands::companion::approvals::validate_ship_milestone(
                    db,
                    project_slug,
                    name,
                    goal,
                    description,
                    &rows,
                ) {
                    Ok(plan) => {
                        let rows_json: Vec<serde_json::Value> = plan
                            .rows
                            .iter()
                            .map(|r| {
                                serde_json::json!({
                                    "item_kind": r.item_kind,
                                    "item_id": r.item_id,
                                    "description": r.description,
                                })
                            })
                            .collect();
                        out.chat_cards.push(ChatCard {
                            kind: "ship_milestone".to_string(),
                            title: env
                                .params
                                .get("title")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            config: serde_json::json!({
                                "project_id": plan.project_id,
                                "name": plan.name,
                                "goal": plan.goal,
                                // The PROSE. It was read from the params, length-
                                // checked, carried through validation into
                                // `plan.description` — whose own doc comment says
                                // "where the paragraph goes now" — and then dropped
                                // right here, so `AthenaShipMilestoneCard`'s
                                // `config?.description` was always undefined and the
                                // card's description box always rendered empty.
                                //
                                // The same field's READ path had the same defect on
                                // the same day: `describe_ship_milestone` selected
                                // `m.description` into its struct and never printed
                                // it. Broken in both directions, independently,
                                // neither able to see the other.
                                "description": plan.description,
                                "rows": rows_json,
                            }),
                        });
                    }
                    Err(reason) => {
                        out.warnings
                            .push(format!("rejected show_ship_milestone: {reason}"));
                        cleaned_lines.push(line);
                        continue;
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // The editable goal decomposition (2026-08-25).
            //
            // Third card op, same contract as the two above, aimed at the one
            // thing the Ship layer could not do: CREATE a goal. `resolve_item`
            // refuses an id that does not resolve, so `show_ship_milestone`
            // and `set_ship_scope` can only ever bind goals that already
            // exist — while the constitution tells her that an idea with no
            // home yet IS a goal bound to the milestone. This arm is the verb
            // for that sentence.
            //
            // The project is never in the payload: it is read off the
            // milestone row, inside the validator. So there is nothing here
            // for a proposal to point at the wrong project with.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "show_ship_goals" => {
                let milestone_id = env
                    .params
                    .get("milestone_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let goals = env
                    .params
                    .get("goals")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                // Optional, and only ever set when the decomposition is of a
                // Notepad note. An empty string is not a note id — treat it as
                // absent rather than carrying "" into the card config.
                let note_id = env
                    .params
                    .get("note_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                // Resolving the milestone, its project and that project's
                // existing goals all need the system DB. Without it there is
                // no way to tell a NEW goal from one that already exists, so
                // we fail CLOSED rather than render a card whose Confirm
                // button would duplicate every objective it names.
                let Some(db) = sys_db else {
                    out.warnings.push(
                        "show_ship_goals could not be validated: the project registry is not \
                         reachable from this turn. Tell the user rather than proposing goals."
                            .into(),
                    );
                    continue;
                };
                match crate::commands::companion::approvals::validate_ship_goals(
                    db,
                    milestone_id,
                    &goals,
                ) {
                    Ok(plan) => {
                        let rows_json: Vec<serde_json::Value> = plan
                            .rows
                            .iter()
                            .map(|r| {
                                serde_json::json!({
                                    "title": r.title,
                                    "description": r.description,
                                    "context_id": r.context_id,
                                    // Present so the card can say "this one
                                    // already exists, confirming binds it"
                                    // BEFORE he presses the button. It is
                                    // recomputed at confirm time; this copy is
                                    // display only.
                                    "existing_id": r.existing_id,
                                })
                            })
                            .collect();
                        out.chat_cards.push(ChatCard {
                            kind: "ship_goals".to_string(),
                            title: env
                                .params
                                .get("title")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            config: serde_json::json!({
                                "milestone_id": plan.milestone_id,
                                "milestone_name": plan.milestone_name,
                                "rows": rows_json,
                                // Present only when the decomposition came out
                                // of a Notepad note. The confirm path carries
                                // it back so the note can be stamped completed
                                // with the goal ids it produced — without it
                                // the pad has no way to learn that the thing it
                                // dispatched actually landed.
                                "note_id": note_id,
                            }),
                        });
                        // The note is now IN FLIGHT: a card exists that will
                        // create goals from it. Stamping the status here rather
                        // than at confirm time is deliberate — the pad must
                        // stop offering "turn into goals" the moment a card is
                        // on screen, or a second card duplicates the first.
                        if let Some(nid) = note_id.as_deref() {
                            if mark_note_in_flight(db, nid) {
                                out.notepad_status_changes.push(NoteStatusChange {
                                    note_id: nid.to_string(),
                                    status: crate::db::models::NoteStatus::InProgress,
                                });
                            }
                        }
                    }
                    Err(reason) => {
                        out.warnings
                            .push(format!("rejected show_ship_goals: {reason}"));
                        cleaned_lines.push(line);
                        continue;
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // Suggestions INTO a note (2026-09-05).
            //
            // Fourth card op, and the only one whose consent surface is not
            // only the chat: the same rows render as inline blocks inside the
            // note, at the heading each one anchors to, where an edit to a
            // document is actually judged. Each row is accepted, edited or
            // rejected on its own (`notepad_resolve_suggestion`); there is no
            // batch Confirm, because "apply all eight of her paragraphs" is not
            // a decision anybody makes about their own writing.
            //
            // Fails CLOSED without the app database for the same reason
            // `show_ship_goals` does: a rendered card whose Accept button
            // writes into a note we could not prove exists is worse than no
            // card and a warning she reads next turn.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "show_note_suggestions" => {
                let note_id = env
                    .params
                    .get("note_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let rows = env
                    .params
                    .get("rows")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let Some(db) = sys_db else {
                    out.warnings.push(
                        "show_note_suggestions could not be validated: the notepad is not \
                         reachable from this turn. Tell the user rather than proposing edits."
                            .into(),
                    );
                    continue;
                };
                match crate::commands::infrastructure::dev_tools::validate_note_suggestions(
                    db, note_id, &rows,
                ) {
                    Ok(plan) => {
                        out.chat_cards.push(ChatCard {
                            kind: "note_suggestions".to_string(),
                            title: env
                                .params
                                .get("title")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            config: plan.config(),
                        });
                    }
                    Err(reason) => {
                        out.warnings
                            .push(format!("rejected show_note_suggestions: {reason}"));
                        cleaned_lines.push(line);
                        continue;
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // `comment_on_note` (note-overview-cycle): Athena posts a reply
            // on a note's thread. Auto-fire and deliberately so — the thread
            // IS a conversation, the operator asked her into it (the pad's
            // Comment action is a pointer turn telling her to answer with this
            // op), and a comment changes no note, no status, no body. The
            // result lands as a System episode like a read op's, so a refused
            // comment (unknown note, empty body) is an ANSWER she reads next
            // turn rather than a silent drop.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "comment_on_note" => {
                let note_id = env
                    .params
                    .get("note_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let body_md = env
                    .params
                    .get("body_md")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(db) = sys_db else {
                    note_read_op_result(
                        pool,
                        session_id,
                        "comment_on_note",
                        note_id,
                        "The comment was not posted: the notepad is not reachable from this \
                         turn. Tell the operator rather than retrying.",
                    );
                    out.warnings
                        .push("comment_on_note: the notepad is not reachable".into());
                    continue;
                };
                match crate::companion::note_ops::comment_on_note(db, note_id, body_md) {
                    crate::companion::note_ops::CommentOnNote::Posted(comment) => {
                        note_read_op_result(
                            pool,
                            session_id,
                            "comment_on_note",
                            &comment.note_id,
                            "Posted on the note's thread. The operator sees it on the pad.",
                        );
                        out.note_comments.push(comment);
                    }
                    crate::companion::note_ops::CommentOnNote::Refused(why) => {
                        note_read_op_result(pool, session_id, "comment_on_note", note_id, &why);
                        out.warnings.push(format!("comment_on_note refused: {why}"));
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // `standup_decide` (app-standup): Athena writes the decision he
            // agreed in this conversation onto ONE card of a DRAFT standup.
            // Auto-fire: it edits his own draft while he decides it, it is
            // reversible on the page, and the go-gate (a press on the Standup
            // page) still stands between it and any dispatch; the op can
            // never open, arm or end a standup. The outcome lands as a System
            // episode like `comment_on_note`'s, so a refusal (non-draft,
            // unknown card) is an answer she reads, not a silent drop.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "standup_decide" => {
                let item_id = env
                    .params
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                match crate::companion::standup::decide::decide(pool, &env.params) {
                    crate::companion::standup::decide::StandupDecide::Applied {
                        standup_id,
                        item,
                    } => {
                        // Name the project for her answer; without the
                        // registry the card's project id stands in.
                        let project_name = item.project_id.as_deref().and_then(|pid| {
                            sys_db.and_then(|db| {
                                crate::db::repos::dev_tools::get_project_by_id(db, pid).ok()
                            })
                        });
                        let summary = crate::companion::standup::decide::summary(
                            project_name.as_ref().map(|p| p.name.as_str()),
                            &item,
                        );
                        note_read_op_result(pool, session_id, "standup_decide", &item_id, &summary);
                        if !out.standup_updates.contains(&standup_id) {
                            out.standup_updates.push(standup_id);
                        }
                    }
                    crate::companion::standup::decide::StandupDecide::Refused(why) => {
                        note_read_op_result(pool, session_id, "standup_decide", &item_id, &why);
                        out.warnings.push(format!("standup_decide refused: {why}"));
                    }
                }
            }
            Ok(env)
                if env.op == "propose_action" && env.action == "show_persona_creation_offer" =>
            {
                // Offer card: "Build it for me" vs "Show me how to build it".
                // Athena emits this when a user describes a persona they want.
                // Auto-fire — the user picks from the two buttons; the widget
                // owns the build-prefill / walkthrough-trigger wiring on click.
                let intent = env
                    .params
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if intent.is_empty() {
                    out.warnings
                        .push("show_persona_creation_offer: missing `intent`".into());
                    cleaned_lines.push(line);
                    continue;
                }
                out.chat_cards.push(ChatCard {
                    kind: "persona_creation_offer".to_string(),
                    title: None,
                    config: serde_json::json!({ "intent": intent }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "show_walkthrough_offer" => {
                // Generalized "Show me / Just tell me" offer for any guided
                // walkthrough (E3). Auto-fire; the widget owns the click wiring.
                // `topic` must be a real, allow-listed walkthrough.
                let topic = env
                    .params
                    .get("topic")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let summary = env
                    .params
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if topic.is_empty() {
                    out.warnings
                        .push("show_walkthrough_offer: missing `topic`".into());
                    cleaned_lines.push(line);
                    continue;
                }
                // Generative Tours: a topic OUTSIDE the static registry is no
                // longer rejected — it is offered as a *generative* walkthrough
                // ("Show me" composes a tour via `compose_tour` instead of
                // playing a registry script). Sanitize free-text topics hard:
                // they render in the widget and seed the compose prompt.
                let is_static = GUIDED_TOPICS.contains(&topic);
                if !is_static && topic.len() > 120 {
                    out.warnings.push(format!(
                        "rejected walkthrough offer topic (too long: {} chars)",
                        topic.len()
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                out.chat_cards.push(ChatCard {
                    kind: "walkthrough_offer".to_string(),
                    title: None,
                    config: serde_json::json!({
                        "topic": topic,
                        "summary": summary,
                        "generative": !is_static,
                    }),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "start_guided_walkthrough" => {
                // Auto-fire: launch a registry-defined guided walkthrough (orb
                // glides + element glow + narration). The step content lives in
                // the frontend registry (`guidance/walkthroughs.ts`); Athena
                // only names a topic, which we validate against the allow-list.
                let topic = env
                    .params
                    .get("topic")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if topic.is_empty() {
                    out.warnings
                        .push("start_guided_walkthrough: missing `topic`".into());
                    cleaned_lines.push(line);
                    continue;
                }
                if !GUIDED_TOPICS.contains(&topic) {
                    out.warnings.push(format!(
                        "rejected guided walkthrough topic `{topic}` (expected one of {GUIDED_TOPICS:?})"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                out.guide_walkthroughs.push(topic.to_string());
            }
            Ok(env) if env.op == "propose_action" && env.action == "point_at" => {
                // Auto-fire: ring one allow-listed UI anchor + narrate it (no
                // pre-authored topic). The anchor names a stable target from the
                // shared catalog; narration is the line Athena wrote this turn.
                let anchor = env
                    .params
                    .get("anchor")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let narration = env
                    .params
                    .get("narration")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if anchor.is_empty() || narration.is_empty() {
                    out.warnings
                        .push("point_at: missing `anchor` or `narration`".into());
                    cleaned_lines.push(line);
                    continue;
                }
                if !ANCHOR_IDS.contains(&anchor) {
                    out.warnings.push(format!(
                        "rejected point_at anchor `{anchor}` (expected one of {ANCHOR_IDS:?})"
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                out.point_ats.push(PointAt {
                    anchor: anchor.to_string(),
                    narration: narration.to_string(),
                });
            }
            Ok(env) if env.op == "propose_action" && env.action == "compose_walkthrough" => {
                // Auto-fire: a runtime-assembled multi-step tour over catalog
                // anchors. Validate every step (anchor in catalog + non-empty
                // narration) and the overall length; reject the whole tour on
                // any bad step so a half-broken walkthrough never runs.
                let raw_steps = env.params.get("steps").and_then(|v| v.as_array());
                let Some(raw_steps) = raw_steps else {
                    out.warnings
                        .push("compose_walkthrough: missing `steps` array".into());
                    cleaned_lines.push(line);
                    continue;
                };
                if raw_steps.len() < COMPOSE_MIN_STEPS || raw_steps.len() > COMPOSE_MAX_STEPS {
                    out.warnings.push(format!(
                        "rejected compose_walkthrough: {} steps (expected {COMPOSE_MIN_STEPS}-{COMPOSE_MAX_STEPS})",
                        raw_steps.len()
                    ));
                    cleaned_lines.push(line);
                    continue;
                }
                let mut steps = Vec::with_capacity(raw_steps.len());
                let mut bad: Option<String> = None;
                for s in raw_steps {
                    let anchor = s.get("anchor").and_then(|v| v.as_str()).unwrap_or("");
                    let narration = s
                        .get("narration")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    if anchor.is_empty() || narration.is_empty() {
                        bad = Some("a step is missing `anchor` or `narration`".into());
                        break;
                    }
                    if !ANCHOR_IDS.contains(&anchor) {
                        bad = Some(format!("unknown anchor `{anchor}`"));
                        break;
                    }
                    steps.push(PointAt {
                        anchor: anchor.to_string(),
                        narration: narration.to_string(),
                    });
                }
                if let Some(reason) = bad {
                    out.warnings
                        .push(format!("rejected compose_walkthrough: {reason}"));
                    cleaned_lines.push(line);
                    continue;
                }
                let title = env
                    .params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                out.composed_walkthroughs
                    .push(ComposedWalkthrough { title, steps });
            }
            Ok(env) if env.op == "propose_action" && env.action == "compose_tour" => {
                // Generative Tours: a full persisted tour (vs the ephemeral
                // `compose_walkthrough` above). Every step is proven against
                // the generated tour-anchor manifest — an unknown spotlight
                // anchor, sidebar section, or sub-tab setter rejects the
                // WHOLE tour with a warning Athena sees next turn. Valid
                // specs are persisted by session.rs via `tours::save_tour`
                // and surface in the Learning timeline with the
                // composed-by-Athena badge.
                let topic = env
                    .params
                    .get("topic")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 120)
                    .unwrap_or("walkthrough");
                match crate::companion::tours::validate_tour_spec(&env.params) {
                    Ok((title, description, steps)) => {
                        out.composed_tours.push(
                            serde_json::json!({
                                "topic": topic,
                                "title": title,
                                "description": description,
                                "steps": steps,
                            })
                            .to_string(),
                        );
                    }
                    Err(reason) => {
                        out.warnings
                            .push(format!("rejected compose_tour: {reason}"));
                        cleaned_lines.push(line);
                        continue;
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // Layered voice: `show_report` (auto-fire). The detail that does
            // not belong in the layer-one reply goes into a report the reply
            // links to as `[phrase](ref:report/new)`. The row is written HERE,
            // before any event goes out, so the card and the rewritten link
            // both point at something that exists (the durable-first rule the
            // actionable cards follow). Its status is `unread`, never
            // `pending`: a report is not waiting on him.
            // ─────────────────────────────────────────────────────────────
            Ok(env)
                if env.op == "show_report"
                    || (env.op == "propose_action" && env.action == "show_report") =>
            {
                let fields = super::refs::op_fields(&env.op, &env.params, payload);
                let report = match super::refs::parse_show_report(&fields) {
                    Ok(r) => r,
                    Err(reason) => {
                        out.warnings.push(format!("rejected show_report: {reason}"));
                        continue;
                    }
                };
                match crate::companion::reports::insert_report(
                    pool,
                    session_id,
                    None,
                    &report.title,
                    report.summary.as_deref(),
                    &report.body,
                ) {
                    Ok(id) => {
                        out.chat_cards.push(ChatCard {
                            kind: crate::companion::reports::REPORT_KIND.to_string(),
                            title: Some(report.title),
                            config: serde_json::json!({
                                "reportId": id,
                                "summary": report.summary,
                            }),
                        });
                        out.reports.push(MintedReport { id });
                    }
                    Err(e) => {
                        out.warnings
                            .push(format!("show_report could not be saved: {e}"));
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // Layered voice: `adjust_register` (auto-fire from chat). He asked
            // for longer or shorter replies, so the register moves now, source
            // `operator`. The same action name is also in `ALLOWED_ACTIONS`
            // for the OTHER door: a reflection-originated proposal the sleep
            // cycle files as an approval row directly (never through this
            // text path), executed by `execute_adjust_register` with source
            // `reflection`. This arm sits ahead of the generic approval arm,
            // so a chat op never becomes a card.
            // ─────────────────────────────────────────────────────────────
            Ok(env)
                if env.op == "adjust_register"
                    || (env.op == "propose_action" && env.action == "adjust_register") =>
            {
                let fields = super::refs::op_fields(&env.op, &env.params, payload);
                let applied = super::refs::parse_adjust_register(&fields).and_then(
                    |(scope, sentences, reason)| {
                        crate::companion::register::apply_op(
                            pool,
                            &scope,
                            sentences,
                            reason.as_deref(),
                            "operator",
                        )
                        .map_err(|e| e.to_string())
                    },
                );
                if let Err(reason) = applied {
                    out.warnings
                        .push(format!("rejected adjust_register: {reason}"));
                }
            }
            // ─────────────────────────────────────────────────────────────
            // Lifecycle v2: the lifecycle proposal card.
            //
            // Same contract as `show_ship_milestone`: auto-fire, no approval
            // row, the durable card IS the consent surface, and NOT an
            // `ALLOWED_ACTIONS` entry. The whole proposed document is resolved
            // and validated here against the project's current version, by
            // the same validator the confirm command re-runs.
            //
            // Unlike the ship arms, a rejection ALSO lands as an episode:
            // `out.warnings` never reaches Athena in production, so a
            // warnings-only rejection is a silent failure from her side.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && env.action == "show_lifecycle_proposal" => {
                let built = match sys_db {
                    Some(db) => {
                        crate::companion::lifecycle_ops::build_proposal_card(db, &env.params)
                    }
                    None => Err(
                        "the project registry is not reachable from this turn, so the \
                                 proposal could not be validated. Tell the user rather than \
                                 proposing."
                            .to_string(),
                    ),
                };
                let config = built.and_then(|card| {
                    serde_json::to_value(&card)
                        .map_err(|e| format!("the card could not be serialized: {e}"))
                });
                match config {
                    Ok(config) => out.chat_cards.push(ChatCard {
                        kind: crate::companion::lifecycle_ops::LIFECYCLE_PROPOSAL_KIND.to_string(),
                        title: env
                            .params
                            .get("title")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        config,
                    }),
                    Err(reason) => {
                        note_op_rejection(pool, session_id, "show_lifecycle_proposal", &reason);
                        out.warnings
                            .push(format!("rejected show_lifecycle_proposal: {reason}"));
                        cleaned_lines.push(line);
                        continue;
                    }
                }
            }
            // ─────────────────────────────────────────────────────────────
            // Detail-on-demand read ops (auto-fire, read-only, no approval).
            //
            // The prompt carries a BOUNDED index of personas / dev contexts
            // / skills (see `prompt::format_persona_index` and friends).
            // These four ops are the other half of that contract: the index
            // is deliberately truncated, so Athena needs a cheap way to pull
            // one full record — and `assign_team` needs a `team_id` that the
            // always-on index does not carry at all.
            //
            // They are special-case arms rather than ALLOWED_ACTIONS entries
            // on purpose: an entry there requires a matching executor, and
            // the two lists have diverged before. An arm that does the whole
            // job here cannot diverge from anything. Nothing mutates; the
            // result is appended as a System episode so it lands in the next
            // turn's recall, the same channel `note_dispatcher_rejection`
            // uses.
            // ─────────────────────────────────────────────────────────────
            Ok(env) if env.op == "propose_action" && READ_OPS.contains(&env.action.as_str()) => {
                let query = env
                    .params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .or_else(|| env.params.get("persona_id").and_then(|v| v.as_str()))
                    .or_else(|| env.params.get("context_id").and_then(|v| v.as_str()))
                    .or_else(|| env.params.get("name").and_then(|v| v.as_str()))
                    .or_else(|| env.params.get("slug").and_then(|v| v.as_str()))
                    // `describe_lifecycle` is taught with `{project}`.
                    .or_else(|| env.params.get("project").and_then(|v| v.as_str()))
                    .map(str::trim)
                    .unwrap_or("");
                let action = env.action.as_str();
                if query.is_empty() && !READ_OPS_QUERY_OPTIONAL.contains(&action) {
                    let reason =
                        format!("`{action}` needs a `query` param (the name or id to look up)");
                    note_read_op_result(pool, session_id, action, query, &reason);
                    out.warnings.push(format!("{action}: missing `query`"));
                    continue;
                }
                if query.len() > READ_OP_QUERY_MAX {
                    let reason = format!(
                        "`{action}` query was {} chars; keep it to a name or id (max {READ_OP_QUERY_MAX})",
                        query.len()
                    );
                    note_read_op_result(pool, session_id, action, "", &reason);
                    out.warnings.push(format!("{action}: query too long"));
                    continue;
                }
                let body = match action {
                    "describe_skill" => describe_skill(sys_db, query),
                    // Reads the companion pool, not the app DB, so it answers
                    // even on a turn where `sys_db` is unreachable — which is
                    // exactly a turn where knowing the brain's own state
                    // matters most.
                    "describe_brain_health" => {
                        crate::companion::brain::health::describe_brain_health(pool)
                    }
                    // Browser control (WP3). Reads process statics (the
                    // backend registry, the lease table) plus `browser_sites`
                    // from the app DB; `sys_db` is threaded through the arm
                    // below so this one only handles the no-DB case honestly.
                    "browser_status" => match sys_db {
                        Some(db) => {
                            crate::commands::companion::approvals::browser_status_answer(db)
                        }
                        None => "`browser_status` could not run: the app database is not \
                                 reachable from this turn, so the Whitelist cannot be read. \
                                 Say so rather than guessing which origins are allowed."
                            .to_string(),
                    },
                    _ => match sys_db {
                        Some(db) => match action {
                            "describe_persona" => describe_persona(db, query),
                            "describe_context" => describe_context(db, query),
                            "describe_canvas_project" => {
                                crate::companion::canvas::describe_canvas_project(db, query)
                            }
                            "describe_canvas_freshness" => {
                                crate::companion::canvas::describe_canvas_freshness(db, query)
                            }
                            "list_runner_tasks" => list_runner_tasks(db, query),
                            "describe_skill_fleet" => {
                                crate::companion::knowledge_ops::describe_skill_fleet(db, query)
                            }
                            "describe_ship_milestone" => {
                                crate::companion::ship_ops::describe_ship_milestone(db, query)
                            }
                            "describe_note" => crate::companion::note_ops::describe_note(db, query),
                            // Lifecycle v2: reads repo files and runs git
                            // through `lifecycle::snapshot`; bounded (one
                            // project, max 20 commits).
                            "describe_lifecycle" => {
                                crate::companion::lifecycle_ops::describe_lifecycle(db, query)
                            }
                            _ => list_teams(db, query),
                        },
                        None => format!(
                            "`{action}` could not run: the app database is not \
                             reachable from this turn. Tell the user rather \
                             than guessing an id."
                        ),
                    },
                };
                note_read_op_result(pool, session_id, action, query, &body);
            }
            Ok(mut env) if env.op == "propose_action" => {
                if !ALLOWED_ACTIONS.contains(&env.action.as_str()) {
                    let w = refuse_proposal(
                        pool,
                        session_id,
                        &env.action,
                        "unknown action: that kind does not exist; propose one of your \
                         documented actions, or tell the user plainly what you cannot do",
                    );
                    out.warnings.push(w);
                    cleaned_lines.push(line);
                    continue;
                }
                // Anti-hallucination guard: a write_fact proposal without
                // any source episodes is rejected at parse time. Every refusal
                // in this arm goes through `refuse_proposal`, which appends a
                // System episode (kind + reason) so Athena reads it at the top
                // of her next turn and can re-propose with proper provenance.
                // `out.warnings` alone never reaches her.
                if env.action == "write_fact" || env.action == "write_procedural" {
                    let has_sources = env
                        .params
                        .get("sources")
                        .and_then(|v| v.as_array())
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|x| x.as_str().is_some_and(|s| !s.is_empty()))
                        });
                    if !has_sources {
                        let w = refuse_proposal(
                            pool,
                            session_id,
                            &env.action,
                            "`sources` (episode_id list) must be non-empty",
                        );
                        out.warnings.push(w);
                        cleaned_lines.push(line);
                        continue;
                    }
                }
                // A backlog-triage batch with no items would render an
                // actionable card whose Approve button applies nothing. Reject
                // it at parse time rather than persisting a no-op consent
                // surface (same reasoning as the blank-action skip in
                // `companion_list_pending_approvals`).
                if env.action == "backlog_apply_triage" {
                    let has_items = env
                        .params
                        .get("items")
                        .and_then(|v| v.as_array())
                        .is_some_and(|arr| !arr.is_empty());
                    if !has_items {
                        let w = refuse_proposal(
                            pool,
                            session_id,
                            &env.action,
                            "`items` must be a non-empty array",
                        );
                        out.warnings.push(w);
                        cleaned_lines.push(line);
                        continue;
                    }
                }
                // A `reconnect_credential` with no target is a card whose
                // Approve button can only fail — and the operator would read
                // the failure as "the reconnect is broken" rather than "the
                // proposal was empty". Reject it here, where the model reads
                // the refusal note and can re-emit with the id it has.
                if env.action == "reconnect_credential"
                    && env
                        .params
                        .get("credential_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        // `map_or(true, …)` rather than `is_none_or`: the
                        // workspace MSRV is 1.80 and `Option::is_none_or`
                        // stabilised in 1.82 (`clippy::incompatible_msrv`).
                        .map_or(true, str::is_empty)
                {
                    let w = refuse_proposal(
                        pool,
                        session_id,
                        &env.action,
                        "`credential_id` must be a non-empty credential id; name the credential \
                         the app flagged, never guess one",
                    );
                    out.warnings.push(w);
                    cleaned_lines.push(line);
                    continue;
                }
                // Browser control (WP3). Validate the proposal BEFORE it
                // becomes a consent surface, because an approval card whose
                // Approve button can only fail is worse than a rejection the
                // model can read and correct on its next turn.
                //
                // `browser_act` must name a tool from the CLOSED write set.
                // The same check runs again in the executor; that is not
                // redundancy but two different doors — this one stops a
                // hallucinated tool ever reaching the operator's screen, and
                // the executor's stops a replayed or hand-edited payload
                // reaching a backend.
                if env.action == "browser_act" {
                    let tool = env
                        .params
                        .get("tool")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if !crate::commands::companion::approvals::BROWSER_WRITE_TOOLS.contains(&tool) {
                        let reason = format!(
                            "`tool` must be one of {} (got `{tool}`)",
                            crate::commands::companion::approvals::BROWSER_WRITE_TOOLS.join(", ")
                        );
                        let w = refuse_proposal(pool, session_id, &env.action, &reason);
                        out.warnings.push(w);
                        cleaned_lines.push(line);
                        continue;
                    }
                }
                // An origin is the identity the gate decides on, so a request
                // with none is a card that cannot resolve to a row.
                if env.action == "browser_request_site"
                    && env
                        .params
                        .get("origin")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        // `map_or(true, …)` rather than `is_none_or`: the
                        // workspace MSRV is 1.80 and `Option::is_none_or`
                        // stabilised in 1.82 (`clippy::incompatible_msrv`).
                        .map_or(true, str::is_empty)
                {
                    let w = refuse_proposal(
                        pool,
                        session_id,
                        &env.action,
                        "`origin` must be an http(s) URL or origin",
                    );
                    out.warnings.push(w);
                    cleaned_lines.push(line);
                    continue;
                }
                // A wildcard pattern is a FAMILY of origins. Widening the
                // gate to a family is the operator's act on the Whitelist
                // page, not something an agent may propose — and rejecting
                // it here, where the model reads the warning, teaches it the
                // rule instead of letting the executor refuse silently later.
                if env.action == "browser_request_site"
                    && env
                        .params
                        .get("origin")
                        .and_then(|v| v.as_str())
                        .is_some_and(personas_core::models::is_origin_pattern)
                {
                    let w = refuse_proposal(
                        pool,
                        session_id,
                        &env.action,
                        "`origin` must be ONE concrete origin, not a wildcard pattern; the \
                         operator adds a pattern row under Browser > Whitelist",
                    );
                    out.warnings.push(w);
                    cleaned_lines.push(line);
                    continue;
                }
                // `browser_login` carries NO credential material, and the
                // grammar has no field one could ride in. A proposal that
                // invents one is rejected rather than quietly stripped: a
                // silently-cleaned op teaches the model nothing, and the next
                // turn it tries again (browser-credential-boundary).
                if env.action == "browser_login" {
                    if let Some(obj) = env.params.as_object() {
                        const NEVER: [&str; 6] = [
                            "password",
                            "username",
                            "secret",
                            "token",
                            "credential",
                            "value",
                        ];
                        if let Some(bad) = NEVER.iter().find(|k| obj.contains_key(**k)) {
                            let reason = format!(
                                "it carries no credential material; drop `{bad}`. \
                                 Personas fills the vault credential the operator bound to the origin; \
                                 never ask the user for a value and never put one in an op."
                            );
                            let w = refuse_proposal(pool, session_id, &env.action, &reason);
                            out.warnings.push(w);
                            cleaned_lines.push(line);
                            continue;
                        }
                    }
                }
                // Identity diffs (F1): structurally validate the anchored-diff
                // batch before it becomes an approval card. The full
                // anchor-exists check happens at execute time (partial-failure
                // reporting). `content`-mode (intake first draft) is unchecked.
                if env.action == "update_identity" {
                    if let Some(arr) = env.params.get("diffs").and_then(|v| v.as_array()) {
                        use crate::companion::brain::identity::{IdentityDiff, MAX_DIFFS_PER_OP};
                        if arr.is_empty() || arr.len() > MAX_DIFFS_PER_OP {
                            let reason =
                                format!("1..={MAX_DIFFS_PER_OP} diffs required, got {}", arr.len());
                            let w = refuse_proposal(pool, session_id, &env.action, &reason);
                            out.warnings.push(w);
                            cleaned_lines.push(line);
                            continue;
                        }
                        if let Some(err) = arr.iter().find_map(|d| IdentityDiff::from_json(d).err())
                        {
                            let w =
                                refuse_proposal(pool, session_id, &env.action, &err.to_string());
                            out.warnings.push(w);
                            cleaned_lines.push(line);
                            continue;
                        }
                    }
                }
                // Session-targeting fleet actions: resolve the target (Athena
                // may hold the claude_session_id rather than the fleet id —
                // either form resolves), normalize `session_id` to the fleet
                // id, and stamp the session's human label into the params and
                // the rationale — the approval card renders both, so the user
                // sees WHICH session is being typed into / closed instead of
                // a bare UUID.
                if matches!(
                    env.action.as_str(),
                    "fleet_send_input" | "fleet_intervene" | "fleet_kill"
                ) {
                    let raw = env
                        .params
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    if let Some(raw) = raw {
                        let registry = crate::commands::fleet::registry::registry();
                        if let Some(fleet_id) = registry.resolve_session_id(&raw) {
                            let label = registry.try_lookup_label(&fleet_id);
                            if let Some(obj) = env.params.as_object_mut() {
                                if fleet_id != raw {
                                    obj.insert(
                                        "session_id".into(),
                                        serde_json::Value::String(fleet_id.clone()),
                                    );
                                }
                                if let Some(label) = label.as_deref() {
                                    obj.insert(
                                        "session_label".into(),
                                        serde_json::Value::String(label.to_string()),
                                    );
                                }
                            }
                            if let Some(label) = label {
                                if !env.rationale.contains(&label) {
                                    env.rationale = if env.rationale.trim().is_empty() {
                                        format!("Session: {label}")
                                    } else {
                                        format!("{} — session: {label}", env.rationale.trim())
                                    };
                                }
                            }
                        }
                    }
                }
                match insert_approval(pool, session_id, &env) {
                    Ok(created) => out.approvals.push(created),
                    Err(e) => {
                        let w = refuse_proposal(
                            pool,
                            session_id,
                            &env.action,
                            &format!("approval insert failed: {e}"),
                        );
                        out.warnings.push(w);
                        cleaned_lines.push(line);
                    }
                }
            }
            Ok(env) => {
                // The line was op-shaped (matched the OP:/`{"op"` grammar)
                // but names an op we don't handle. It's machine grammar,
                // not prose — drop it from display so the user never sees
                // a raw directive. The warning records it for Athena's
                // next-turn context and for dev logs. (Any prose that
                // preceded a mid-line `OP:` was already pushed separately.)
                out.warnings
                    .push(format!("ignored op `{}` (not in v1)", env.op));
            }
            Err(e) => {
                // Malformed op JSON (e.g. Athena pretty-printed it across
                // lines, or a typo). Still op-shaped — drop it from display
                // rather than leaking raw/broken JSON into the bubble and
                // the persisted episode. The warning carries the parse
                // error for diagnosis.
                let w = refuse_proposal(
                    pool,
                    session_id,
                    "propose_action",
                    &format!("the op line was not valid JSON ({e}); put the whole op on ONE line"),
                );
                out.warnings.push(w);
            }
        }
    }

    out.cleaned_text = cleaned_lines.join("\n");

    // Residual machine-grammar safety net. Per-op rejection paths above
    // (connector not pinned, capability not in registry, approval-insert
    // failure, …) push the original `line` back onto `cleaned_lines` so
    // the surrounding prose survives — but that also re-admits the raw
    // `OP:` / `{"op"` directive into the persisted episode, which then
    // renders to the user and pollutes future-turn recall. Strip any
    // line that is still an op directive here, regardless of which
    // branch kept it. Prose virtually never starts with `OP:` or `{"op"`,
    // so this is safe; the frontend `stripModelDirectives` mirrors it as
    // a display-layer backstop.
    if out.cleaned_text.contains("OP:") || out.cleaned_text.contains("{\"op\"") {
        let kept: Vec<&str> = out
            .cleaned_text
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("OP:") || t.starts_with("{\"op\""))
            })
            .collect();
        out.cleaned_text = kept.join("\n");
    }

    // Trim the trailing whitespace introduced by stripped lines.
    while out.cleaned_text.ends_with(['\n', ' ']) {
        out.cleaned_text.pop();
    }

    // Layered voice: resolve the reply's reference links. Runs on the CLEANED
    // text, after every op line is gone, so `report/new` can resolve to the
    // report this reply just minted (the first one, when there are several).
    // A link that does not resolve becomes its plain phrase, so the prose
    // still reads. One indexed lookup per link; a reply without `(ref:` skips
    // the walk entirely.
    if out.cleaned_text.contains("(ref:") {
        let minted = out.reports.first().map(|r| r.id.clone());
        let (text, scan) = super::refs::rewrite_refs(&out.cleaned_text, |kind, handle| {
            // The user-DB check first; only what it cannot answer reaches the
            // app database, and absence of that store is decided HERE, where
            // the Option is, never inside the resolver.
            super::refs::validate_ref(pool, kind, handle, minted.as_deref()).unwrap_or_else(|| {
                match sys_db {
                    Some(db) => super::refs::validate_system_ref(db, kind, handle),
                    None => super::refs::validate_ref_without_system_store(kind, handle),
                }
            })
        });
        out.cleaned_text = text;
        out.refs = scan;
    }
    Ok(out)
}
