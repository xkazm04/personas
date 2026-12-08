use std::sync::Arc;

use serde_json::Value;
use tauri::ipc::Channel;
use tauri::State;

use crate::db::models::{
    BuildPhase, ConnectorDefinition, CreateToolDefinitionInput, PersistedBuildSession,
    UpdateBuildSession, UserAnswer,
};
use crate::db::repos::core::build_sessions as build_session_repo;
use crate::db::repos::core::personas as persona_repo;
use crate::db::repos::resources::connectors as connector_repo;
use crate::db::repos::resources::tools as tool_repo;
use crate::db::repos::resources::triggers as trigger_repo;
use crate::engine::build_session as build_session_engine;
use crate::error::AppError;
use crate::ipc_auth::require_auth;
use crate::AppState;

/// Match a tool name against known connector names to infer its credential type.
///
/// Exact (case-insensitive) name wins. Otherwise a substring match is accepted
/// only when exactly one connector matches: `post` is contained in both
/// `postgres` and `posthog`, and binding either by row order would inject the
/// wrong secret, so an ambiguous name returns `None` (needs setup) instead.
fn infer_credential_type(tool_name: &str, connectors: &[ConnectorDefinition]) -> Option<String> {
    let lower = tool_name.to_lowercase();
    if let Some(c) = connectors.iter().find(|c| c.name.to_lowercase() == lower) {
        return Some(c.name.clone());
    }
    let mut partial = connectors.iter().filter(|c| {
        let cn = c.name.to_lowercase();
        lower.contains(&cn) || cn.contains(&lower)
    });
    match (partial.next(), partial.next()) {
        (Some(only), None) => Some(only.name.clone()),
        _ => None,
    }
}

/// Generic tool names that act as transport/utility and rely on connector
/// credentials for the actual API they call. These tools don't carry their
/// own credential type — they need the agent's connectors to know which
/// API key to inject.
const GENERIC_TOOL_NAMES: &[&str] = &[
    "http_request",
    "http",
    "api_call",
    "rest_api",
    "api_request",
    "fetch",
    "curl",
    "request",
];

/// Built-in drive tools that any persona with a `local_drive` connector or a
/// `drive.document.*` subscription implicitly needs. Registered automatically
/// at promote time so `persona_tool_definitions` reflects the intent — the
/// LLM's agent_ir sometimes names only `file_read`/`file_write` (Claude Code
/// built-ins) and omits the drive-specific variants, leaving
/// `execution_config.tool_names` inaccurate.
///
/// NOTE: Registering these rows makes the intent visible in the DB and in the
/// execution config; the *actual* wiring that lets a running Claude Code
/// session invoke these names as tools is tracked separately — Claude Code
/// currently only sees its native Read/Write/Glob plus MCP-exposed tools, so
/// an MCP bridge is the next step for full end-to-end invocation.
const DRIVE_BUILTIN_TOOLS: &[(&str, &str)] = &[
    (
        "drive_write_text",
        "Write a UTF-8 text file into the persona's local drive (relative path).",
    ),
    (
        "drive_read_text",
        "Read a UTF-8 text file from the persona's local drive (relative path).",
    ),
    (
        "drive_list",
        "List entries under a relative path in the persona's local drive.",
    ),
];

/// True when the persona's agent_ir indicates it interacts with the built-in
/// local drive — either via the `local_drive` connector or a `drive.document.*`
/// event subscription.
fn persona_uses_drive(ir: &crate::db::models::AgentIr) -> bool {
    let has_connector = ir.required_connectors.iter().any(|c| {
        c.name()
            .map(|n| {
                let lower = n.to_lowercase();
                lower == "local_drive" || lower == "local-drive" || lower == "localdrive"
            })
            .unwrap_or(false)
    });
    if has_connector {
        return true;
    }

    ir.events.iter().any(|e| {
        e.event_type
            .as_deref()
            .map(|t| t.starts_with("drive.document."))
            .unwrap_or(false)
    })
}

/// One admission rule for foreign workflow bytes: the build-session import
/// door enforces the same size caps as the n8n session / transform doors
/// (`commands::design::n8n_limits`). Sanitizing and fencing happen where the
/// bytes enter the prompt (`engine::build_session::runner`).
fn validate_workflow_import_sizes(
    workflow_json: Option<&str>,
    parser_result_json: Option<&str>,
) -> Result<(), AppError> {
    use super::n8n_limits::{MAX_TRANSFORM_PAYLOAD_BYTES, MAX_WORKFLOW_JSON_BYTES};

    if workflow_json.is_some_and(|wf| wf.len() > MAX_WORKFLOW_JSON_BYTES) {
        return Err(AppError::Validation(format!(
            "Workflow JSON too large (>{} MB). Use a smaller workflow export.",
            MAX_WORKFLOW_JSON_BYTES / (1024 * 1024)
        )));
    }
    if parser_result_json.is_some_and(|p| p.len() > MAX_TRANSFORM_PAYLOAD_BYTES) {
        return Err(AppError::Validation(format!(
            "Workflow analysis too large (>{} MB). Use a smaller workflow.",
            MAX_TRANSFORM_PAYLOAD_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

/// Start a new build session for a persona. Returns the session ID.
/// Events are streamed back via the Channel parameter.
/// Optional workflow_json + parser_result_json enable workflow import mode.
///
/// `mode` selects gate-resolution strategy: `"interactive"` (default —
/// ask the user) or `"one_shot"` (LLM resolves every gate, retries test
/// failures up to 3×, auto-promotes on success). When the build was
/// initiated from the in-app Companion chat, `companion_session_id`
/// links the session back so the BuildWatcher job can post a result
/// message into that chat's episode log on terminal phase.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn start_build_session(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    channel: Channel<Value>,
    persona_id: String,
    intent: String,
    workflow_json: Option<String>,
    parser_result_json: Option<String>,
    language: Option<String>,
    mode: Option<String>,
    companion_session_id: Option<String>,
    context: Option<String>,
) -> Result<String, AppError> {
    require_auth(&state).await?;
    validate_workflow_import_sizes(workflow_json.as_deref(), parser_result_json.as_deref())?;

    let session_id = uuid::Uuid::new_v4().to_string();

    state.build_session_manager.start_session(
        session_id.clone(),
        persona_id,
        intent,
        channel,
        state.db.clone(),
        state.process_registry.clone(),
        workflow_json,
        parser_result_json,
        app,
        language,
        mode,
        companion_session_id,
        context,
        // orchestration: UI builds default to sequential; force via the
        // PERSONAS_BUILD_ORCHESTRATION env var until a later phase surfaces it.
        None,
    )?;

    Ok(session_id)
}

/// Headless variant of `start_build_session` for callers that have no
/// frontend Channel (build-mcp HTTP endpoints, e2e drivers, future
/// external MCP clients). Behavior is identical except the per-call
/// streaming Channel is replaced with a no-op that drops events —
/// callers must rely on the GLOBAL `build-session-event` Tauri emit
/// stream (or poll `get_build_status`) for progress.
///
/// Why a dedicated command rather than making the Channel optional on
/// `start_build_session`: Tauri 2's command-arg deserialization treats
/// `Channel<T>` as required, and adding `Option<Channel<T>>` would
/// break every existing UI caller. A second command keeps the UI path
/// unchanged while exposing a headless surface.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn start_build_session_headless(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    intent: String,
    workflow_json: Option<String>,
    parser_result_json: Option<String>,
    language: Option<String>,
    mode: Option<String>,
    companion_session_id: Option<String>,
    context: Option<String>,
) -> Result<String, AppError> {
    require_auth(&state).await?;
    validate_workflow_import_sizes(workflow_json.as_deref(), parser_result_json.as_deref())?;

    let session_id = uuid::Uuid::new_v4().to_string();

    // No-op Channel: events fire-and-forget. The global Tauri emit
    // (event_name::BUILD_SESSION_EVENT) still carries every event, so a
    // polling caller can track progress via `get_build_status` and any
    // open Glyph view in the UI keeps updating.
    let dummy_channel: Channel<Value> = Channel::new(|_response| Ok(()));

    state.build_session_manager.start_session(
        session_id.clone(),
        persona_id,
        intent,
        dummy_channel,
        state.db.clone(),
        state.process_registry.clone(),
        workflow_json,
        parser_result_json,
        app,
        language,
        mode,
        companion_session_id,
        context,
        None, // orchestration: env-driven for headless builds (see above)
    )?;

    Ok(session_id)
}

/// Create a build session record from a pre-built design result (template adoption).
/// Does NOT spawn CLI — just inserts the session with agent_ir so test_build_draft works.
/// `resolved_cells_json` carries the pre-extracted dimension data so hydration restores
/// populated matrix cells (instead of the empty `{}` that was previously hardcoded).
#[tauri::command]
pub async fn create_adoption_session(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    intent: String,
    agent_ir_json: String,
    resolved_cells_json: Option<String>,
) -> Result<String, AppError> {
    require_auth(&state).await?;

    // Reject a malformed / oversized agent_ir at the trust boundary — mirrors
    // save_adoption_answers and instant_adopt_template. Without it a truncated
    // IPC payload or a frontend serialization bug is persisted as the session's
    // agent_ir (the `Err(_) => agent_ir_json` fallback below would store the raw
    // invalid string) and only detonates later at test/promote, stranding the
    // adoption with no integrity signal at creation time.
    super::template_adopt::validate_json_field("agent_ir_json", &agent_ir_json)?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let cells = resolved_cells_json.unwrap_or_else(|| "{}".to_string());

    // Schema v3 templates nest triggers / connectors / events inside
    // `use_cases[i]` and hoist persona-wide concerns into `persona`. The
    // downstream pipeline expects the flat v2 shape — flatten in place.
    // No-op for v1/v2 payloads.
    //
    // 2026-05-09 — Stage B Phase 2: hydrate any `recipe_ref`-shaped UCs from
    // the recipe catalog BEFORE normalization. Templates that have been
    // migrated by Stage B Phase 1b's derive_recipes_from_template have UCs
    // shaped as `{ recipe_ref: { id, version, bindings } }` — those need the
    // recipe's stored UC JSON to be inlined before the v3-flatten pipeline
    // can hoist triggers/connectors/events out of them.
    let pool_for_lookup = state.db.clone();
    let normalized_agent_ir_json = match serde_json::from_str::<serde_json::Value>(&agent_ir_json) {
        Ok(mut payload) => {
            // Phase 2 hydration: recipe_ref → inline UC. No-op when no
            // recipe_refs present.
            let lookup =
                |id: &str| -> Result<crate::db::models::RecipeDefinition, crate::error::AppError> {
                    crate::db::repos::resources::recipes::get_by_id(&pool_for_lookup, id)
                };
            if let Err(e) = crate::engine::template_v3::hydrate_recipe_refs(&mut payload, lookup) {
                // Don't seed an adoption-test session with an un-hydrated payload
                // — it would test (and later promote) a structurally broken
                // persona. Fail closed.
                tracing::error!(
                    session_id = %session_id,
                    error = %e,
                    "create_adoption_session: recipe_ref hydration failed — aborting"
                );
                return Err(AppError::Validation(format!(
                    "Recipe hydration failed during adoption setup: {e}"
                )));
            }

            if crate::engine::template_v3::is_v3_shape(&payload) {
                crate::engine::template_v3::normalize_v3_to_flat(&mut payload);
                tracing::info!(
                    session_id = %session_id,
                    "create_adoption_session: normalized v3 template shape to flat AgentIr"
                );
                serde_json::to_string(&payload).unwrap_or(agent_ir_json)
            } else {
                serde_json::to_string(&payload).unwrap_or(agent_ir_json)
            }
        }
        Err(_) => agent_ir_json,
    };

    let conn = state.db.get()?;
    conn.execute(
        "INSERT INTO build_sessions (id, persona_id, phase, resolved_cells, intent, agent_ir, created_at, updated_at)
         VALUES (?1, ?2, 'draft_ready', ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![session_id, persona_id, cells, intent, normalized_agent_ir_json, now],
    )?;

    tracing::info!(
        session_id = %session_id,
        persona_id = %persona_id,
        "create_adoption_session: created session for template adoption testing"
    );

    Ok(session_id)
}

/// Persist adoption questionnaire answers for a build session.
///
/// Called by the frontend after the user completes the adoption questionnaire.
/// The answers are stored in `build_sessions.adoption_answers` and applied to
/// the `AgentIr` during `test_build_draft` and `promote_build_draft_inner` via
/// `adoption_answers::substitute_variables` + `inject_configuration_section`.
///
/// This is the AUTHORITATIVE gate on answer completeness. The browser's
/// `canSubmit = allAnswered && blockedCount === 0` stays as the fast path that
/// keeps the user from ever reaching a rejection, but it is not the enforcement
/// — every non-UI caller of the answer-application pipeline (the management
/// API, the test-automation harness, the one-shot orchestrator, build simulate)
/// could otherwise produce a persona that looks adopted and fails at run time.
///
/// Validation happens on WRITE only. Existing half-configured rows keep loading
/// exactly as they do today; nothing on the read path consults this.
#[tauri::command]
pub async fn save_adoption_answers(
    state: State<'_, Arc<AppState>>,
    session_id: String,
    adoption_answers_json: String,
) -> Result<(), AppError> {
    require_auth(&state).await?;

    // Reject malformed / oversized answers at the trust boundary — mirrors
    // `instant_adopt_template`'s validation of `design_result_json`. Without it,
    // a truncated IPC payload, a frontend serialization bug, or an oversized
    // blob is persisted silently and only detonates later as an unrecoverable
    // hard wall at test/promote (where `test_build_draft` now fails loudly),
    // stranding the adoption. Validating here keeps the in-memory answers
    // recoverable and the failure immediate and retryable.
    super::template_adopt::validate_json_field("adoption_answers_json", &adoption_answers_json)?;

    validate_adoption_answers_against_schema(&state, &session_id, &adoption_answers_json)?;

    build_session_repo::update(
        &state.db,
        &session_id,
        &UpdateBuildSession {
            adoption_answers: Some(Some(adoption_answers_json)),
            ..Default::default()
        },
    )?;

    tracing::info!(session_id = %session_id, "save_adoption_answers: persisted adoption answers");
    Ok(())
}

/// Server-side schema gate for [`save_adoption_answers`].
///
/// The template's declared question schema is reachable here without asking the
/// caller for it: an adoption session's `build_sessions.agent_ir` holds the
/// design payload round-tripped as a raw JSON value (see
/// `create_adoption_session`), so `adoption_questions[]` survives verbatim
/// alongside the IR. That — not the client-supplied `questions[]` echo inside
/// the answers payload — is what we validate against.
///
/// Fails OPEN on every "nothing declared" case: a session with no row, no
/// `agent_ir`, an unparseable `agent_ir`, or a payload that declares no
/// questions is accepted unchanged. There is nothing to enforce for a
/// from-scratch build, and a schema we cannot read is not evidence of a bad
/// answer set.
fn validate_adoption_answers_against_schema(
    state: &Arc<AppState>,
    session_id: &str,
    adoption_answers_json: &str,
) -> Result<(), AppError> {
    use crate::engine::adoption_answers;

    let Some(session) = build_session_repo::get_by_id(&state.db, session_id)? else {
        return Ok(());
    };
    let Some(agent_ir) = session.agent_ir.as_deref() else {
        return Ok(());
    };
    let declared = adoption_answers::declared_questions(agent_ir);
    if declared.is_empty() {
        return Ok(());
    }

    let parsed: adoption_answers::AdoptionAnswers = serde_json::from_str(adoption_answers_json)
        .map_err(|e| {
            AppError::Validation(format!(
                "{}: the payload is not a readable answer set ({e})",
                adoption_answers::ADOPTION_ANSWERS_REJECTED
            ))
        })?;

    let selection = adoption_answers::submitted_use_case_selection(adoption_answers_json);
    let disabled_dims =
        adoption_answers::parse_disabled_dims(session.disabled_dims_json.as_deref());

    let violations = adoption_answers::validate_answers(
        &declared,
        &parsed,
        selection.as_deref(),
        &disabled_dims,
    );
    if violations.is_empty() {
        return Ok(());
    }

    let message = adoption_answers::describe_violations(&violations);
    tracing::warn!(
        session_id = %session_id,
        violations = violations.len(),
        declared = declared.len(),
        "save_adoption_answers: rejected an under-configured answer set"
    );
    Err(AppError::Validation(message))
}

/// Update the per-capability disabled-dims map on a build session row.
/// Pass `None` (i.e. the wire-level `null`) to clear the column; pass a
/// JSON string `{ [use_case_id]: GlyphDimension[] }` to set it. Drives
/// the SigilEditModal's "Disable for this capability" toggle in
/// adoption + build modes — separate command from save_adoption_answers
/// so the modal can fire its writes without dragging the (potentially
/// large) answers payload along.
#[tauri::command]
pub async fn update_build_session_disabled_dims(
    state: State<'_, Arc<AppState>>,
    session_id: String,
    disabled_dims_json: Option<String>,
) -> Result<(), AppError> {
    require_auth(&state).await?;

    build_session_repo::update(
        &state.db,
        &session_id,
        &UpdateBuildSession {
            disabled_dims_json: Some(disabled_dims_json),
            ..Default::default()
        },
    )?;

    tracing::debug!(session_id = %session_id, "update_build_session_disabled_dims: persisted");
    Ok(())
}

/// Send a user answer to a pending question in a build session.
///
/// When `reference` is supplied (C7 — clarifying questions with
/// `accepts_reference: true`), the file / URL / inline content is
/// resolved server-side, fenced via
/// `engine::build_session::reference::inject_reference_into_answer`,
/// and prepended to `answer` before piping to the CLI subprocess. This
/// keeps the CLI-side prompt schema unchanged — the LLM sees one text
/// answer with the reference embedded.
#[tauri::command]
pub async fn answer_build_question(
    state: State<'_, Arc<AppState>>,
    session_id: String,
    cell_key: String,
    answer: String,
    reference: Option<crate::db::models::UserAnswerReference>,
    webhook_source: Option<crate::db::models::UserWebhookSource>,
) -> Result<(), AppError> {
    require_auth(&state).await?;

    // Step 1 — resolve any reference attachment, fence its contents into
    // the answer text. Existing C7 path; unchanged.
    let mut resolved_answer = if let Some(ref r) = reference {
        let source = if let Some(ref p) = r.path {
            crate::engine::build_session::reference::ReferenceSource::File(p.as_str())
        } else if let Some(ref u) = r.url {
            crate::engine::build_session::reference::ReferenceSource::Url(u.as_str())
        } else if let Some(ref c) = r.inline_content {
            crate::engine::build_session::reference::ReferenceSource::Inline {
                name: r.name.as_deref().unwrap_or(""),
                content: c.as_str(),
            }
        } else {
            return Err(AppError::Validation(
                "Reference attachment must include one of path / url / inlineContent".to_string(),
            ));
        };

        let (resolved_name, resolved_content) =
            crate::engine::build_session::reference::materialise_reference(source).await?;

        // Honour the caller's preferred display name when given (overrides
        // the fetcher's default — e.g. file basename or URL).
        let display_name = r
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or(resolved_name);

        crate::engine::build_session::reference::inject_reference_into_answer(
            &answer,
            &display_name,
            &resolved_content,
        )
    } else {
        answer
    };

    // Step 2 — when the user attached a webhook source via the typed
    // payload, validate the URL and append a fenced WEBHOOK SOURCE block
    // to the answer text so the LLM places it on the trigger config's
    // `smee_channel_url` field per session_prompt rule 24.
    if let Some(ref ws) = webhook_source {
        let url = ws.channel_url.trim();
        if !url.starts_with("https://smee.io/") {
            return Err(AppError::Validation(
                "Webhook source channelUrl must start with https://smee.io/".to_string(),
            ));
        }
        resolved_answer = crate::engine::build_session::reference::append_webhook_source_fence(
            &resolved_answer,
            url,
            ws.event_filter.as_deref(),
        );
    }

    let user_answer = UserAnswer {
        cell_key,
        answer: resolved_answer,
        reference,
        webhook_source,
    };
    state
        .build_session_manager
        .send_answer(&session_id, user_answer)
}

/// Cancel an active build session.
#[tauri::command]
pub async fn cancel_build_session(
    state: State<'_, Arc<AppState>>,
    session_id: String,
) -> Result<(), AppError> {
    require_auth(&state).await?;

    // Capture the session's persona BEFORE cancelling so we can clean up an
    // orphaned build stub afterward.
    let persona_id = build_session_repo::get_by_id(&state.db, &session_id)
        .ok()
        .flatten()
        .map(|s| s.persona_id);

    state
        .build_session_manager
        .cancel_session(&session_id, &state.db, &state.process_registry)?;

    // Draft GC: delete the eagerly-created draft persona this cancelled build
    // was building — but ONLY when it's still a `draft` with no execution
    // history. A re-build of an established (active) persona, or a draft that
    // already produced work, is left untouched (guard lives in
    // `delete_draft_if_safe`). Best-effort: a cleanup failure never fails the
    // cancel the user asked for.
    if let Some(pid) = persona_id {
        match crate::db::repos::core::personas::delete_draft_if_safe(&state.db, &pid) {
            Ok(true) => {
                tracing::info!(persona_id = %pid, "cancel_build_session: removed orphaned draft persona")
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(persona_id = %pid, error = %e, "cancel_build_session: draft cleanup failed")
            }
        }
    }

    Ok(())
}

/// Aggregated read-only snapshot of a build session for headless / Companion
/// callers that want to poll progress without subscribing to the event
/// stream. Combines phase, mode, pending question, resolved cells, and a
/// derived `is_terminal` flag in one call.
#[tauri::command]
pub async fn get_build_status(
    state: State<'_, Arc<AppState>>,
    session_id: String,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;

    let session = build_session_repo::get_by_id(&state.db, &session_id)?
        .ok_or_else(|| AppError::NotFound(format!("Build session {session_id}")))?;

    let pending_question = session
        .pending_question
        .as_deref()
        .and_then(|q| serde_json::from_str::<serde_json::Value>(q).ok());
    let resolved_cells: serde_json::Value =
        serde_json::from_str(&session.resolved_cells).unwrap_or_default();

    Ok(serde_json::json!({
        "sessionId": session.id,
        "personaId": session.persona_id,
        "phase": session.phase.as_str(),
        "isTerminal": session.phase.is_terminal(),
        "mode": session.mode.unwrap_or_else(|| "interactive".to_string()),
        "companionSessionId": session.companion_session_id,
        "intent": session.intent,
        "pendingQuestion": pending_question,
        "resolvedCells": resolved_cells,
        "agentIrPresent": session.agent_ir.is_some(),
        "errorMessage": session.error_message,
        "createdAt": session.created_at,
        "updatedAt": session.updated_at,
    }))
}

/// Get the active (non-terminal) build session for a persona, if any.
/// Returns a frontend-friendly representation with parsed JSON fields.
#[tauri::command]
pub async fn get_active_build_session(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
) -> Result<Option<PersistedBuildSession>, AppError> {
    require_auth(&state).await?;

    let session = build_session_repo::get_active_for_persona(&state.db, &persona_id)?;
    Ok(session.as_ref().map(PersistedBuildSession::from_session))
}

/// Get the most recent build session for a persona, regardless of phase.
/// Unlike `get_active_build_session`, this includes promoted/completed sessions
/// so the frontend can access resolved_cells for the agent matrix display.
#[tauri::command]
pub async fn get_latest_build_session(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
) -> Result<Option<PersistedBuildSession>, AppError> {
    require_auth(&state).await?;

    let session = build_session_repo::get_latest_for_persona(&state.db, &persona_id)?;
    Ok(session.as_ref().map(PersistedBuildSession::from_session))
}

/// List non-terminal build sessions, optionally filtered by persona_id.
#[tauri::command]
pub async fn list_build_sessions(
    state: State<'_, Arc<AppState>>,
    persona_id: Option<String>,
) -> Result<Vec<PersistedBuildSession>, AppError> {
    require_auth(&state).await?;

    let sessions = build_session_repo::list_non_terminal(&state.db, persona_id.as_deref())?;
    Ok(sessions
        .iter()
        .map(PersistedBuildSession::from_session)
        .collect())
}

/// Test a build draft by executing each tool against its real API.
///
/// Loads the build session, extracts tools from agent_ir, and runs each tool
/// via `invoke_tool_direct()` with resolved credentials. Returns a per-tool
/// test report with HTTP status codes, latency, and error classification.
#[tauri::command]
pub async fn test_build_draft(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    session_id: String,
    persona_id: String,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;

    // A-grade Phase 3 (2026-05-03): brief server-side retry to close the
    // agent_ir-landing race. Pre-Phase-3 the client-side rapid-validation
    // driver had to poll for up to 180s because the LLM's agent_ir
    // CellUpdate write could lag the phase-transition event the frontend
    // observes. Retry the session+persona load up to 3s before falling
    // back to the legacy "no agent_ir" error path.
    let mut session = build_session_repo::get_by_id(&state.db, &session_id)?
        .ok_or_else(|| AppError::NotFound(format!("Build session {session_id}")))?;

    session
        .phase
        .validate_transition(BuildPhase::Testing)
        .map_err(AppError::Validation)?;

    // Parse agent_ir — try session first, fall back to persona's last_design_result.
    // If BOTH are absent, retry briefly: the agent_ir CellUpdate write
    // could be in-flight from runner.rs's event loop. Up to 6 polls × 500ms = 3s.
    let mut agent_ir_str: Option<String> = session.agent_ir.clone();
    let mut design_result_str: Option<String> = None;
    if agent_ir_str.is_none() {
        let mut persona = persona_repo::get_by_id(&state.db, &persona_id)?;
        design_result_str = persona.last_design_result.clone();
        if design_result_str.is_none() {
            tracing::info!(
                session_id = %session_id,
                persona_id = %persona_id,
                "agent_ir + last_design_result both absent — entering brief retry window"
            );
            for attempt in 1..=6u32 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if let Some(s) = build_session_repo::get_by_id(&state.db, &session_id)? {
                    if s.agent_ir.is_some() {
                        tracing::info!(
                            session_id = %session_id,
                            attempt,
                            "agent_ir landed during retry"
                        );
                        agent_ir_str = s.agent_ir.clone();
                        session = s;
                        break;
                    }
                    session = s;
                }
                persona = persona_repo::get_by_id(&state.db, &persona_id)?;
                if persona.last_design_result.is_some() {
                    tracing::info!(
                        session_id = %session_id,
                        attempt,
                        "last_design_result landed during retry"
                    );
                    design_result_str = persona.last_design_result.clone();
                    break;
                }
            }
        }
    }

    let mut agent_ir: crate::db::models::AgentIr = if let Some(ref raw) = agent_ir_str {
        serde_json::from_str(raw).map_err(|e| {
            tracing::error!(session_id = %session_id, error = %e, raw_len = raw.len(), "Failed to parse agent_ir");
            AppError::Validation(format!("Build session agent_ir parse error: {e}"))
        })?
    } else if let Some(design_result) = design_result_str {
        tracing::warn!(session_id = %session_id, persona_id = %persona_id, "Session agent_ir is null, using persona last_design_result");
        let ir: crate::db::models::AgentIr = serde_json::from_str(&design_result)
            .map_err(|e| AppError::Validation(format!("Persona design result parse error: {e}")))?;
        // Backfill the session so future calls work
        if let Err(e) = build_session_repo::update(
            &state.db,
            &session_id,
            &UpdateBuildSession {
                agent_ir: Some(Some(design_result.clone())),
                ..Default::default()
            },
        ) {
            tracing::warn!(
                session_id = %session_id,
                error = %e,
                "Failed to backfill session.agent_ir from last_design_result"
            );
        }
        ir
    } else {
        return Err(AppError::Validation(
            "Build session has no agent_ir and persona has no design result \
             (waited 3s for late LLM emit). The build may have failed earlier; \
             check the build session log."
                .to_string(),
        ));
    };

    // Apply adoption questionnaire answers: variable substitution + configuration section.
    // This ensures the test runs with the user's actual configured values, not template placeholders.
    // Fail loudly on parse error — silently skipping leaves the test running on raw `{{placeholder}}`
    // values and dangling credential refs, which produces a cascade of API failures the LLM cannot
    // diagnose because the IR is structurally fine — only the inputs were garbage.
    if let Some(ref raw_answers) = session.adoption_answers {
        match serde_json::from_str::<crate::engine::adoption_answers::AdoptionAnswers>(raw_answers)
        {
            Ok(answers) => {
                crate::engine::adoption_answers::substitute_variables(&mut agent_ir, &answers);
                crate::engine::adoption_answers::inject_configuration_section(
                    &mut agent_ir,
                    &answers,
                );
                crate::engine::adoption_answers::apply_credential_bindings_to_connectors(
                    &mut agent_ir,
                    &answers,
                );
                tracing::info!(session_id = %session_id, answer_count = answers.answers.len(), binding_count = answers.credential_bindings.len(), "Applied adoption answers to agent_ir for testing");
            }
            Err(e) => {
                tracing::error!(
                    session_id = %session_id,
                    error = %e,
                    "Failed to parse build_sessions.adoption_answers as AdoptionAnswers — refusing to run test against template placeholders"
                );
                return Err(AppError::Validation(format!(
                    "build_sessions.adoption_answers is corrupt and could not be parsed ({e}). \
                     Re-run the adoption questionnaire to regenerate the answers, or clear the \
                     field if you intend to test without user values."
                )));
            }
        }
    }

    // Transition to testing phase — as an atomic compare-and-set, not a blind
    // write. Phase is the mutual-exclusion token, but it was read-checked
    // (validate_transition above) and written non-atomically, so two rapid
    // `test_build_draft` calls both passed and both ran real tool APIs, then
    // clobbered `last_test_report`. The conditional UPDATE claims the session
    // only from a genuinely testable phase and rejects a concurrent re-entry
    // (validate_transition otherwise allows testing -> testing).
    let claimed = {
        let conn = state.db.get()?;
        conn.execute(
            "UPDATE build_sessions SET phase = ?1, updated_at = ?2 \
             WHERE id = ?3 AND phase IN ('draft_ready', 'test_complete')",
            rusqlite::params![
                BuildPhase::Testing.as_str(),
                chrono::Utc::now().to_rfc3339(),
                &session_id,
            ],
        )?
    };
    if claimed != 1 {
        return Err(AppError::Validation(
            "A test is already running for this draft (or it is no longer in a testable phase)."
                .into(),
        ));
    }

    // Run real API tests — on failure, revert to draft_ready so the user can retry
    let result =
        build_session_engine::run_tool_tests(&state.db, &app, &session_id, &persona_id, &agent_ir)
            .await;

    match result {
        Ok(report) => {
            // Persist the report to personas.last_test_report so the
            // TestReportModal can render it after promote (A-grade Phase 2,
            // 2026-05-03). Pre-Phase-2 the report was returned inline only;
            // navigating away dropped it. Best-effort write — a serialize
            // failure here should not block the test_complete transition,
            // since the in-flight bridge response still carries the report
            // for the active session.
            match serde_json::to_string(&report) {
                Ok(report_json) => {
                    if let Err(e) = persona_repo::update(
                        &state.db,
                        &persona_id,
                        crate::db::models::UpdatePersonaInput {
                            last_test_report: Some(Some(report_json)),
                            ..Default::default()
                        },
                    ) {
                        tracing::warn!(
                            persona_id = %persona_id,
                            session_id = %session_id,
                            error = %e,
                            "Failed to persist last_test_report; report still returned inline"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        session_id = %session_id,
                        error = %e,
                        "Failed to serialize test report for persistence; returning inline only"
                    );
                }
            }

            // Transition to test_complete
            build_session_repo::update(
                &state.db,
                &session_id,
                &UpdateBuildSession {
                    phase: Some(BuildPhase::TestComplete.as_str().to_string()),
                    ..Default::default()
                },
            )?;
            Ok(report)
        }
        Err(e) => {
            // Revert to draft_ready so the session isn't stuck in testing
            let _ = build_session_repo::update(
                &state.db,
                &session_id,
                &UpdateBuildSession {
                    phase: Some(BuildPhase::DraftReady.as_str().to_string()),
                    error_message: Some(Some(e.to_string())),
                    ..Default::default()
                },
            );
            Err(e)
        }
    }
}

/// Promote a tested build draft to production.
///
/// Creates ALL records the Editor tabs expect from agent_ir:
/// - PersonaToolDefinition with input/output schemas
/// - PersonaTrigger linked to use cases
/// - PersonaEventSubscription from events dimension
/// - DesignContextData-format design_context with structured DesignUseCase entries
/// - AgentIR-compatible last_design_result for Design tab preview
/// - Notification channels on persona
/// Promote a tested build draft.
///
/// `excluded_use_case_ids` (A-grade Phase 5b, 2026-05-03): capability
/// ids the user chose to exclude via the preview panel. Match against
/// the LLM-emitted Structured-variant id (e.g. `uc_morning_digest`),
/// not the post-promote UUID-rekeyed id which doesn't exist yet.
/// Simple-variant capabilities have no id and pass through unchanged.
/// `None` or empty list means "promote everything in agent_ir".
#[tauri::command]
pub async fn promote_build_draft(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    session_id: String,
    persona_id: String,
    excluded_use_case_ids: Option<Vec<String>>,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;
    let result = promote_build_draft_inner(
        &state,
        session_id.clone(),
        persona_id.clone(),
        excluded_use_case_ids.unwrap_or_default(),
    )
    .await?;
    // D2 (adoption-honesty) — materialize the persona's first-run state
    // files before the verification run, so a persona that depends on a
    // seeded `state.json` is not missing it on its very first execution.
    materialize_persona_initial_state(&app, &state.db, &session_id, &persona_id);
    // Phase 3b (build-readiness redesign) — realistic build verification.
    // Promote has materialized the persona; now run it once and withhold
    // `ready` if it cannot deliver value. See
    // docs/architecture/build-readiness-redesign.md.
    gate_setup_status_on_verification(&state, app, &persona_id).await;
    Ok(result)
}

/// Read-only promote preview: which triggers promote would arm and when they
/// first fire, which connectors still block, what the design-pass hygiene
/// repaired, and — when promote would refuse the draft — the refusal itself.
/// Runs the same preparation promote runs; writes nothing.
#[tauri::command]
pub async fn preview_promote_build_draft(
    state: State<'_, Arc<AppState>>,
    session_id: String,
    persona_id: String,
    excluded_use_case_ids: Option<Vec<String>>,
) -> Result<PromotePreview, AppError> {
    require_auth(&state).await?;
    Ok(preview_promote(
        &state.db,
        &session_id,
        &persona_id,
        excluded_use_case_ids.unwrap_or_default(),
    )
    .await)
}

/// Phase 3b — after promote materializes the persona, run its first
/// manually-invokable capability once (simulated) and downgrade
/// `setup_status` to `needs_credentials` if the run cannot deliver value.
///
/// Only runs when promote left the persona `ready`: a persona already
/// flagged for missing connectors would precondition-fail anyway, so the
/// run would be redundant cost. The verification is fail-open — a run that
/// can't be assessed leaves `ready` untouched.
pub(crate) async fn gate_setup_status_on_verification(
    state: &Arc<AppState>,
    app: tauri::AppHandle,
    persona_id: &str,
) {
    let setup_status = match persona_repo::get_by_id(&state.db, persona_id) {
        Ok(p) => p.setup_status,
        Err(_) => return,
    };
    if setup_status != "ready" {
        return;
    }
    let execution =
        crate::commands::core::use_cases::verify_promoted_persona(state, app, persona_id).await;
    let outcome = execution.as_ref().map(|e| e.business_outcome.as_str());
    // A persona is "verified" ONLY when the real verification run actually
    // delivered value. Anything else means promote could not prove the persona
    // works, so we never leave it silently `ready` without a flag:
    //   • `value_delivered` / `partial`        → verified, stays `ready`.
    //   • `precondition_failed` / `failed`     → hard block: downgrade
    //       `setup_status` to `needs_credentials` AND raise a review.
    //   • `no_input_available` / unassessed /  → soft flag: stays runnable but
    //       no execution (event-only)             raises a review so the user
    //       knows the persona has NOT demonstrated value (it was minted
    //       unverified). Prevents adoption presenting unproven personas as
    //       working — the previous behaviour silently passed these as `ready`.
    let delivered_value = matches!(outcome, Some("value_delivered") | Some("partial"));
    let hard_fail = matches!(outcome, Some("precondition_failed") | Some("failed"));
    if delivered_value {
        tracing::info!(
            persona_id = %persona_id,
            outcome = ?outcome,
            "promote: build verification delivered value — persona verified"
        );
        return;
    }
    // Not verified. Hard failures additionally downgrade `setup_status` so the
    // real run path blocks until the user fixes the connector.
    if hard_fail {
        if let Ok(conn) = state.db.get() {
            let _ = conn.execute(
                "UPDATE personas SET setup_status = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![
                    "needs_credentials",
                    chrono::Utc::now().to_rfc3339(),
                    persona_id
                ],
            );
        }
    }
    // Raise a manual-review item so the unverified state is VISIBLE (never a
    // silent pass). The verification execution's own output is the most
    // concrete explanation available.
    if let Some(exec) = execution.as_ref() {
        let reason = exec
            .output_data
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("The build verification run did not deliver business value.");
        let (title, severity) = if hard_fail {
            (
                "Setup needed — build verification could not deliver value",
                "warning",
            )
        } else {
            (
                "Unverified — build verification did not demonstrate value",
                "info",
            )
        };
        let description = format!(
            "This persona was built, but a verification run of its first \
             capability did not deliver value ({}).\n\nWhat the run reported:\n{}",
            outcome.unwrap_or("unassessed"),
            reason.chars().take(1200).collect::<String>(),
        );
        let input = crate::db::models::CreateManualReviewInput {
            execution_id: exec.id.clone(),
            persona_id: persona_id.to_string(),
            title: title.to_string(),
            description: Some(description),
            severity: Some(severity.to_string()),
            context_data: Some(
                serde_json::json!({ "business_outcome": outcome.unwrap_or("unassessed") })
                    .to_string(),
            ),
            suggested_actions: Some(
                serde_json::json!([
                    "Open the Connections section in the sidebar to see which connector or data source needs setup.",
                    "Provide the missing credential or register the missing source, then re-run the persona to confirm it delivers value."
                ])
                .to_string(),
            ),
            use_case_id: exec.use_case_id.clone(),
            assignment_id: None,
            step_id: None,
        };
        if let Err(e) = crate::db::repos::communication::manual_reviews::create(&state.db, input) {
            tracing::warn!(persona_id = %persona_id, error = %e, "promote: failed to raise build-verification review");
        }
    }
    tracing::info!(
        persona_id = %persona_id,
        outcome = ?outcome,
        hard_fail,
        "promote: build verification did not deliver value — flagged as unverified"
    );
}

/// D2 (adoption-honesty) — materialize a persona's first-run state files.
///
/// A template may declare `payload.initial_state: [{path, content}]` — state
/// files its persona assumes already exist (`dev_config.json`,
/// `approval_state.json`, …). Each is written to the managed drive under
/// `state/<persona-id>/<path>`, with `{{param.KEY}}` / `${KEY}` placeholders
/// resolved from the user's adoption answers — but ONLY when the file does
/// not already exist, so a prior run's evolving state is never clobbered.
///
/// Best-effort: a failure here logs and continues; the persona still works,
/// it just may report `no_input_available` on a first run that expected the
/// seeded file.
fn materialize_persona_initial_state(
    app: &tauri::AppHandle,
    pool: &crate::db::DbPool,
    session_id: &str,
    persona_id: &str,
) {
    let session = match build_session_repo::get_by_id(pool, session_id) {
        Ok(Some(s)) => s,
        _ => return,
    };
    let ir: crate::db::models::AgentIr = match session
        .agent_ir
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
    {
        Some(ir) => ir,
        None => return,
    };
    if ir.initial_state.is_empty() {
        return;
    }
    let answers: std::collections::HashMap<String, String> = session
        .adoption_answers
        .as_deref()
        .and_then(|raw| {
            serde_json::from_str::<crate::engine::adoption_answers::AdoptionAnswers>(raw).ok()
        })
        .map(|a| a.answers)
        .unwrap_or_default();

    for file in &ir.initial_state {
        let rel = file.path.trim().trim_start_matches(['/', '\\']);
        if rel.is_empty() {
            continue;
        }
        let drive_path = format!("state/{persona_id}/{rel}");
        // Never clobber state a prior run produced.
        if crate::commands::drive::drive_read_text(app.clone(), drive_path.clone()).is_ok() {
            continue;
        }
        let mut content = file.content.clone();
        for (key, value) in &answers {
            content = content.replace(&format!("{{{{param.{key}}}}}"), value);
            content = content.replace(&format!("${{{key}}}"), value);
        }
        match crate::commands::drive::drive_write_text(app.clone(), drive_path.clone(), content) {
            Ok(_) => tracing::info!(
                persona_id = %persona_id,
                path = %drive_path,
                "promote: materialized first-run state file"
            ),
            Err(e) => tracing::warn!(
                persona_id = %persona_id,
                path = %drive_path,
                error = %e,
                "promote: failed to materialize first-run state file"
            ),
        }
    }
}

// ============================================================================
// Promote helper types
// ============================================================================

/// Pre-computed tool action: either reuse an existing definition or create a new one.
struct ToolAction {
    name: String,
    existing_def_id: Option<String>,
    create_input: Option<CreateToolDefinitionInput>,
}

/// Structured capability entries extracted from agent IR.
///
/// Stage B WP4: these no longer land in `design_context.useCases` (that array
/// is gone) — they are the mint input for the persona's charters and the
/// source the event-subscription writer reads. The parallel `ids` field the
/// struct used to carry (freshly minted `uc-<uuid>` ids, slotted onto trigger
/// rows' `use_case_id`) is gone with it: the charter row ids now fill that
/// role, so a second id space would be a second source of truth.
struct UseCaseData {
    structured: Vec<serde_json::Value>,
}

/// Everything promote decides before it writes — produced by
/// [`prepare_promote`], consumed by [`commit_promote`] and read by
/// [`preview_promote`]. One producer is what keeps the preview and the real
/// promote from drifting apart.
struct PreparedPromote {
    session: crate::db::models::BuildSession,
    ir: crate::db::models::AgentIr,
    promoted_core: Option<String>,
    adoption_answers: Option<crate::engine::adoption_answers::AdoptionAnswers>,
    /// What the kp requested-surface constraint took off the build (empty for
    /// every build without a `kp_link`).
    kp_surface_notes: Vec<String>,
    recipe_capability_params: Vec<crate::engine::recipe_parameters::CapabilityParams>,
    design_hygiene: crate::validation::design_pass_hygiene::DesignHygieneReport,
    use_cases: UseCaseData,
    tool_actions: Vec<ToolAction>,
    notification_channels: Option<String>,
    design_context_str: String,
    design_result_str: String,
    kp_link: Option<(crate::db::models::KpLink, String)>,
    connectors_needing_setup: Vec<String>,
}

/// What the write half hands back: the caller-facing JSON plus the one fact
/// the `AppState`-holding wrapper still has to act on.
struct CommittedPromote {
    result: serde_json::Value,
    smee_relays_created: u32,
}

/// The `PersonaSetup` promote writes to `personas.setup_detail` — and the one
/// the promote preview shows before the click. Shared so the two cannot say
/// different things about the same draft.
fn promote_setup(
    runtime_missing: &[super::connector_readiness::Readiness],
    ir: &crate::db::models::AgentIr,
    design_hygiene: &crate::validation::design_pass_hygiene::DesignHygieneReport,
    kp_surface_notes: &[String],
) -> super::connector_readiness::PersonaSetup {
    let blockers: Vec<super::connector_readiness::SetupBlocker> = runtime_missing
        .iter()
        .filter_map(super::connector_readiness::SetupBlocker::from_readiness)
        .collect();
    let trigger_types: Vec<String> = ir
        .triggers
        .iter()
        .map(|t| {
            t.trigger_type
                .clone()
                .unwrap_or_else(|| "manual".to_string())
        })
        .collect();
    // …plus what the design-pass hygiene pass had to change. A build that
    // silently demoted a schedule to manual and then reported a persona
    // that "runs on its own" is the exact drift this list closes.
    //
    // …plus, for a kp hire, every connector the requested-surface
    // constraint took off the build. Same reasoning one level up: a
    // connector the design pass drew and the hire never asked for is a
    // fact about this persona's reach, and the operator reads reach here.
    let mut notes = design_hygiene.notes();
    notes.extend(kp_surface_notes.iter().cloned());
    super::connector_readiness::build_persona_setup(blockers, trigger_types, notes)
}

/// Mutable counters tracked during the transaction.
#[allow(dead_code)]
struct PromoteCounters {
    tools_created: u32,
    triggers_created: u32,
    subscriptions_created: u32,
    created_trigger_ids: Vec<String>,
}

// ============================================================================
// Step 1: Build structured DesignUseCase[] from agent_ir
// ============================================================================

fn build_structured_use_cases(ir: &crate::db::models::AgentIr) -> UseCaseData {
    if ir.use_cases.is_empty() {
        return UseCaseData {
            structured: Vec::new(),
        };
    }

    let mut structured = Vec::new();

    for (idx, uc) in ir.use_cases.iter().enumerate() {
        // The LLM-emitted id when there is one, so the charter's
        // `spec.migratedFromUseCaseId` provenance points at the id the build
        // conversation and the recipe both used. A Simple-variant capability
        // has none, so it falls back to a minted one.
        let uc_id = match uc {
            crate::db::models::agent_ir::AgentIrUseCase::Structured(d) => {
                d.id.as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            }
            crate::db::models::agent_ir::AgentIrUseCase::Simple(_) => None,
        }
        .unwrap_or_else(|| format!("uc-{}", uuid::Uuid::new_v4()));

        let title = uc.title().to_string();
        let description = uc.description().to_string();
        let category = uc.category().to_string();
        let execution_mode = uc.execution_mode().to_string();

        // Curated one-liner (feeds the runtime Active Capabilities section,
        // which prefers it over description) + advisory tool preferences.
        // Both live on the source UC and the target DesignUseCase but were
        // silently dropped by this projection until 2026-07.
        let (capability_summary, tool_hints, input_schema) = match uc {
            crate::db::models::agent_ir::AgentIrUseCase::Structured(d) => (
                d.capability_summary
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                d.tool_hints.clone().filter(|h| !h.is_empty()),
                // Preserve input_schema so design_context.useCases universally
                // carries the recipe's declared params — this is what lets the
                // catalog `sync_capability_parameters` command re-derive on a
                // later adopt/remove without losing the promote-time params.
                d.input_schema.clone(),
            ),
            crate::db::models::agent_ir::AgentIrUseCase::Simple(_) => (None, None, None),
        };

        let suggested_trigger = ir.triggers.get(idx).map(|t| {
            serde_json::json!({
                "type": t.trigger_type.as_deref().unwrap_or("manual"),
                "cron": t.config.as_ref().and_then(|c| c.get("cron")).and_then(|v| v.as_str()),
                "description": t.description.as_deref().unwrap_or(""),
            })
        });

        // Extract per-use-case event subscriptions via typed accessor.
        let event_subs: Vec<serde_json::Value> = uc
            .event_subscriptions()
            .iter()
            .filter_map(|e| {
                let event_type = e.event_type.as_deref().unwrap_or("");
                if event_type.is_empty() {
                    return None;
                }
                let mut sub = serde_json::json!({
                    "event_type": event_type,
                    "source_filter": e.source_filter.as_deref(),
                    "enabled": true,
                });
                // Carry the declared direction: `create_event_subscriptions_in_tx`
                // and `collect_persona_emit_event_types` both key off it, and an
                // emit that loses it becomes a listen on the persona's own output.
                if let Some(d) = e
                    .direction
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                {
                    sub["direction"] = serde_json::Value::String(d.to_string());
                }
                Some(sub)
            })
            .collect();

        let error_handling = uc.error_handling().to_string();

        // Per-UC model override carried through so the runner's failover
        // chain can seed the primary model from the capability-specific
        // preference. Shape: null | string ("haiku") | full ModelProfile obj.
        //
        // C7 — also carry through review_policy / generation_settings /
        // memory_policy so the dispatch layer's `pick_generation_policy`
        // can route `mode: "auto_triage"` to the second-pass evaluator
        // (auto_triage.rs). Without these fields the runtime falls back
        // to permissive defaults regardless of what the build LLM
        // declared per build prompt rules 16d / 21.
        let (
            model_override,
            model_rationale,
            review_policy,
            generation_settings,
            memory_policy,
            source_recipe_id,
            source_recipe_version,
        ) = match uc {
            crate::db::models::agent_ir::AgentIrUseCase::Structured(d) => (
                d.model_override.clone(),
                // Normalize empty rationale strings to None so the UI never
                // renders an empty tooltip just because the LLM emitted "".
                d.model_rationale
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                d.review_policy.clone(),
                d.generation_settings.clone(),
                d.memory_policy.clone(),
                d.source_recipe_id.clone(),
                d.source_recipe_version.clone(),
            ),
            crate::db::models::agent_ir::AgentIrUseCase::Simple(_) => {
                (None, None, None, None, None, None, None)
            }
        };

        structured.push(serde_json::json!({
            "id": uc_id,
            "title": title,
            "description": description,
            "category": category,
            "execution_mode": execution_mode,
            "suggested_trigger": suggested_trigger,
            "event_subscriptions": event_subs,
            "error_handling": error_handling,
            "model_override": model_override,
            "model_rationale": model_rationale,
            "review_policy": review_policy,
            "generation_settings": generation_settings,
            "memory_policy": memory_policy,
            // Curated one-liner + advisory tools (restored 2026-07 — the Active
            // Capabilities renderer prefers capability_summary over description).
            "capability_summary": capability_summary,
            "tool_hints": tool_hints,
            // Declared recipe params — kept so a later catalog sync can re-derive.
            "input_schema": input_schema,
            // Catalog provenance (Foundry arc) — lights the "Adopted" badge
            // for template-/Foundry-attached recipes; adopted_at marks the
            // promote moment (catalog-UI adoptions stamp their own).
            "source_recipe_id": source_recipe_id,
            "source_recipe_version": source_recipe_version,
            "adopted_at": source_recipe_id.as_ref().map(|_| chrono::Utc::now().to_rfc3339()),
        }));
    }

    UseCaseData { structured }
}

// ============================================================================
// Step 2: Prepare tool actions (resolve existing vs new definitions)
// ============================================================================

fn prepare_tool_actions(
    ir: &crate::db::models::AgentIr,
    db: &crate::db::DbPool,
    all_connectors: &[ConnectorDefinition],
) -> (Vec<ToolAction>, Vec<String>) {
    use crate::db::models::agent_ir::AgentIrTool;

    let mut tool_actions = Vec::new();
    let mut tool_names = Vec::new();
    let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let default_schema = r#"{"type":"object","properties":{},"additionalProperties":true}"#;

    // Pre-extract the first connector from the agent IR for generic tool linkage.
    // Generic tools like "http_request" are transport utilities that don't inherently
    // know which API they serve — the agent's connectors define that.
    let ir_primary_connector: Option<String> = ir
        .required_connectors
        .first()
        .and_then(|c| c.name().map(|n| n.to_string()));

    for tool in &ir.tools {
        let name = tool.name().to_string();
        if name.is_empty() {
            continue;
        }

        let normalized: String = name
            .chars()
            .enumerate()
            .fold(String::new(), |mut acc, (i, c)| {
                if c.is_uppercase() && i > 0 {
                    acc.push('_');
                }
                acc.push(c.to_ascii_lowercase());
                acc
            });

        if !seen_names.insert(normalized.clone()) {
            continue;
        }
        tool_names.push(name.clone());

        // Try to find an existing tool definition by name
        let existing_def = tool_repo::get_definition_by_name(db, &normalized)
            .ok()
            .flatten()
            .or_else(|| tool_repo::get_definition_by_name(db, &name).ok().flatten());

        if let Some(def) = existing_def {
            tool_actions.push(ToolAction {
                name,
                existing_def_id: Some(def.id),
                create_input: None,
            });
            continue;
        }

        let (category, description, input_schema, output_schema, req_cred, impl_guide) = match tool
        {
            AgentIrTool::Structured(d) => {
                let is = d
                    .input_schema
                    .as_ref()
                    .map(|v| serde_json::to_string(v).unwrap_or_default())
                    .or_else(|| {
                        d.parameters.as_ref().map(|p| {
                            serde_json::json!({"type": "object", "properties": p}).to_string()
                        })
                    })
                    .or_else(|| Some(default_schema.to_string()));
                let os = d
                    .output_schema
                    .as_ref()
                    .map(|v| serde_json::to_string(v).unwrap_or_default())
                    .or_else(|| Some(default_schema.to_string()));
                (
                    d.category.as_deref().unwrap_or("api").to_string(),
                    d.description.as_deref().unwrap_or("").to_string(),
                    is,
                    os,
                    d.requires_credential_type.clone(),
                    d.implementation_guide.clone(),
                )
            }
            AgentIrTool::Simple(_) => {
                let inferred_cred = infer_credential_type(&normalized, all_connectors);
                (
                    "api".to_string(),
                    format!("Auto-created from build: {}", name),
                    Some(default_schema.to_string()),
                    Some(default_schema.to_string()),
                    inferred_cred,
                    None,
                )
            }
        };

        // For generic transport tools (http_request, etc.), fall back to the agent's
        // primary connector when name-based inference fails. This bridges the gap
        // between "http_request" and "alpha_vantage" in template-adopted agents.
        let effective_req_cred = req_cred
            .or_else(|| infer_credential_type(&normalized, all_connectors))
            .or_else(|| {
                if GENERIC_TOOL_NAMES.contains(&normalized.as_str()) {
                    ir_primary_connector.clone()
                } else {
                    None
                }
            });

        tool_actions.push(ToolAction {
            name,
            existing_def_id: None,
            create_input: Some(CreateToolDefinitionInput {
                name: normalized,
                category,
                description,
                script_path: String::new(),
                input_schema,
                output_schema,
                requires_credential_type: effective_req_cred,
                implementation_guide: impl_guide,
                is_builtin: Some(false),
            }),
        });
    }

    // Auto-register built-in drive tools for drive-using personas. Prefer
    // existing definitions (idempotent across rebuilds) — only create fresh
    // rows the first time a workspace sees them.
    if persona_uses_drive(ir) {
        for (tool_name, tool_desc) in DRIVE_BUILTIN_TOOLS {
            if !seen_names.insert((*tool_name).to_string()) {
                continue;
            }
            let existing_def = tool_repo::get_definition_by_name(db, tool_name)
                .ok()
                .flatten();
            tool_names.push((*tool_name).to_string());
            if let Some(def) = existing_def {
                tool_actions.push(ToolAction {
                    name: (*tool_name).to_string(),
                    existing_def_id: Some(def.id),
                    create_input: None,
                });
            } else {
                tool_actions.push(ToolAction {
                    name: (*tool_name).to_string(),
                    existing_def_id: None,
                    create_input: Some(CreateToolDefinitionInput {
                        name: (*tool_name).to_string(),
                        category: "drive".to_string(),
                        description: (*tool_desc).to_string(),
                        script_path: String::new(),
                        input_schema: Some(default_schema.to_string()),
                        output_schema: Some(default_schema.to_string()),
                        requires_credential_type: None,
                        implementation_guide: None,
                        is_builtin: Some(true),
                    }),
                });
            }
        }
    }

    (tool_actions, tool_names)
}

// ============================================================================
// Step 2b: Auto-fill missing webhook secrets
// ============================================================================

/// Ensure every webhook trigger has a `webhook_secret` in its config.
/// Templates and adoption flows generate webhook triggers without a secret
/// because the user has no UI to provide one pre-promotion. Rather than
/// blocking promotion, we auto-generate a random secret.
fn ensure_webhook_secrets(ir: &mut crate::db::models::AgentIr) {
    for t in &mut ir.triggers {
        if t.trigger_type.as_deref() != Some("webhook") {
            continue;
        }
        if mint_webhook_secret_if_missing(&mut t.config) {
            tracing::info!(
                "Auto-generated webhook_secret for webhook trigger (description: {:?})",
                t.description
            );
        }
    }
}

/// Mint a random `webhook_secret` into a webhook trigger's config when it has
/// none (absent, null or blank). Returns whether one was minted.
///
/// Shared by every materializer of MODEL-authored triggers — promote and the
/// n8n / instant-adopt import — because a template or LLM draft has no UI to
/// supply a secret, and `engine/webhook.rs` rejects every secretless call.
/// The human door (`trigger_repo::create`) deliberately does not mint.
pub(crate) fn mint_webhook_secret_if_missing(config: &mut Option<serde_json::Value>) -> bool {
    let needs_secret = match config.as_ref() {
        None | Some(serde_json::Value::Null) => true,
        Some(cfg) => cfg
            .get("webhook_secret")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .is_empty(),
    };
    if !needs_secret {
        return false;
    }
    if matches!(config, None | Some(serde_json::Value::Null)) {
        *config = Some(serde_json::json!({}));
    }
    match config.as_mut().and_then(|c| c.as_object_mut()) {
        Some(obj) => {
            obj.insert(
                "webhook_secret".to_string(),
                serde_json::Value::String(uuid::Uuid::new_v4().to_string()),
            );
            true
        }
        // A non-object config is left for the door to refuse by name.
        None => false,
    }
}

// ============================================================================
// Step 2c: Normalize agent icon to "agent-icon:<catalog_id>" format
// ============================================================================

/// The 20-icon catalog — MUST stay in sync with `src/lib/icons/agentIconCatalog.ts`.
/// Tuple: (id, suggested_hex_color).
const AGENT_ICON_CATALOG: &[(&str, &str)] = &[
    ("assistant", "#8b5cf6"),
    ("code", "#06b6d4"),
    ("data", "#3b82f6"),
    ("security", "#ef4444"),
    ("monitor", "#f59e0b"),
    ("email", "#ec4899"),
    ("document", "#a78bfa"),
    ("support", "#14b8a6"),
    ("automation", "#f97316"),
    ("research", "#6366f1"),
    ("finance", "#22c55e"),
    ("marketing", "#e879f9"),
    ("devops", "#0ea5e9"),
    ("content", "#c084fc"),
    ("sales", "#fb923c"),
    ("hr", "#4ade80"),
    ("legal", "#94a3b8"),
    ("notification", "#fbbf24"),
    ("calendar", "#2dd4bf"),
    ("search", "#818cf8"),
];

/// Normalize `ir.icon` to `agent-icon:<catalog_id>` — the only icon shape the
/// frontend renderers (PersonaIcon, PersonaAvatar) can handle. The build LLM
/// historically returns Lucide PascalCase names ("Mail", "Database") which
/// render as literal text in the avatar and as a default robot in PersonaIcon.
///
/// Resolution order (first match wins):
///   1. Already `agent-icon:<valid id>` → keep
///   2. Bare catalog id (case-insensitive) → prepend prefix
///   3. Known Lucide PascalCase → mapped catalog id
///   4. Dominant connector in `ir.required_connectors` → mapped id
///   5. Keyword scan of `ir.name` + `ir.description` → mapped id
///   6. Fallback `assistant`
///
/// Also fills `ir.color` from the catalog's suggested color when empty, so
/// the snapshot and persona row get a consistent theme-aware accent.
fn normalize_agent_icon(ir: &mut crate::db::models::AgentIr) {
    const PREFIX: &str = "agent-icon:";

    fn lookup_catalog(id: &str) -> Option<&'static str> {
        AGENT_ICON_CATALOG
            .iter()
            .find(|(x, _)| *x == id)
            .map(|(x, _)| *x)
    }

    fn catalog_color(id: &str) -> Option<&'static str> {
        AGENT_ICON_CATALOG
            .iter()
            .find(|(x, _)| *x == id)
            .map(|(_, c)| *c)
    }

    // Lucide PascalCase name → nearest catalog id.
    fn lucide_to_id(name: &str) -> Option<&'static str> {
        match name {
            "Mail" | "MailOpen" | "AtSign" | "Send" | "Inbox" => Some("email"),
            "Database" | "BarChart" | "BarChart2" | "BarChart3" | "PieChart" | "LineChart"
            | "Table" | "Table2" => Some("data"),
            "MessageSquare" | "MessageCircle" | "MessagesSquare" | "Bot" => Some("assistant"),
            "Code" | "Code2" | "GitBranch" | "GitCommit" | "GitPullRequest" | "Github"
            | "Terminal" | "TerminalSquare" => Some("code"),
            "FileText" | "FileCode" | "File" | "Files" | "BookOpen" | "Book" | "Notebook"
            | "NotebookText" => Some("document"),
            "Bell" | "BellRing" | "BellDot" => Some("notification"),
            "Calendar" | "CalendarDays" | "CalendarCheck" | "CalendarClock" | "Clock" | "Timer" => {
                Some("calendar")
            }
            "Search" | "SearchCheck" | "ScanSearch" | "Binoculars" => Some("search"),
            "Shield" | "ShieldCheck" | "ShieldAlert" | "Lock" | "KeyRound" | "Key" => {
                Some("security")
            }
            "DollarSign" | "CircleDollarSign" | "Banknote" | "Wallet" | "CreditCard"
            | "Receipt" => Some("finance"),
            "Users" | "UserPlus" | "UserCheck" | "User" | "UserCog" => Some("hr"),
            "Briefcase" | "Scale" | "Gavel" | "FileSignature" => Some("legal"),
            "Megaphone" | "Speaker" | "Sparkles" | "Palette" | "Image" | "Camera" => {
                Some("marketing")
            }
            "Zap" | "Workflow" | "Cog" | "Settings" | "Settings2" => Some("automation"),
            "Activity" | "Gauge" | "Heart" | "HeartPulse" => Some("monitor"),
            "Headphones" | "LifeBuoy" | "HelpCircle" => Some("support"),
            "Server" | "Cloud" | "CloudCog" | "Container" | "Boxes" => Some("devops"),
            "Flask" | "FlaskConical" | "Microscope" | "Lightbulb" | "GraduationCap" => {
                Some("research")
            }
            "ShoppingCart" | "ShoppingBag" | "Store" | "TrendingUp" | "Target" => Some("sales"),
            "Edit" | "Edit2" | "Edit3" | "Pen" | "PenTool" | "PenLine" | "Type" => Some("content"),
            _ => None,
        }
    }

    // Connector service name → catalog id (lowercase substring match).
    fn connector_to_id(name: &str) -> Option<&'static str> {
        let n = name.to_lowercase();
        let c = |needle: &str| n.contains(needle);
        if c("gmail") || c("outlook") || c("mailgun") || c("sendgrid") || c("mailchimp") {
            return Some("email");
        }
        if c("github") || c("gitlab") || c("bitbucket") {
            return Some("code");
        }
        if c("notion") || c("confluence") {
            return Some("document");
        }
        if c("airtable")
            || c("postgres")
            || c("mysql")
            || c("supabase")
            || c("sheets")
            || c("bigquery")
        {
            return Some("data");
        }
        if c("slack") || c("discord") || c("telegram") || c("teams") || c("whatsapp") {
            return Some("assistant");
        }
        if c("stripe") || c("quickbooks") || c("xero") || c("plaid") {
            return Some("finance");
        }
        if c("hubspot") || c("salesforce") || c("pipedrive") || c("attio") {
            return Some("sales");
        }
        if c("sentry") || c("datadog") || c("newrelic") || c("grafana") {
            return Some("monitor");
        }
        if c("jira") || c("linear") || c("asana") || c("clickup") || c("trello") {
            return Some("devops");
        }
        if c("google-calendar") || c("google_calendar") || c("calcom") || c("calendly") {
            return Some("calendar");
        }
        if c("zendesk") || c("intercom") || c("freshdesk") {
            return Some("support");
        }
        if c("greenhouse") || c("workday") || c("lever") {
            return Some("hr");
        }
        if c("docusign") || c("hellosign") {
            return Some("legal");
        }
        None
    }

    // Keyword scan mirrors `src/lib/icons/autoAssignIcons.ts` KEYWORD_MAP — order matters (first match wins).
    fn keyword_scan(text: &str) -> Option<&'static str> {
        let t = text.to_lowercase();
        let any = |kws: &[&str]| kws.iter().any(|kw| t.contains(kw));
        if any(&["developer", "codebase", "feature flag", "source code"]) {
            return Some("code");
        }
        if any(&["devops", "sentry", "infrastructure", "deploy", "incident"]) {
            return Some("devops");
        }
        if any(&["security", "vulnerability", "sentinel"]) {
            return Some("security");
        }
        if any(&["monitor", "watchdog", "health check"]) {
            return Some("monitor");
        }
        if any(&["email", "inbox", "mail", "digest", "newsletter"]) {
            return Some("email");
        }
        if any(&["document", "documentation", "knowledge base", "wiki"]) {
            return Some("document");
        }
        if any(&[
            "support",
            "helpdesk",
            "ticket",
            "escalation",
            "customer service",
        ]) {
            return Some("support");
        }
        if any(&["automat", "workflow", "orchestrat"]) {
            return Some("automation");
        }
        if any(&["research", "intelligence", "analyst", "insight", "scout"]) {
            return Some("research");
        }
        if any(&[
            "finance",
            "invoice",
            "expense",
            "budget",
            "billing",
            "revenue",
            "accounting",
            "payment",
        ]) {
            return Some("finance");
        }
        if any(&["marketing", "campaign", "seo", "content distribution"]) {
            return Some("marketing");
        }
        if any(&["editorial", "blog", "writer"]) {
            return Some("content");
        }
        if any(&["sales", "crm", "proposal", "outbound"]) {
            return Some("sales");
        }
        if any(&["recruit", "onboard", "hiring", "employee"]) {
            return Some("hr");
        }
        if any(&["legal", "contract", "compliance", "regulation"]) {
            return Some("legal");
        }
        if any(&["notification", "webhook"]) {
            return Some("notification");
        }
        if any(&["calendar", "schedule", "meeting", "appointment", "deadline"]) {
            return Some("calendar");
        }
        if any(&["search", "discover", "explore", "lookup"]) {
            return Some("search");
        }
        if any(&["data", "analytics", "chart", "metric", "dashboard"]) {
            return Some("data");
        }
        None
    }

    // ---- Resolve the canonical catalog id ----
    let resolved_id: &'static str = 'resolve: {
        if let Some(raw) = ir
            .icon
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            // Case 1: already `agent-icon:<valid id>`
            if let Some(rest) = raw.strip_prefix(PREFIX) {
                if let Some(id) = lookup_catalog(rest) {
                    break 'resolve id;
                }
            }
            // Case 2: bare catalog id (case-insensitive)
            let lower = raw.to_lowercase();
            if let Some(id) = lookup_catalog(&lower) {
                break 'resolve id;
            }
            // Case 3: Lucide PascalCase name
            if let Some(id) = lucide_to_id(raw) {
                break 'resolve id;
            }
        }
        // Case 4: dominant connector
        if let Some(id) = ir
            .required_connectors
            .iter()
            .find_map(|c| c.name().and_then(connector_to_id))
        {
            break 'resolve id;
        }
        // Case 5: keyword scan of name + description
        let text = format!(
            "{} {}",
            ir.name.as_deref().unwrap_or(""),
            ir.description.as_deref().unwrap_or(""),
        );
        keyword_scan(&text).unwrap_or("assistant")
    };

    let previous = ir.icon.clone();
    ir.icon = Some(format!("{}{}", PREFIX, resolved_id));

    // Backfill color from catalog if empty
    let color_empty = ir
        .color
        .as_deref()
        .map(|s| s.trim().is_empty())
        .unwrap_or(true);
    if color_empty {
        if let Some(col) = catalog_color(resolved_id) {
            ir.color = Some(col.to_string());
        }
    }

    if previous.as_deref() != ir.icon.as_deref() {
        tracing::info!(
            previous = ?previous,
            resolved = %resolved_id,
            "normalize_agent_icon: rewrote persona icon to catalog id"
        );
    }
}

// ============================================================================
// Step 3: Validate triggers before the transaction
// ============================================================================

fn validate_triggers(ir: &crate::db::models::AgentIr) -> Result<(), AppError> {
    for t in &ir.triggers {
        let raw_type = t.trigger_type.as_deref().unwrap_or("manual");
        let trigger_type = trigger_repo::normalize_trigger_type(raw_type);
        let config_str = t
            .config
            .as_ref()
            .map(|v| serde_json::to_string(v).unwrap_or_default());
        trigger_repo::validate_trigger_type(trigger_type)?;
        // `validate_all`, not `validate_config`: the polling SSRF guard and the
        // "a schedule with neither cron nor interval never fires" preflight used
        // to run only in the create_trigger IPC command, which this path does
        // not go through. A build could therefore promote a schedule trigger
        // with an empty config and no one found out until it silently never ran.
        trigger_repo::validate_all(trigger_type, config_str.as_deref())?;
    }
    Ok(())
}

// ============================================================================
// Step 4: Build design_context and design_result JSON
// ============================================================================

fn build_design_json(
    ir: &crate::db::models::AgentIr,
    tool_names: &[String],
    credential_links: &std::collections::HashMap<String, String>,
) -> (String, String) {
    let ir_triggers: Option<&Vec<crate::db::models::agent_ir::AgentIrTrigger>> =
        if ir.triggers.is_empty() {
            None
        } else {
            Some(&ir.triggers)
        };
    let ir_events: Option<&Vec<crate::db::models::agent_ir::AgentIrEvent>> = if ir.events.is_empty()
    {
        None
    } else {
        Some(&ir.events)
    };
    let ir_use_cases_json: Vec<serde_json::Value> = ir
        .use_cases
        .iter()
        .filter_map(|uc| serde_json::to_value(uc).ok())
        .collect();

    let connectors = ir.effective_connectors_json();
    let summary = ir.design_summary();

    // Stage B WP4: no `useCases` array — the structured entries are minted
    // as `persona_responsibilities` charters by the promote path instead
    // (the envelope keeps its other keys; the full IR still lands in
    // `last_design_result` via the design_result below).
    let design_context = serde_json::json!({
        "summary": summary,
        "builderMeta": {
            "creationMethod": "matrix"
        },
        // connectorName -> credentialId. The execution runtime
        // (`inject_design_context_credentials`) honours this map first when
        // resolving which vault credential to inject — so an abstract
        // connector role (`crm`) bound here to a concrete credential
        // (`attio`) actually reaches the running persona.
        "credentialLinks": credential_links,
    });

    let design_result = serde_json::json!({
        "suggested_tools": tool_names,
        "suggested_connectors": connectors,
        "suggested_triggers": ir_triggers.map(|t| serde_json::to_value(t).unwrap_or_default()),
        "structured_prompt": ir.structured_prompt.clone(),
        "full_prompt_markdown": ir.system_prompt.as_deref(),
        "suggested_event_subscriptions": ir_events.map(|e| serde_json::to_value(e).unwrap_or_default()),
        "suggested_notification_channels": ir.messages.clone(),
        "use_case_flows": ir_use_cases_json,
        "service_flow": serde_json::to_value(&ir.service_flow).unwrap_or_default(),
        // C7 — preserve the v3 persona block (mission, principles[],
        // constraints[], decision_principles[], etc.) so downstream
        // consumers like auto_triage's extract_principles_from_design_result
        // can read structured arrays without re-parsing prompt prose.
        "persona": ir.persona.clone(),
    });

    (
        serde_json::to_string(&design_context).unwrap_or_default(),
        serde_json::to_string(&design_result).unwrap_or_default(),
    )
}

// ============================================================================
// Step 5: Encrypt notification channels (pre-transaction)
// ============================================================================

fn prepare_notification_channels(
    ir: &crate::db::models::AgentIr,
) -> Result<Option<String>, AppError> {
    let channel_val = ir.notification_channel_array();
    let raw = channel_val.map(|v| serde_json::to_string(v).unwrap_or_default());
    match &raw {
        Some(json) if !json.trim().is_empty() => {
            Ok(Some(persona_repo::encrypt_notification_channels(json)?))
        }
        other => Ok(other.clone()),
    }
}

// ============================================================================
// Step 6: Identify connectors needing credential setup
// ============================================================================

fn find_connectors_needing_setup(ir: &crate::db::models::AgentIr) -> Vec<String> {
    use crate::db::models::agent_ir::AgentIrConnector;
    ir.required_connectors
        .iter()
        .filter(|c| match c {
            AgentIrConnector::Simple(_) => true, // simple string = no credential info
            AgentIrConnector::Structured(d) => !d.has_credential.unwrap_or(false),
        })
        .filter_map(|c| c.name().map(|n| n.to_string()))
        .collect()
}

/// Given a list of connector names flagged as needing setup, return the ones
/// that still are not ready, using the unified connector-readiness resolver
/// (`commands::design::connector_readiness`). This replaces the old
/// `vault_missing_connectors` + `BUILTIN_LOCAL_CONNECTORS` allowlist, which
/// only understood vault credentials and silently flagged every builtin
/// binding-backed connector (`codebase`, …). A pool failure is treated as
/// "all flagged are missing" — better to surface a setup warning than
/// silently let a misconfigured persona run.
fn connectors_missing_setup(
    pool: &crate::db::DbPool,
    flagged: &[String],
) -> Vec<super::connector_readiness::Readiness> {
    use super::connector_readiness::{Readiness, SetupKind};
    let conn = match pool.get() {
        Ok(c) => c,
        // Pool failure — treat every flagged connector as missing rather
        // than silently letting a misconfigured persona run.
        Err(_) => {
            return flagged
                .iter()
                .map(|f| Readiness::NeedsSetup {
                    connector: f.clone(),
                    kind: SetupKind::VaultCredential,
                })
                .collect();
        }
    };
    super::connector_readiness::missing_connectors(&conn, flagged.iter())
}

// ============================================================================
// Transaction: create tool definitions + assign to persona
// ============================================================================

fn create_tools_in_tx(
    tx: &rusqlite::Transaction<'_>,
    persona_id: &str,
    tool_actions: &[ToolAction],
    now: &str,
) -> Result<u32, AppError> {
    let mut tools_created = 0u32;

    for action in tool_actions {
        let def_id = if let Some(ref existing_id) = action.existing_def_id {
            existing_id.clone()
        } else if let Some(ref input) = action.create_input {
            if input.name.trim().is_empty() {
                return Err(AppError::Validation("Tool name cannot be empty".into()));
            }
            let def_id = uuid::Uuid::new_v4().to_string();
            let is_builtin = input.is_builtin.unwrap_or(false) as i32;
            let insert_result = tx.execute(
                "INSERT INTO persona_tool_definitions
                 (id, name, category, description, script_path,
                  input_schema, output_schema, requires_credential_type,
                  implementation_guide, is_builtin,
                  created_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)",
                rusqlite::params![
                    def_id,
                    input.name,
                    input.category,
                    input.description,
                    input.script_path,
                    input.input_schema,
                    input.output_schema,
                    input.requires_credential_type,
                    input.implementation_guide,
                    is_builtin,
                    now,
                ],
            );
            match insert_result {
                Ok(_) => def_id,
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    tx.query_row(
                        "SELECT id FROM persona_tool_definitions WHERE LOWER(name) = LOWER(?1)",
                        rusqlite::params![input.name],
                        |row| row.get::<_, String>(0),
                    )
                    .map_err(|e| {
                        AppError::Internal(format!(
                            "Tool '{}' exists but could not be looked up: {e}",
                            action.name
                        ))
                    })?
                }
                Err(e) => return Err(AppError::Database(e)),
            }
        } else {
            continue;
        };

        // Assign tool to persona (skip if already assigned)
        let existing_assignment: Option<String> = tx
            .query_row(
                "SELECT id FROM persona_tools WHERE persona_id = ?1 AND tool_id = ?2",
                rusqlite::params![persona_id, def_id],
                |row| row.get(0),
            )
            .ok();

        if existing_assignment.is_none() {
            let assign_id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO persona_tools (id, persona_id, tool_id, tool_config, created_at)
                 VALUES (?1, ?2, ?3, NULL, ?4)",
                rusqlite::params![assign_id, persona_id, def_id, now],
            )
            .map_err(AppError::Database)?;
        }
        tools_created += 1;
    }

    Ok(tools_created)
}

// ============================================================================
// Cross-persona chain detection
// ============================================================================
//
// The event bus self-scopes persona-emitted events to the emitting persona
// unless the subscription has an explicit `source_filter` (see
// `engine::bus.rs::match_event` lines 131-145). That defends two unrelated
// personas with overlapping event names from triggering each other's runs,
// but it also blocks intentional cross-persona chains (Persona X emits
// `news.draft.captured`; Persona Y listens for the same event from elsewhere).
//
// At promote time we know the full emit set the persona produces. Any LISTEN
// subscription whose event_type is NOT in that set must be coming from a
// different persona — defaulting `source_filter = "*"` for those entries
// makes the chain wire up automatically. Intra-persona self-loops (event
// emitted AND listened to by the same persona) keep the null source_filter
// so the bus's self-scoping protects them.
//
// Used by both `create_triggers_in_tx` (event_listener trigger configs) and
// `create_event_subscriptions_in_tx` (persona_event_subscriptions rows).
fn collect_persona_emit_event_types(
    ir: &crate::db::models::AgentIr,
    use_cases: &UseCaseData,
) -> std::collections::HashSet<String> {
    let mut emits: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Persona-level legacy events list.
    for evt in &ir.events {
        if evt.direction.as_deref() == Some("emit") {
            if let Some(et) = evt.event_type.as_deref() {
                if !et.is_empty() {
                    emits.insert(et.to_string());
                }
            }
        }
    }

    // Per-UC event_subscriptions[direction == "emit"].
    for uc in &use_cases.structured {
        if let Some(subs) = uc.get("event_subscriptions").and_then(|v| v.as_array()) {
            for sub in subs {
                if sub.get("direction").and_then(|v| v.as_str()) == Some("emit") {
                    if let Some(et) = sub.get("event_type").and_then(|v| v.as_str()) {
                        if !et.is_empty() {
                            emits.insert(et.to_string());
                        }
                    }
                }
            }
        }
    }

    emits
}

// ============================================================================
// Transaction: create triggers linked to their charters
// ============================================================================

/// `responsibility_ids` are the freshly minted charter row ids, positionally
/// aligned with `ir.triggers` (the same idx-alignment contract the legacy
/// `use_case_ids` slotting used — `build_structured_use_cases` and the mint
/// both preserve `ir.use_cases` order). Stage B WP4: the row's legacy
/// `use_case_id` column is no longer written here — new triggers carry
/// `responsibility_id` only.
fn create_triggers_in_tx(
    tx: &rusqlite::Transaction<'_>,
    persona_id: &str,
    ir: &crate::db::models::AgentIr,
    responsibility_ids: &[String],
    persona_emits: &std::collections::HashSet<String>,
) -> Result<(u32, Vec<String>), AppError> {
    let mut triggers_created = 0u32;
    let mut created_trigger_ids = Vec::new();

    for (idx, t) in ir.triggers.iter().enumerate() {
        let raw_type = t.trigger_type.as_deref().unwrap_or("manual");
        let trigger_type = trigger_repo::normalize_trigger_type(raw_type).to_string();
        // Normalise event-listener configs so the dispatcher's
        // `listen_event_type` lookup finds them. The v3 build prompt uses
        // `event_type` because that's the user-facing field name on
        // `event_subscriptions`; the persistence layer's runtime matcher keys
        // off `listen_event_type`. Translate here at the boundary so the LLM
        // doesn't have to know the storage detail.
        let config = t.config.as_ref().map(|v| {
            if trigger_type == "event_listener" {
                if let Some(obj) = v.as_object() {
                    let mut patched = obj.clone();
                    if !patched.contains_key("listen_event_type") {
                        if let Some(et) = patched
                            .get("event_type")
                            .and_then(|x| x.as_str())
                            .map(str::to_string)
                        {
                            patched.insert(
                                "listen_event_type".to_string(),
                                serde_json::Value::String(et),
                            );
                        }
                    }
                    // Cross-persona chain default: when this trigger listens
                    // for an event that no UC in this same persona emits, the
                    // event has to come from a different persona. The bus's
                    // self-scoping rule would silently drop those matches
                    // unless source_filter is set, so default to "*" (any
                    // source) when the LLM didn't specify one.
                    let listen_et = patched
                        .get("listen_event_type")
                        .and_then(|x| x.as_str())
                        .map(str::to_string);
                    if !patched.contains_key("source_filter") {
                        if let Some(et) = listen_et {
                            if !persona_emits.contains(&et) {
                                patched.insert(
                                    "source_filter".to_string(),
                                    serde_json::Value::String("*".to_string()),
                                );
                            }
                        }
                    }
                    return serde_json::to_string(&patched).unwrap_or_default();
                }
            }
            serde_json::to_string(v).unwrap_or_default()
        });
        let responsibility_id = responsibility_ids
            .get(idx)
            .or_else(|| responsibility_ids.last())
            .cloned();

        // Through the one write door, not a hand-rolled INSERT: `create_in`
        // validates (incl. the SSRF guard), encrypts, arms a time-based trigger
        // or refuses it by name, and pairs the Fix-4a auto-listener in this
        // same transaction. This INSERT used to re-implement the arming inline
        // and skipped the listener, so a promoted schedule/polling/webhook
        // trigger published into a bus nothing listened on until the hourly
        // backfill sweep. Stage B WP4: `use_case_id` is no longer written —
        // new triggers carry `responsibility_id` only.
        let input = crate::db::models::CreateTriggerInput {
            persona_id: persona_id.to_string(),
            trigger_type,
            config,
            enabled: Some(true),
            use_case_id: None,
        };
        let trigger_id = trigger_repo::create_in(tx, &input, responsibility_id.as_deref())?;

        created_trigger_ids.push(trigger_id);
        triggers_created += 1;
    }

    Ok((triggers_created, created_trigger_ids))
}

// ============================================================================
// Transaction: create event subscriptions
// ============================================================================

fn create_event_subscriptions_in_tx(
    tx: &rusqlite::Transaction<'_>,
    persona_id: &str,
    ir: &crate::db::models::AgentIr,
    use_cases: &UseCaseData,
    persona_emits: &std::collections::HashSet<String>,
    now: &str,
) -> Result<u32, AppError> {
    let mut subscriptions_created = 0u32;

    // Helper: only LISTEN-direction subscriptions become persona_event_subscriptions
    // rows (EMIT-direction entries are documentation for the agent's outbound
    // signals). Accept both "subscribe" (legacy v1/v2) and "listen" (v3.1) as
    // synonyms — the v3 build prompt emits "listen" explicitly.
    fn is_listen(d: Option<&str>) -> bool {
        matches!(d.unwrap_or("subscribe"), "subscribe" | "listen")
    }

    // Track (event_type, source_filter) pairs we've already inserted so the
    // same subscription declared both on a UC and at the persona level doesn't
    // produce a duplicate row.
    let mut seen: std::collections::HashSet<(String, Option<String>)> =
        std::collections::HashSet::new();

    // -- Per-UC subscriptions (v3 primary location) --------------------------
    //
    // Previously: this loop only built a lookup table and never inserted
    // anything. The v3 prompt puts event_subscriptions ONLY on use_cases,
    // so nothing ended up in persona_event_subscriptions and the event bus
    // found no subscriber for `drive.document.added` etc. Now we create a
    // row per listen subscription found on any use case.
    for uc in &use_cases.structured {
        let uc_id = uc.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if uc_id.is_empty() {
            continue;
        }
        let subs = match uc.get("event_subscriptions").and_then(|v| v.as_array()) {
            Some(s) => s,
            None => continue,
        };
        for sub in subs {
            let event_type = match sub.get("event_type").and_then(|v| v.as_str()) {
                Some(et) if !et.is_empty() => et.to_string(),
                _ => continue,
            };
            let direction = sub.get("direction").and_then(|v| v.as_str());
            if !is_listen(direction) {
                continue;
            }
            // Cross-persona chain default — see `collect_persona_emit_event_types`.
            // When this persona doesn't emit this event itself, the event has to
            // arrive from a different persona; default source_filter to "*" so
            // the bus's self-scoping rule doesn't silently drop the match.
            let source_filter: Option<String> = sub
                .get("source_filter")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    if persona_emits.contains(&event_type) {
                        None
                    } else {
                        Some("*".to_string())
                    }
                });

            let key = (event_type.clone(), source_filter.clone());
            if !seen.insert(key) {
                continue;
            }

            let sub_id = uuid::Uuid::new_v4().to_string();
            let rows = tx.execute(
                "INSERT OR IGNORE INTO persona_event_subscriptions
                 (id, persona_id, event_type, source_filter, enabled, use_case_id, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?6)",
                rusqlite::params![sub_id, persona_id, event_type, source_filter, uc_id, now],
            ).map_err(AppError::Database)?;
            if rows > 0 {
                subscriptions_created += 1;
            }
        }
    }

    // -- Persona-level ir.events (legacy path) -------------------------------
    //
    // Still supported for older LLM outputs / templates that hoist events.
    // Per-UC entries take precedence (inserted above); this loop only fills in
    // entries that did NOT appear per-UC.
    //
    // Build a reverse lookup so persona-level events can still be attributed
    // to the first UC that mentioned the same event_type, keeping the
    // use_case_id column non-null whenever possible.
    let mut event_to_use_case: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for uc in &use_cases.structured {
        let uc_id = uc.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(subs) = uc.get("event_subscriptions").and_then(|v| v.as_array()) {
            for sub in subs {
                if let Some(et) = sub.get("event_type").and_then(|v| v.as_str()) {
                    if !et.is_empty() {
                        event_to_use_case
                            .entry(et.to_string())
                            .or_insert_with(|| uc_id.to_string());
                    }
                }
            }
        }
    }

    for evt in &ir.events {
        let event_type = evt.event_type.as_deref().unwrap_or("").to_string();
        if event_type.is_empty() {
            continue;
        }
        if !is_listen(evt.direction.as_deref()) {
            continue;
        }

        // Same cross-persona-chain default as the per-UC loop above.
        let source_filter: Option<String> = evt.source_filter.clone().or_else(|| {
            if persona_emits.contains(&event_type) {
                None
            } else {
                Some("*".to_string())
            }
        });
        let key = (event_type.clone(), source_filter.clone());
        if !seen.insert(key) {
            continue;
        }

        let use_case_id: Option<&str> = event_to_use_case.get(&event_type).map(|s| s.as_str());
        let sub_id = uuid::Uuid::new_v4().to_string();
        let rows = tx.execute(
            "INSERT OR IGNORE INTO persona_event_subscriptions
             (id, persona_id, event_type, source_filter, enabled, use_case_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?6)",
            rusqlite::params![sub_id, persona_id, event_type, source_filter, use_case_id, now],
        ).map_err(AppError::Database)?;

        if rows > 0 {
            subscriptions_created += 1;
        }
    }

    Ok(subscriptions_created)
}

// ============================================================================
// Transaction: create output assertions from v3.1 `output_assertions[]`
// ============================================================================

/// Persist every entry in `ir.output_assertions` as a row in
/// `output_assertions`. The normalizer (`template_v3::hoist_output_assertions`)
/// already merged persona-level + per-UC entries and injected the baseline
/// NotContains assertion. Each row is enabled by default; authors can opt out
/// per-assertion with `"enabled": false`.
fn create_output_assertions_in_tx(
    tx: &rusqlite::Transaction<'_>,
    persona_id: &str,
    ir: &crate::db::models::AgentIr,
    now: &str,
) -> Result<u32, AppError> {
    let mut created = 0u32;
    for a in &ir.output_assertions {
        let name = a
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("Unnamed assertion");
        let description = a.get("description").and_then(|v| v.as_str());
        let assertion_type = a
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("not_contains");
        let config_value = a
            .get("config")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let config = serde_json::to_string(&config_value).unwrap_or_else(|_| "{}".into());
        let severity = a
            .get("severity")
            .and_then(|v| v.as_str())
            .unwrap_or("warning");
        let on_failure = a
            .get("on_failure")
            .and_then(|v| v.as_str())
            .unwrap_or("log");
        let enabled: i32 = if a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true) {
            1
        } else {
            0
        };

        let id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO output_assertions
             (id, persona_id, name, description, assertion_type, config, severity, on_failure, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            rusqlite::params![id, persona_id, name, description, assertion_type, config, severity, on_failure, enabled, now],
        ).map_err(AppError::Database)?;
        created += 1;
    }
    Ok(created)
}

// ============================================================================
// Transaction: seed memories from the IR's `persona.core_memories[]`
// ============================================================================

/// Most core memories one promote seeds. The build prompt asks for a handful;
/// a runaway IR must not flood the persona's memory store.
const MAX_CORE_MEMORIES: usize = 12;

/// Write the build's resolved `persona.core_memories[]` (`{title, content}`)
/// as `persona_memories` rows, inside the promote transaction.
///
/// Seed knowledge, not runtime memory: a capability's `memory_policy` governs
/// what a RUN may write and does not gate this. Idempotent across re-promotes:
/// an entry whose (stripped) title the persona already holds is skipped. An
/// entry with an empty title or content is skipped and logged — never `?`'d,
/// because one bad entry must not roll back the whole promote. Content goes
/// through `memories::create_in`, so HTML stripping, category validation and
/// the write-path dedup are the repo's, not re-implemented here.
fn create_core_memories_in_tx(
    tx: &rusqlite::Transaction<'_>,
    persona_id: &str,
    ir: &crate::db::models::AgentIr,
) -> Result<u32, AppError> {
    let Some(entries) = ir
        .persona
        .as_ref()
        .and_then(|p| p.get("core_memories"))
        .and_then(|v| v.as_array())
    else {
        return Ok(0);
    };
    if entries.len() > MAX_CORE_MEMORIES {
        tracing::warn!(
            persona_id = %persona_id,
            proposed = entries.len(),
            cap = MAX_CORE_MEMORIES,
            "promote: core_memories over cap — seeding the first {MAX_CORE_MEMORIES}"
        );
    }

    let mut created = 0u32;
    for entry in entries.iter().take(MAX_CORE_MEMORIES) {
        let title = entry.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let content = entry.get("content").and_then(|v| v.as_str()).unwrap_or("");
        let stripped_title = personas_core::validation::strip_html_tags(title);
        if stripped_title.trim().is_empty() {
            tracing::warn!(persona_id = %persona_id, "promote: core memory without a title skipped");
            continue;
        }

        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM persona_memories WHERE persona_id = ?1 AND title = ?2)",
                rusqlite::params![persona_id, stripped_title],
                |row| row.get(0),
            )
            .map_err(AppError::Database)?;
        if exists {
            continue;
        }

        let category = entry
            .get("category")
            .and_then(|v| v.as_str())
            .map(crate::db::models::normalize_category)
            .unwrap_or(crate::db::models::DEFAULT_MEMORY_CATEGORY);
        let input = crate::db::models::CreatePersonaMemoryInput {
            persona_id: persona_id.to_string(),
            title: title.to_string(),
            content: content.to_string(),
            category: Some(category.to_string()),
            source_execution_id: None,
            importance: None,
            tags: None,
            use_case_id: None,
        };
        match crate::db::repos::core::memories::create_in(tx, &input) {
            Ok((_, true)) => created += 1,
            Ok((_, false)) => {}
            // Empty content / invalid fields: skip this entry, keep the promote.
            Err(AppError::Validation(why)) => tracing::warn!(
                persona_id = %persona_id,
                title = %stripped_title,
                reason = %why,
                "promote: core memory skipped"
            ),
            Err(e) => return Err(e),
        }
    }
    Ok(created)
}

// ============================================================================
// Transaction: update persona row with promoted fields
// ============================================================================

fn update_persona_in_tx(
    tx: &rusqlite::Transaction<'_>,
    persona_id: &str,
    ir: &crate::db::models::AgentIr,
    notification_channels: &Option<String>,
    design_context_str: &str,
    design_result_str: &str,
    now: &str,
) -> Result<(), AppError> {
    let structured_prompt_str: Option<String> = ir
        .structured_prompt
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_default());

    // Rule 28 mirror: when the persona has exactly one use_case with a
    // recommended model, promote that model up to the persona-level
    // `model_profile` so the runtime defaults match the build's
    // recommendation even on simple personas. Multi-use-case personas
    // keep their existing persona default — per-UC `model_override` in
    // `design_context.useCases[]` already drives runtime selection there.
    let solo_model_profile_json: Option<String> = solo_use_case_model_profile(ir);
    // A kp hire that asked for a model (`spec.modelProfile`, bridge doc
    // §10.14) was created WITH that `model_profile`; the design pass's
    // recommendation must not replace what the requester — and, for a gig
    // persona, the operator's policy — agreed to. So a kp-linked draft that
    // already carries a model profile keeps it; any other persona (and a kp
    // hire that named no model) takes the solo seed exactly as before.
    let keeps_requested_model: bool = tx
        .query_row(
            "SELECT model_profile, design_context FROM personas WHERE id = ?1",
            rusqlite::params![persona_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>("model_profile")?,
                    r.get::<_, Option<String>>("design_context")?,
                ))
            },
        )
        .map(|(mp, dc)| kp_requested_model_is_pinned(mp.as_deref(), dc.as_deref()))
        .unwrap_or(false);
    let solo_model_profile_json = if keeps_requested_model {
        None
    } else {
        solo_model_profile_json
    };

    tx.execute(
        "UPDATE personas SET
            name = COALESCE(?1, name),
            description = COALESCE(?2, description),
            system_prompt = COALESCE(?3, system_prompt),
            structured_prompt = COALESCE(?4, structured_prompt),
            icon = COALESCE(?5, icon),
            color = COALESCE(?6, color),
            enabled = 1,
            lifecycle = 'active',
            notification_channels = COALESCE(?7, notification_channels),
            design_context = ?8,
            last_design_result = ?9,
            model_profile = COALESCE(?10, model_profile),
            updated_at = ?11
         WHERE id = ?12",
        rusqlite::params![
            ir.name.as_deref(),
            ir.description.as_deref(),
            ir.system_prompt.as_deref(),
            structured_prompt_str,
            ir.icon.as_deref(),
            ir.color.as_deref(),
            notification_channels,
            design_context_str,
            design_result_str,
            solo_model_profile_json,
            now,
            persona_id,
        ],
    )
    .map_err(AppError::Database)?;

    tracing::info!(
        persona_id = %persona_id,
        has_name = ir.name.is_some(),
        has_structured_prompt = ir.structured_prompt.is_some(),
        seeded_solo_model = solo_model_profile_json.is_some(),
        "promote_build_draft: persona update succeeded (in transaction)"
    );

    Ok(())
}

/// A kp-hired draft (its `design_context` carries a `kpLink`) that already has
/// a non-empty `model_profile` was given that model by the hire request, and
/// promote keeps it rather than seeding the design's solo-use-case model.
fn kp_requested_model_is_pinned(model_profile: Option<&str>, design_context: Option<&str>) -> bool {
    let has_profile = model_profile.is_some_and(|m| !m.trim().is_empty());
    let kp_hired = design_context
        .and_then(|dc| serde_json::from_str::<serde_json::Value>(dc).ok())
        .is_some_and(|v| v.get("kpLink").is_some_and(|l| !l.is_null()));
    has_profile && kp_hired
}

/// When the IR has exactly ONE structured use_case with a non-null
/// `model_override`, normalize that override into the persona-level
/// `model_profile` JSON shape (`{"model": "..."}` or full ModelProfile).
/// Returns `None` for multi-use-case personas, simple-string use cases,
/// or use cases without an override — in those cases the existing
/// persona model_profile stays untouched (per `COALESCE(?, model_profile)`).
fn solo_use_case_model_profile(ir: &crate::db::models::AgentIr) -> Option<String> {
    if ir.use_cases.len() != 1 {
        return None;
    }
    let only = ir.use_cases.first()?;
    let data = match only {
        crate::db::models::agent_ir::AgentIrUseCase::Structured(d) => d,
        crate::db::models::agent_ir::AgentIrUseCase::Simple(_) => return None,
    };
    let override_val = data.model_override.clone()?;
    if override_val.is_null() {
        return None;
    }
    // Two accepted shapes:
    //   "claude-sonnet-5-5"          → wrap into {"model": "..."}
    //   {"model": "...", "effort":…}  → forward verbatim
    let normalized = match override_val {
        serde_json::Value::String(s) => serde_json::json!({"model": s}),
        v @ serde_json::Value::Object(_) => v,
        _ => return None,
    };
    serde_json::to_string(&normalized).ok()
}

// ============================================================================
// Transaction: create version snapshot
// ============================================================================

fn create_version_snapshot_in_tx(
    tx: &rusqlite::Transaction<'_>,
    persona_id: &str,
    ir: &crate::db::models::AgentIr,
    design_context_str: &str,
    design_result_str: &str,
    resolved_cells: &str,
    now: &str,
) -> Result<(), AppError> {
    let sp_str: Option<String> = ir
        .structured_prompt
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let version_id = uuid::Uuid::new_v4().to_string();
    let version_number: i32 = tx.query_row(
        "SELECT COALESCE(MAX(version_number), 0) + 1 FROM persona_prompt_versions WHERE persona_id = ?1",
        rusqlite::params![persona_id],
        |row| row.get(0),
    ).map_err(AppError::Database)?;

    tx.execute(
        "INSERT INTO persona_prompt_versions
         (id, persona_id, version_number, structured_prompt, system_prompt, change_summary, tag, created_at,
          design_context, last_design_result, resolved_cells, icon, color)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        rusqlite::params![
            version_id, persona_id, version_number, sp_str,
            ir.system_prompt.as_deref().map(|s| s.to_string()),
            Some("Promoted from PersonaMatrix build".to_string()),
            "experimental", now,
            Some(design_context_str), Some(design_result_str),
            Some(resolved_cells.to_string()),
            ir.icon.as_deref().map(|s| s.to_string()),
            ir.color.as_deref().map(|s| s.to_string()),
        ],
    ).map_err(AppError::Database)?;

    Ok(())
}

// ============================================================================
// Post-transaction: update trigger schedules (best-effort)
// ============================================================================

fn update_trigger_schedules(db: &crate::db::DbPool, trigger_ids: &[String]) {
    for trigger_id in trigger_ids {
        if let Ok(trigger) = trigger_repo::get_by_id(db, trigger_id) {
            if let Some(next_at) =
                crate::engine::scheduler::compute_next_trigger_at(&trigger, chrono::Utc::now())
            {
                let _ = db.get().map(|c| {
                    c.execute(
                        "UPDATE persona_triggers SET next_trigger_at = ?1, updated_at = ?2 WHERE id = ?3",
                        rusqlite::params![next_at, chrono::Utc::now().to_rfc3339(), trigger_id],
                    ).ok();
                });
            }
        }
    }
}

// ============================================================================
// Inner promote logic — orchestrator
// ============================================================================

/// Inner promote logic — callable from both Tauri command and test automation.
///
/// All entity creation (tools, triggers, event subscriptions, persona update,
/// version snapshot, session phase transition) is wrapped in a single SQLite
/// transaction so that a failure at any step rolls back the entire promotion,
/// preventing partially-promoted orphan state.
/// `excluded_use_case_ids`: capability ids the user excluded via the Phase
/// 5b preview panel. Match against the LLM-emitted Structured-variant id
/// (e.g. `uc_morning_digest`). Simple-variant capabilities have no id and
/// are never excluded by this path. Empty list = promote everything.
pub async fn promote_build_draft_inner(
    state: &Arc<AppState>,
    session_id: String,
    persona_id: String,
    excluded_use_case_ids: Vec<String>,
) -> Result<serde_json::Value, AppError> {
    let prepared =
        prepare_promote(&state.db, &session_id, &persona_id, excluded_use_case_ids).await?;
    let committed = commit_promote(&state.db, &session_id, &persona_id, prepared)?;
    if committed.smee_relays_created > 0 {
        // Notify the relay manager to pick up the new rows immediately.
        state.smee_relay_notifier.notify();
    }
    Ok(committed.result)
}

/// The read-only half of promote: load the session (with the agent_ir retry),
/// hydrate, normalize, apply adoption answers, trim to a kp surface, run the
/// design-pass hygiene, apply exclusions, and validate. Writes nothing and
/// emits nothing, which is what lets [`preview_promote`] run it before the
/// click and refuse exactly what promote would refuse.
async fn prepare_promote(
    db: &crate::db::DbPool,
    session_id: &str,
    persona_id: &str,
    excluded_use_case_ids: Vec<String>,
) -> Result<PreparedPromote, AppError> {
    let mut session = build_session_repo::get_by_id(db, session_id)?
        .ok_or_else(|| AppError::NotFound(format!("Build session {session_id}")))?;

    session
        .phase
        .validate_transition(BuildPhase::Promoted)
        .map_err(AppError::Validation)?;

    // Brief retry on agent_ir absence: the build pipeline emits `phase:
    // test_complete` slightly before the agent_ir column is written. A caller
    // that promotes immediately on `test_complete` (e.g. the test bridge)
    // hits a ~100–300ms race where the row exists but `agent_ir` is still
    // null. Re-fetch up to ~2s before failing. See C5-handoff-2026-04-26 §2.
    if session.agent_ir.is_none() {
        for attempt in 1..=20u32 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            match build_session_repo::get_by_id(db, session_id)? {
                Some(refreshed) if refreshed.agent_ir.is_some() => {
                    tracing::info!(
                        session_id = %session_id,
                        attempt,
                        "promote_build_draft: agent_ir became available after retry"
                    );
                    session = refreshed;
                    break;
                }
                Some(refreshed) => {
                    session = refreshed;
                }
                None => {
                    return Err(AppError::NotFound(format!(
                        "Build session {session_id} disappeared while waiting for agent_ir"
                    )));
                }
            }
        }
    }

    // Belt-and-braces normalization (§5.3 item 5 of C4-build-from-scratch-v3-handoff.md):
    // CLI build-from-scratch sessions bypass create_adoption_session, so their
    // agent_ir may still be v3-shaped when we hit this promote path. Run the
    // same normalizer here — no-op if already flat.
    //
    // Persona core dials (`payload.persona.core` — motivation/stance/risk
    // dials) are captured here because the typed `AgentIr` deserialization
    // below drops the persona object; stamped into `personas.core_profile`
    // after the promote transaction (Design-D parity with instant adopt —
    // until 2026-07-06 the mainline promote path silently lost the dials).
    let promoted_core: Option<String>;
    let mut ir: crate::db::models::AgentIr = match &session.agent_ir {
        None => {
            return Err(AppError::Validation(
                "Build session has no agent_ir (field is null after retry)".to_string(),
            ))
        }
        Some(raw) => {
            let mut payload: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
                tracing::error!(session_id = %session_id, error = %e, "Failed to parse agent_ir as JSON for promotion");
                AppError::Validation(format!("Build session agent_ir parse error: {e}"))
            })?;
            // 2026-05-09 — Stage B Phase 2: hydrate recipe_refs before the
            // existing flatten step. No-op for sessions whose stored agent_ir
            // is already inline (build-from-scratch, or pre-Phase-2 templates).
            let pool_for_lookup = db.clone();
            let lookup = |id: &str| -> Result<crate::db::models::RecipeDefinition, AppError> {
                crate::db::repos::resources::recipes::get_by_id(&pool_for_lookup, id)
            };
            if let Err(e) = crate::engine::template_v3::hydrate_recipe_refs(&mut payload, lookup) {
                // Proceeding with an un-hydrated payload produces a structurally
                // broken persona (recipe_refs left as unexpanded placeholders
                // instead of real tool/config). Fail closed instead of silently
                // promoting a broken persona.
                tracing::error!(
                    session_id = %session_id,
                    error = %e,
                    "promote_build_draft: recipe_ref hydration failed — aborting promotion"
                );
                return Err(AppError::Validation(format!(
                    "Recipe hydration failed during promotion: {e}"
                )));
            }
            promoted_core = payload
                .pointer("/persona/core")
                .filter(|c| !c.is_null())
                .map(|c| c.to_string());
            if crate::engine::template_v3::is_v3_shape(&payload) {
                crate::engine::template_v3::normalize_v3_to_flat(&mut payload);
                tracing::info!(
                    session_id = %session_id,
                    "promote_build_draft: normalized v3 agent_ir to flat AgentIr"
                );
            }
            serde_json::from_value(payload).map_err(|e| {
                tracing::error!(session_id = %session_id, error = %e, "Failed to deserialize agent_ir into AgentIr struct after normalization");
                AppError::Validation(format!("Build session agent_ir shape error: {e}"))
            })?
        }
    };

    tracing::info!(
        persona_id = %persona_id,
        has_name = ir.name.is_some(),
        has_system_prompt = ir.system_prompt.is_some(),
        system_prompt_len = ir.system_prompt.as_deref().map(|s| s.len()).unwrap_or(0),
        has_structured_prompt = ir.structured_prompt.is_some(),
        "promote_build_draft: extracted IR fields"
    );

    // Apply adoption questionnaire answers: variable substitution + configuration section +
    // credential binding rewrite. This ensures the promoted persona's prompt carries the
    // user's configured values AND its required_connectors point to the concrete connectors
    // the user picked (so the matrix shows the right services and runtime credential
    // resolution finds the right vault entries).
    // Parsed once and kept: the charter mint below needs the same
    // `credential_bindings` to resolve a v3 recipe's connector TYPES into the
    // charter's bound connector allowlist. Before Recipe v3 this binding was
    // scoped to the `if let` and the mint could not see it.
    let adoption_answers: Option<crate::engine::adoption_answers::AdoptionAnswers> = session
        .adoption_answers
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    if let Some(answers) = adoption_answers.as_ref() {
        crate::engine::adoption_answers::substitute_variables(&mut ir, answers);
        crate::engine::adoption_answers::inject_configuration_section(&mut ir, answers);
        crate::engine::adoption_answers::apply_credential_bindings_to_connectors(&mut ir, answers);
        tracing::info!(persona_id = %persona_id, answer_count = answers.answers.len(), binding_count = answers.credential_bindings.len(), "Applied adoption answers to agent_ir for promotion");
    }

    // kp hires only: narrow the tool AND connector sets to the surface the hire
    // asked for, before ANY of it is turned into `persona_tools` rows, resolved
    // into `credentialLinks`, or counted by the connector-readiness pass. This
    // is the same constraint the verification pass applied in
    // `oneshot::run_test_pass` — applied again here because the two must not
    // disagree: filtering only at test time would verify one surface and attach
    // another. No-op for every build without a `kp_link`.
    //
    // The trim is kept because a dropped *connector* is operator-visible news:
    // it is reported into `setup_detail.notes` below, next to the design-pass
    // hygiene notes, so a hire that came back narrower than the design pass
    // drew it says so instead of just looking small.
    let kp_surface_trim =
        crate::engine::build_session::apply_kp_tool_surface(db, persona_id, &mut ir, "promote");
    let mut kp_surface_notes: Vec<String> = kp_surface_trim
        .as_ref()
        .map(|trim| trim.notes())
        .unwrap_or_default();

    // Requirement-driven kp hires only: every `constraints[]` item of the
    // hire's `kp.agent-requirements.v1` reaches the promoted prompt VERBATIM,
    // whatever the design pass did with it — and which ones the design had
    // reflected in its own words is reported next to the surface notes, so a
    // design that dropped a MUST says so in `setup_detail` instead of shipping
    // quietly without it. No-op for every other build.
    if let Some(check) =
        crate::engine::build_session::apply_kp_requirement_constraints(db, persona_id, &mut ir)
    {
        kp_surface_notes.extend(check.notes());
    }

    // Recipe parameterization (Foundry arc, 2026-07): derive tunable params from
    // each capability's `input_schema` and synthesize a `## Capability
    // Parameters` section into structured_prompt.instructions so the
    // `{{param.*}}` refs resolve at runtime. The persona.parameters rows that
    // back these refs are written post-transaction below (merged under any
    // template-authored params). Computed here, before the section is baked
    // into the IR that the transaction persists.
    let recipe_capability_params =
        crate::engine::recipe_parameters::derive_capability_params(&ir.use_cases);
    crate::engine::recipe_parameters::inject_capability_parameters_section(
        &mut ir,
        &recipe_capability_params,
    );

    // Design-pass hygiene — the ONE place a build's *suggested* triggers are
    // made safe for the validators that run below. A cadence suggestion that
    // cannot be honoured costs the trigger; it must never cost the build.
    //
    // Bench sweep #17 (2026-08-25) lost two one-shot kp hire sessions here,
    // 20–40 minutes of Claude session each, to two strings:
    // `Invalid cron expression: Invalid value: {{param.daily_audit_hour}}` (an
    // unresolved template) and `Invalid cron expression: Expected 5 fields,
    // got 1` (a bare shorthand). Both came out of `validate_triggers` below.
    //
    // `{{param.*}}` stays legitimate in prose — the capability-parameters
    // section injected just above is meant to carry it, and
    // `engine::prompt::variables` resolves it against `persona.parameters` at
    // run time. It is only ever scrubbed out of fields a validator parses.
    //
    // The leniency is scoped HERE, to model output. `trigger_repo::create` /
    // `update` (the trigger UI) stay strict: a human who types `daily` is told
    // so immediately and for free.
    //
    // Ordered BEFORE `ensure_webhook_secrets` on purpose: a templated
    // `webhook_secret` is dropped here and minted for real one line down.
    // See docs/architecture/cloud-integration-bridge.md §10.6.
    let design_hygiene = crate::validation::design_pass_hygiene::normalize_design_output(&mut ir);
    if !design_hygiene.is_empty() {
        // One line per change — a build that quietly lost a schedule has to
        // leave a trail that names the field and the raw value, not just a count.
        for note in design_hygiene.notes() {
            tracing::warn!(
                session_id = %session_id,
                persona_id = %persona_id,
                note = %note,
                "design-pass hygiene: repaired the design output before validation"
            );
        }
        tracing::warn!(
            session_id = %session_id,
            persona_id = %persona_id,
            normalized = design_hygiene.normalized_count(),
            dropped = design_hygiene.dropped_count(),
            summary = %design_hygiene.summary(),
            "design-pass hygiene: the design output would not have validated — normalized instead of failing the build"
        );
    }

    // Auto-generate webhook_secret for webhook triggers that lack one.
    // Templates and adoption flows produce webhook triggers without a secret
    // since the user has no UI to set one before promotion.
    ensure_webhook_secrets(&mut ir);

    // Coerce `ir.icon` to the `agent-icon:<id>` form the frontend renderers
    // expect. The build LLM historically returns Lucide PascalCase names
    // which render as either a default robot (PersonaIcon) or literal text
    // (PersonaAvatar). This fills `ir.color` from the catalog too when empty.
    normalize_agent_icon(&mut ir);

    // ================================================================
    // Pre-transaction preparation (read-only + encryption)
    // ================================================================

    // A-grade Phase 5b (2026-05-03): apply user-driven capability
    // exclusions from the preview panel before building structured use
    // cases. Match against the LLM-emitted Structured variant id
    // (uc_morning_digest), not the post-promote UUID-rekeyed id which
    // doesn't exist yet. Simple variants have no id to match — they
    // pass through unchanged. Removes the matching entries from
    // `ir.use_cases` AND any aligned `ir.triggers` slot so the promoted
    // persona doesn't carry phantom trigger rows referencing dropped UCs.
    if !excluded_use_case_ids.is_empty() {
        let excluded: std::collections::HashSet<&str> =
            excluded_use_case_ids.iter().map(|s| s.as_str()).collect();
        let original_count = ir.use_cases.len();
        // Track which indices we drop so the parallel `triggers` array
        // (positionally aligned to use_cases per build_structured_use_cases'
        // contract) can be filtered to match.
        let mut keep_indices: Vec<usize> = Vec::with_capacity(original_count);
        for (idx, uc) in ir.use_cases.iter().enumerate() {
            let drop = match uc {
                crate::db::models::agent_ir::AgentIrUseCase::Structured(d) => {
                    d.id.as_deref().is_some_and(|id| excluded.contains(id))
                }
                crate::db::models::agent_ir::AgentIrUseCase::Simple(_) => false,
            };
            if !drop {
                keep_indices.push(idx);
            }
        }
        if keep_indices.len() < original_count {
            let kept_set: std::collections::HashSet<usize> = keep_indices.iter().copied().collect();
            ir.use_cases = ir
                .use_cases
                .iter()
                .enumerate()
                .filter(|(idx, _)| kept_set.contains(idx))
                .map(|(_, uc)| uc.clone())
                .collect();
            // Filter triggers in-place by positional alignment so a UC
            // dropped at index N no longer has its corresponding trigger
            // promoted into persona_triggers. Triggers without a matching
            // UC are kept (e.g. persona-wide triggers that were never
            // aligned in the first place); only positionally-aligned
            // entries are filtered.
            if ir.triggers.len() == original_count {
                ir.triggers = ir
                    .triggers
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| kept_set.contains(idx))
                    .map(|(_, t)| t.clone())
                    .collect();
            }
            tracing::info!(
                session_id = %session_id,
                persona_id = %persona_id,
                excluded_count = original_count - keep_indices.len(),
                requested_excluded = excluded_use_case_ids.len(),
                kept_count = keep_indices.len(),
                "Applied user-driven capability exclusions before promote"
            );
        }
    }

    let use_cases = build_structured_use_cases(&ir);
    let all_connectors = connector_repo::get_all(db).unwrap_or_default();
    let (tool_actions, tool_names) = prepare_tool_actions(&ir, db, &all_connectors);
    validate_triggers(&ir)?;
    let notification_channels = prepare_notification_channels(&ir)?;
    // Phase 1 (build-readiness redesign) — bind every Credential-class
    // connector to a concrete vault credential and bake the resulting
    // connectorName->credentialId map into design_context.credentialLinks.
    // Without this, an abstract connector role declared by a template (e.g.
    // `crm`) with no covering vault-category question reaches runtime
    // unbound and the persona executes with no credential. See
    // docs/architecture/build-readiness-redesign.md.
    let credential_links: std::collections::HashMap<String, String> = {
        let connector_names: Vec<String> = ir
            .required_connectors
            .iter()
            .filter_map(|c| c.name().map(|n| n.to_string()))
            .collect();
        match db.get() {
            Ok(conn) => {
                super::connector_readiness::resolve_credential_links(&conn, connector_names.iter())
            }
            Err(_) => std::collections::HashMap::new(),
        }
    };
    let (design_context_str, design_result_str) =
        build_design_json(&ir, &tool_names, &credential_links);
    // KP bridge (WP4): promote rebuilds design_context from the build IR,
    // which would silently drop the typed `kp_link` the kp_hire_request
    // approval stamped on the draft persona — and with it every future
    // outbound KP report. Read it off the pre-promote row, re-inject it into
    // the fresh envelope, and keep it for the post-commit `activated` push.
    let kp_link: Option<(crate::db::models::KpLink, String)> =
        persona_repo::get_by_id(db, persona_id).ok().and_then(|p| {
            let promoted_name = ir.name.clone().unwrap_or_else(|| p.name.clone());
            p.parsed_design_context()
                .kp_link
                .map(|link| (link, promoted_name))
        });
    // Same hazard, same fix, for the App master hire (P4): the binding to the
    // project, the charter row pointer (`mandate_key` carries the
    // persona_responsibilities row id), the seeded KPI ids and the UNSUPPORTED
    // cadence kinds all live on `design_context.appMaster`, and a rebuild would
    // drop them — leaving a persona that owns an app with no record that it does.
    let app_master_link: Option<crate::db::models::AppMasterLink> =
        persona_repo::get_by_id(db, persona_id)
            .ok()
            .and_then(|p| p.parsed_design_context().app_master);
    let dev_project_id: Option<String> = persona_repo::get_by_id(db, persona_id)
        .ok()
        .and_then(|p| p.parsed_design_context().dev_project_id);
    // Same hazard for a kp gig persona's home project (`placement.projectId`
    // → `homeProjectId`, bridge doc §10.14): the persona → project link the
    // Monitor reads, and the persona's default working directory. Only a kp
    // hire's is re-injected — the one door that sets it before a build — so
    // every other promote is unchanged.
    let home_project_id: Option<String> = if kp_link.is_some() {
        persona_repo::get_by_id(db, persona_id)
            .ok()
            .and_then(|p| p.parsed_design_context().home_project_id)
    } else {
        None
    };
    let design_context_str = {
        let needs_reinject = kp_link.is_some()
            || app_master_link.is_some()
            || dev_project_id.is_some()
            || home_project_id.is_some();
        match (
            needs_reinject,
            serde_json::from_str::<serde_json::Value>(&design_context_str),
        ) {
            (true, Ok(mut v)) => {
                if let Some((link, _)) = &kp_link {
                    v["kpLink"] = serde_json::to_value(link).unwrap_or(serde_json::Value::Null);
                }
                if let Some(am) = &app_master_link {
                    v["appMaster"] = serde_json::to_value(am).unwrap_or(serde_json::Value::Null);
                }
                if let Some(pid) = &dev_project_id {
                    v["devProjectId"] = serde_json::Value::String(pid.clone());
                }
                if let Some(pid) = &home_project_id {
                    v["homeProjectId"] = serde_json::Value::String(pid.clone());
                }
                v.to_string()
            }
            _ => design_context_str,
        }
    };
    let connectors_needing_setup = find_connectors_needing_setup(&ir);
    Ok(PreparedPromote {
        session,
        ir,
        promoted_core,
        adoption_answers,
        kp_surface_notes,
        recipe_capability_params,
        design_hygiene,
        use_cases,
        tool_actions,
        notification_channels,
        design_context_str,
        design_result_str,
        kp_link,
        connectors_needing_setup,
    })
}

/// The write half of promote: mint charters, run the promote transaction, and
/// the best-effort post-commit stamps. Takes only what [`prepare_promote`]
/// decided, so every refusal promote can make happens before this runs.
fn commit_promote(
    db: &crate::db::DbPool,
    session_id: &str,
    persona_id: &str,
    prepared: PreparedPromote,
) -> Result<CommittedPromote, AppError> {
    let PreparedPromote {
        session,
        ir,
        promoted_core,
        adoption_answers,
        kp_surface_notes,
        recipe_capability_params,
        design_hygiene,
        use_cases,
        tool_actions,
        notification_channels,
        design_context_str,
        design_result_str,
        kp_link,
        connectors_needing_setup,
    } = prepared;

    // ================================================================
    // Stage B WP4 — mint the promoted capabilities as charters
    // ================================================================
    // One `persona_responsibilities` row per structured entry, through the
    // engine's operator door (full field preservation — the same mapper the
    // instant-adopt path uses, which is what kills the historical adopt/
    // promote write asymmetry). Minted BEFORE the transaction because the
    // engine door is pool-based and SQLite holds the write lock once the tx
    // starts writing; the charter ids are stamped onto the trigger rows
    // inside the tx, and a tx failure deletes the freshly minted rows so a
    // failed promote leaves no charter behind. Superseded charters from an
    // earlier promote of the same persona are retired only AFTER commit.
    let minted_charters = super::template_adopt::mint_charters_from_use_cases(
        db,
        persona_id,
        &use_cases.structured,
        adoption_answers.as_ref(),
    )?;
    let charter_ids: Vec<String> = minted_charters.iter().map(|r| r.id.clone()).collect();

    // ================================================================
    // BEGIN TRANSACTION — all writes are atomic from here
    // ================================================================
    // The connection and the transaction belong to the persistence layer:
    // `build_session_repo::with_promote_tx` checks out, opens an IMMEDIATE
    // transaction (the snapshot step reads MAX(version_number) and then writes
    // against it), commits on Ok and rolls back on Err. This command only
    // supplies the writes, and holds no pooled connection of its own — which
    // matters because the post-commit section below asks the pool for more.
    let tx_outcome = build_session_repo::with_promote_tx(db, |tx| {
        let now = chrono::Utc::now().to_rfc3339();

        let tools_created = create_tools_in_tx(tx, persona_id, &tool_actions, &now)?;
        // Compute the persona's own emit-event set once; both trigger config
        // patching and subscription insertion need it to decide whether an inbound
        // listen is intra-persona (self-loop) or cross-persona (chain) so the
        // promote path can default `source_filter = "*"` for chain inbounds.
        let persona_emits = collect_persona_emit_event_types(&ir, &use_cases);
        let (triggers_created, created_trigger_ids) =
            create_triggers_in_tx(tx, persona_id, &ir, &charter_ids, &persona_emits)?;
        let subscriptions_created = create_event_subscriptions_in_tx(
            tx,
            persona_id,
            &ir,
            &use_cases,
            &persona_emits,
            &now,
        )?;
        let assertions_created = create_output_assertions_in_tx(tx, persona_id, &ir, &now)?;
        let memories_created = create_core_memories_in_tx(tx, persona_id, &ir)?;
        update_persona_in_tx(
            tx,
            persona_id,
            &ir,
            &notification_channels,
            &design_context_str,
            &design_result_str,
            &now,
        )?;
        create_version_snapshot_in_tx(
            tx,
            persona_id,
            &ir,
            &design_context_str,
            &design_result_str,
            &session.resolved_cells,
            &now,
        )?;

        // Transition build session to Promoted
        tx.execute(
            "UPDATE build_sessions SET phase = ?1, updated_at = ?2 WHERE id = ?3",
            rusqlite::params![BuildPhase::Promoted.as_str(), now, session_id],
        )
        .map_err(AppError::Database)?;

        Ok((
            tools_created,
            triggers_created,
            created_trigger_ids,
            subscriptions_created,
            assertions_created,
            memories_created,
        ))
    });
    let (
        tools_created,
        triggers_created,
        created_trigger_ids,
        subscriptions_created,
        assertions_created,
        memories_created,
    ) = match tx_outcome {
        Ok(v) => v,
        Err(e) => {
            // The tx rolled back; take the pre-tx charter mint with it.
            super::template_adopt::delete_charter_rows(db, &charter_ids);
            return Err(e);
        }
    };

    // Re-promote parity with the wholesale design_context.useCases overwrite
    // the legacy path did: the previous promote's use-case-born charters are
    // superseded by this mint — retire them (hand-authored charters carry no
    // `spec.migrated_from_use_case_id` marker and are never touched).
    super::template_adopt::retire_use_case_born_charters(
        db,
        persona_id,
        &charter_ids.iter().cloned().collect(),
    );

    // KP bridge (WP4) — the persona update above flipped `lifecycle = 'active'`;
    // if this persona was hired through a KP request, tell the KP app.
    // Best-effort fire-and-forget, mirroring the post-commit stamps below.
    if let Some((link, name)) = &kp_link {
        crate::engine::kp_reporter::push_lifecycle_event(link, "activated", persona_id, name);
    }

    // Design D — stamp the authored core dials into `core_profile` (the
    // deliberation moderator routes by it; persona turns speak from it).
    // Best-effort post-commit, mirroring instant adopt (template_adopt.rs).
    // Seed-if-absent (living-agent): once an operator has authored a Core, a
    // re-promote must NEVER overwrite it — the guard makes the stamp a no-op
    // on any row that already carries one.
    if let Some(core) = &promoted_core {
        if let Ok(conn) = db.get() {
            match conn.execute(
                "UPDATE personas SET core_profile = ?1, updated_at = ?2 \
                 WHERE id = ?3 AND (core_profile IS NULL OR core_profile = '')",
                rusqlite::params![core, chrono::Utc::now().to_rfc3339(), persona_id],
            ) {
                Ok(0) => tracing::info!(
                    persona_id = %persona_id,
                    "promote: core_profile already present — seed skipped (operator-owned)",
                ),
                Ok(_) => tracing::info!(
                    persona_id = %persona_id,
                    "promote: stamped persona core_profile (seed-if-absent)",
                ),
                Err(e) => tracing::warn!(
                    persona_id = %persona_id,
                    error = %e,
                    "promote: core_profile stamp failed (non-fatal)",
                ),
            }
        }
    }

    // C1 (Glyph side) — if any connector still needs setup, mark
    // setup_status='needs_credentials' so the dashboard surfaces a warning.
    // The IR's `has_credential` flag is the primary pre-filter (carried
    // through from the build conversation via `find_connectors_needing_
    // setup`); the connector-readiness resolver then verifies each flagged
    // connector against current state — a vault credential, a Dev Tools
    // project, or an Obsidian vault, depending on the connector's class.
    let runtime_missing = connectors_missing_setup(db, &connectors_needing_setup);
    if !runtime_missing.is_empty() {
        if let Ok(conn) = db.get() {
            let _ = conn.execute(
                "UPDATE personas SET setup_status = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![
                    "needs_credentials",
                    chrono::Utc::now().to_rfc3339(),
                    persona_id
                ],
            );
            tracing::info!(
                persona_id = %persona_id,
                missing_count = runtime_missing.len(),
                missing = ?runtime_missing,
                "promote: persona marked needs_credentials"
            );
        }
    }

    // Adoption-honesty (D1+D3) — write the structured `setup_detail`: the
    // typed connector blockers, the wired trigger types, and a
    // human-readable readiness preview. `setup_status` above stays the
    // coarse execute-gate; this is the detail the UI routes on.
    {
        let setup = promote_setup(&runtime_missing, &ir, &design_hygiene, &kp_surface_notes);
        match serde_json::to_string(&setup) {
            Ok(json) => {
                if let Ok(conn) = db.get() {
                    let _ = conn.execute(
                        "UPDATE personas SET setup_detail = ?1, updated_at = ?2 WHERE id = ?3",
                        rusqlite::params![json, chrono::Utc::now().to_rfc3339(), persona_id],
                    );
                }
            }
            Err(e) => {
                tracing::warn!(persona_id = %persona_id, error = %e, "promote: failed to serialize setup_detail")
            }
        }
    }

    // Post-transaction: best-effort scheduler updates
    update_trigger_schedules(db, &created_trigger_ids);

    // Translate any `adoption_questions[].maps_to == persona.parameters[KEY]`
    // declarations on the original design payload into a `PersonaParameter[]`
    // array on the persona row, with the user's questionnaire answers as
    // each parameter's `value`. The runtime substitution layer
    // (`engine/prompt/variables.rs`) then resolves `{{param.KEY}}`
    // placeholders to the live value, so users can re-tune without rebuilding.
    // Best-effort: a failure here logs and continues; the persona still works,
    // it just won't have tunable parameters surfaced.
    if let Ok(design_json) = serde_json::from_str::<serde_json::Value>(&design_result_str) {
        let answers_map: Option<std::collections::HashMap<String, String>> = session
            .adoption_answers
            .as_ref()
            .and_then(|raw| {
                serde_json::from_str::<crate::engine::adoption_answers::AdoptionAnswers>(raw).ok()
            })
            .map(|a| a.answers);
        let recipe_param_values =
            crate::engine::recipe_parameters::to_parameter_values(&recipe_capability_params);
        if let Err(e) = super::template_adopt::populate_persona_parameters_from_design(
            db,
            persona_id,
            &design_json,
            answers_map.as_ref(),
            &recipe_param_values,
        ) {
            tracing::warn!(
                persona_id = %persona_id,
                error = %e,
                "promote_build_draft: failed to populate persona.parameters (continuing)"
            );
        }
    }

    // C7 — auto-create smee_relays rows for every webhook trigger that
    // carried a `smee_channel_url` from the build prompt rule 24 flow.
    // Best-effort: a failure here doesn't unwind the promote (the webhook
    // trigger still works on `POST /webhook/<id>` directly; the user can
    // attach a smee binding manually via SmeeRelayTab if this fails).
    if memories_created > 0 {
        tracing::info!(
            persona_id = %persona_id,
            count = memories_created,
            "promote: seeded core memories from the build"
        );
    }

    let smee_relays_created = auto_create_smee_relays(db, persona_id, &ir);
    if smee_relays_created > 0 {
        tracing::info!(
            persona_id = %persona_id,
            count = smee_relays_created,
            "Auto-created smee_relays rows from webhook triggers"
        );
    }

    let result = serde_json::json!({
        "persona": { "id": persona_id },
        "triggers_created": triggers_created,
        "tools_created": tools_created,
        "subscriptions_created": subscriptions_created,
        "assertions_created": assertions_created,
        "memories_created": memories_created,
        "smee_relays_created": smee_relays_created,
        "connectors_needing_setup": connectors_needing_setup,
        // Design-pass hygiene counts, so the caller that logs this result
        // (`oneshot::run_promote_pass`, the CLI bridge, the bench) sees at a
        // glance that a build was repaired rather than clean. Detail lives in
        // `setup_detail.notes`.
        "design_hygiene_normalized": design_hygiene.normalized_count(),
        "design_hygiene_dropped": design_hygiene.dropped_count(),
    });
    Ok(CommittedPromote {
        result,
        smee_relays_created,
    })
}

// ============================================================================
// Promote preview — what promote will arm, repair and refuse, before the click
// ============================================================================

/// One trigger promote would write, and when a time-based one first fires.
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct TriggerFirePreview {
    /// Normalized trigger type (`schedule`, `polling`, `webhook`, `manual`, …).
    pub trigger_type: String,
    pub description: Option<String>,
    /// RFC 3339 first fire time for a time-based trigger; `None` for a trigger
    /// woken by an event, a webhook or a person. Jenkins-style `H` tokens are
    /// expanded with a zero seed here (the real seed is the trigger row id,
    /// which does not exist yet), so an `H` cron can land a few minutes apart.
    pub next_fire_at: Option<String>,
}

/// The read-only answer to "what happens if I promote this draft now".
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PromotePreview {
    /// False when promote would refuse the whole draft.
    pub promotable: bool,
    /// The refusal promote would raise, verbatim. `None` when promotable.
    pub refusal: Option<String>,
    /// The `PersonaSetup` promote would write to `setup_detail`: connector
    /// blockers, the readiness line, and the design-pass repair notes.
    pub setup: Option<super::connector_readiness::PersonaSetup>,
    /// Every trigger promote would write, in `ir.triggers` order.
    pub next_fires: Vec<TriggerFirePreview>,
}

impl PromotePreview {
    fn refused(err: &AppError) -> Self {
        let refusal = match err {
            AppError::Validation(msg) => msg.clone(),
            other => other.to_string(),
        };
        Self {
            promotable: false,
            refusal: Some(refusal),
            setup: None,
            next_fires: Vec::new(),
        }
    }
}

/// Run promote's read-only half and report what the write half would do.
/// Writes no row and emits no event: every step it calls is either
/// [`prepare_promote`] or a pure computation over its output.
pub(crate) async fn preview_promote(
    pool: &crate::db::DbPool,
    session_id: &str,
    persona_id: &str,
    excluded_use_case_ids: Vec<String>,
) -> PromotePreview {
    let prepared = match prepare_promote(pool, session_id, persona_id, excluded_use_case_ids).await
    {
        Ok(p) => p,
        Err(e) => return PromotePreview::refused(&e),
    };

    let now = chrono::Utc::now();
    let mut next_fires = Vec::with_capacity(prepared.ir.triggers.len());
    for t in &prepared.ir.triggers {
        let raw_type = t.trigger_type.as_deref().unwrap_or("manual");
        let trigger_type = trigger_repo::normalize_trigger_type(raw_type).to_string();
        let config_str = t
            .config
            .as_ref()
            .map(|v| serde_json::to_string(v).unwrap_or_default());
        let parsed =
            crate::db::models::TriggerConfig::from_raw(&trigger_type, config_str.as_deref());
        let next_fire_at = crate::engine::scheduler::compute_next_from_config(&parsed, now, 0);
        // The write door (`trigger_repo::create_in`) refuses a time-based
        // trigger it cannot arm, inside the promote transaction. Raise the
        // same refusal here, from the same validator, so the preview does not
        // call promotable a draft whose promote would roll back.
        let time_based = personas_core::models::TriggerKind::from_wire(&trigger_type)
            .is_some_and(|k| k.is_time_based());
        if time_based && next_fire_at.is_none() {
            if let Err(e) = crate::validation::contract::check(vec![
                crate::validation::trigger::unschedulable_error(
                    &trigger_type,
                    config_str.as_deref(),
                ),
            ]) {
                return PromotePreview::refused(&e);
            }
        }
        next_fires.push(TriggerFirePreview {
            trigger_type,
            description: t.description.clone(),
            next_fire_at,
        });
    }

    let runtime_missing = connectors_missing_setup(pool, &prepared.connectors_needing_setup);
    let setup = promote_setup(
        &runtime_missing,
        &prepared.ir,
        &prepared.design_hygiene,
        &prepared.kp_surface_notes,
    );
    PromotePreview {
        promotable: true,
        refusal: None,
        setup: Some(setup),
        next_fires,
    }
}

// ============================================================================
// C7 — Smee relay auto-binding from webhook triggers
// ============================================================================

/// Iterate `ir.triggers`, find webhook triggers carrying `smee_channel_url`,
/// and create matching `smee_relays` rows pointing at this persona.
///
/// Idempotent: when a relay for the same `(channel_url, persona_id)` already
/// exists we skip silently. When a relay for the same URL exists pointing
/// at a DIFFERENT persona, we log a warning and skip (do NOT repoint —
/// that's a user-managed concern).
///
/// Returns the count of relays actually created. Best-effort — individual
/// failures are logged but never bubble up to fail the promote.
/// The prompt teaches the build agent a comma list in dotted form
/// (`github.push,github.pull_request`); the relay engine reads `event_filter`
/// as a JSON array of its own event vocabulary (`github_push`, built from
/// `x-github-event`). Convert at the write, so the stored row is what the
/// Smee tab would have written. An already-JSON array is kept (tokens
/// normalised the same way). Blank input means "forward everything" (None).
fn smee_event_filter_to_json(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let tokens: Vec<String> = match serde_json::from_str::<Vec<String>>(raw) {
        Ok(v) => v,
        Err(_) => raw.split(',').map(str::to_string).collect(),
    };
    let tokens: Vec<String> = tokens
        .iter()
        .map(|t| t.trim().replace('.', "_"))
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    serde_json::to_string(&tokens).ok()
}

fn auto_create_smee_relays(
    pool: &crate::db::DbPool,
    persona_id: &str,
    ir: &crate::db::models::AgentIr,
) -> u32 {
    use crate::db::models::CreateSmeeRelayInput;
    use crate::db::repos::communication::smee_relays as smee_repo;

    let mut created = 0u32;

    for (idx, trigger) in ir.triggers.iter().enumerate() {
        if trigger.trigger_type.as_deref() != Some("webhook") {
            continue;
        }
        let Some(cfg) = trigger.config.as_ref() else {
            continue;
        };
        let Some(channel_url) = cfg
            .get("smee_channel_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        // Idempotency probe — direct query to keep this self-contained
        // without a new repo method. If we find an existing relay for the
        // same URL we skip; only matters for re-promote loops.
        let existing_persona_id: Option<Option<String>> = pool
            .get()
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT target_persona_id FROM smee_relays WHERE channel_url = ?1",
                    rusqlite::params![channel_url],
                    |row| row.get::<_, Option<String>>(0),
                )
                .ok()
                .map(Some)
            })
            .flatten();

        if let Some(existing) = existing_persona_id {
            match existing {
                Some(ref pid) if pid == persona_id => {
                    tracing::debug!(
                        persona_id = %persona_id,
                        channel_url = %channel_url,
                        "smee_relay already bound to this persona — skipping auto-create"
                    );
                }
                Some(other_pid) => {
                    tracing::warn!(
                        persona_id = %persona_id,
                        other_persona_id = %other_pid,
                        channel_url = %channel_url,
                        "smee_relay URL already bound to a different persona — refusing to repoint"
                    );
                }
                None => {
                    tracing::warn!(
                        persona_id = %persona_id,
                        channel_url = %channel_url,
                        "smee_relay URL exists with no persona binding — leaving for manual rebind"
                    );
                }
            }
            continue;
        }

        let event_filter = cfg
            .get("smee_event_filter")
            .and_then(|v| v.as_str())
            .and_then(smee_event_filter_to_json);

        let label = format!(
            "Build · trigger {}",
            trigger
                .description
                .as_deref()
                .map(|d| d.chars().take(48).collect::<String>())
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| format!("#{idx}"))
        );

        let input = CreateSmeeRelayInput {
            label,
            channel_url: channel_url.to_string(),
            event_filter,
            target_persona_id: Some(persona_id.to_string()),
            allowed_repos: None,
        };

        match smee_repo::create(pool, input) {
            Ok(_) => created += 1,
            Err(e) => tracing::warn!(
                persona_id = %persona_id,
                channel_url = %channel_url,
                error = %e,
                "auto_create_smee_relays: smee_repo::create failed — relay can be added later via SmeeRelayTab"
            ),
        }
    }

    created
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{AgentIr, AgentIrEvent};

    fn connector_named(name: &str) -> ConnectorDefinition {
        ConnectorDefinition {
            id: name.to_string(),
            name: name.to_string(),
            label: name.to_string(),
            icon_url: None,
            color: String::new(),
            category: String::new(),
            fields: "[]".into(),
            healthcheck_config: None,
            services: "[]".into(),
            events: "[]".into(),
            metadata: None,
            resources: None,
            is_builtin: true,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn infer_credential_type_refuses_ambiguous_substrings() {
        let cs: Vec<_> = [
            "resend",
            "sendgrid",
            "postgres",
            "posthog",
            "gmail",
            "slack",
            "slack_webhook",
            "google_drive",
            "onedrive",
            "pipedrive",
        ]
        .iter()
        .map(|n| connector_named(n))
        .collect();
        for ambiguous in ["send", "post", "drive"] {
            assert_eq!(infer_credential_type(ambiguous, &cs), None, "{ambiguous}");
        }
        // Exact wins even when other connectors contain the name.
        assert_eq!(
            infer_credential_type("slack", &cs).as_deref(),
            Some("slack")
        );
        // A unique partial match still binds.
        assert_eq!(
            infer_credential_type("gmail", &cs).as_deref(),
            Some("gmail")
        );
        assert_eq!(
            infer_credential_type("gmail_send", &cs).as_deref(),
            Some("gmail")
        );
    }

    fn uc_with_subs(id: &str, subs: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "id": id, "event_subscriptions": subs })
    }

    #[test]
    fn collect_emit_set_from_per_uc_subs() {
        let ir = AgentIr::default();
        let use_cases = UseCaseData {
            structured: vec![uc_with_subs(
                "uc-1",
                serde_json::json!([
                    {"event_type": "news.draft.captured", "direction": "emit"},
                    {"event_type": "external.thing.happened", "direction": "listen"},
                ]),
            )],
        };
        let emits = collect_persona_emit_event_types(&ir, &use_cases);
        assert!(emits.contains("news.draft.captured"));
        assert!(!emits.contains("external.thing.happened"));
    }

    #[test]
    fn collect_emit_set_from_persona_level_events() {
        let ir = AgentIr {
            events: vec![
                AgentIrEvent {
                    event_type: Some("a.b.published".into()),
                    direction: Some("emit".into()),
                    source_filter: None,
                },
                AgentIrEvent {
                    event_type: Some("c.d.received".into()),
                    direction: Some("listen".into()),
                    source_filter: None,
                },
            ],
            ..Default::default()
        };
        let use_cases = UseCaseData { structured: vec![] };
        let emits = collect_persona_emit_event_types(&ir, &use_cases);
        assert!(emits.contains("a.b.published"));
        assert!(!emits.contains("c.d.received"));
    }

    #[test]
    fn collect_emit_set_unions_persona_and_uc_sources() {
        let ir = AgentIr {
            events: vec![AgentIrEvent {
                event_type: Some("alpha.x.emitted".into()),
                direction: Some("emit".into()),
                source_filter: None,
            }],
            ..Default::default()
        };
        let use_cases = UseCaseData {
            structured: vec![uc_with_subs(
                "uc-1",
                serde_json::json!([{"event_type": "beta.y.emitted", "direction": "emit"}]),
            )],
        };
        let emits = collect_persona_emit_event_types(&ir, &use_cases);
        assert_eq!(emits.len(), 2);
        assert!(emits.contains("alpha.x.emitted"));
        assert!(emits.contains("beta.y.emitted"));
    }

    #[test]
    fn collect_emit_set_ignores_non_emit_directions() {
        let ir = AgentIr {
            events: vec![AgentIrEvent {
                event_type: Some("x.y.z".into()),
                direction: Some("subscribe".into()),
                source_filter: None,
            }],
            ..Default::default()
        };
        let use_cases = UseCaseData {
            structured: vec![uc_with_subs(
                "uc-1",
                serde_json::json!([{"event_type": "p.q.r"}]), // missing direction
            )],
        };
        let emits = collect_persona_emit_event_types(&ir, &use_cases);
        assert!(emits.is_empty());
    }

    // ----------------------------------------------------------------------
    // C7 — auto_create_smee_relays
    // ----------------------------------------------------------------------

    use crate::db::models::agent_ir::AgentIrTrigger;

    fn webhook_trigger(smee_url: Option<&str>, event_filter: Option<&str>) -> AgentIrTrigger {
        let mut config = serde_json::Map::new();
        config.insert("webhook_secret".into(), serde_json::json!("a".repeat(32)));
        if let Some(url) = smee_url {
            config.insert("smee_channel_url".into(), serde_json::json!(url));
        }
        if let Some(f) = event_filter {
            config.insert("smee_event_filter".into(), serde_json::json!(f));
        }
        AgentIrTrigger {
            trigger_type: Some("webhook".to_string()),
            config: Some(serde_json::Value::Object(config)),
            description: Some("github push handler".to_string()),
            use_case_id: Some("uc-1".to_string()),
        }
    }

    fn schedule_trigger() -> AgentIrTrigger {
        AgentIrTrigger {
            trigger_type: Some("schedule".to_string()),
            config: Some(serde_json::json!({"cron": "0 7 * * *"})),
            description: Some("daily".to_string()),
            use_case_id: Some("uc-2".to_string()),
        }
    }

    fn seed_test_persona(pool: &crate::db::DbPool, persona_id: &str) {
        let conn = pool.get().unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO personas (id, project_id, name, system_prompt, enabled, sensitive, headless, max_concurrent, timeout_ms, trust_level, created_at, updated_at)
             VALUES (?1, 'default', 'TestPersona', 'system', 0, 0, 0, 1, 60000, 'untrusted', ?2, ?2)",
            rusqlite::params![persona_id, now],
        ).unwrap();
    }

    #[test]
    fn auto_create_skips_when_no_webhook_triggers() {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_a");
        let ir = AgentIr {
            triggers: vec![schedule_trigger()],
            ..Default::default()
        };
        let count = auto_create_smee_relays(&pool, "p_a", &ir);
        assert_eq!(count, 0);
    }

    #[test]
    fn auto_create_skips_webhook_trigger_without_smee_url() {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_a");
        let ir = AgentIr {
            triggers: vec![webhook_trigger(None, None)],
            ..Default::default()
        };
        let count = auto_create_smee_relays(&pool, "p_a", &ir);
        assert_eq!(count, 0);
    }

    #[test]
    fn auto_create_creates_relay_for_webhook_trigger_with_smee_url() {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_a");
        let url = "https://smee.io/test-channel-1";
        let ir = AgentIr {
            triggers: vec![webhook_trigger(Some(url), Some("github.push"))],
            ..Default::default()
        };
        let count = auto_create_smee_relays(&pool, "p_a", &ir);
        assert_eq!(count, 1);

        // Confirm the row landed with the right shape
        let conn = pool.get().unwrap();
        let (target_persona_id, event_filter, label): (Option<String>, Option<String>, String) =
            conn.query_row(
                "SELECT target_persona_id, event_filter, label FROM smee_relays WHERE channel_url = ?1",
                rusqlite::params![url],
                |row| {
                    Ok((
                        row.get("target_persona_id")?,
                        row.get("event_filter")?,
                        row.get("label")?,
                    ))
                },
            ).unwrap();
        assert_eq!(target_persona_id.as_deref(), Some("p_a"));
        // JSON array in the relay engine's vocabulary, not the prompt's CSV.
        assert_eq!(event_filter.as_deref(), Some(r#"["github_push"]"#));
        assert!(label.starts_with("Build · trigger"));
    }

    #[test]
    fn smee_event_filter_is_a_json_array_in_relay_vocabulary() {
        assert_eq!(
            smee_event_filter_to_json("github.push, github.pull_request").as_deref(),
            Some(r#"["github_push","github_pull_request"]"#)
        );
        assert_eq!(
            smee_event_filter_to_json(r#"["github_push"]"#).as_deref(),
            Some(r#"["github_push"]"#)
        );
        assert_eq!(smee_event_filter_to_json("  ,, "), None);
        assert_eq!(smee_event_filter_to_json(""), None);
        // What the relay engine parses back out.
        let json = smee_event_filter_to_json("github.push").unwrap();
        let parsed: Vec<String> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, vec!["github_push".to_string()]);
    }

    #[test]
    fn auto_create_is_idempotent_for_same_persona_url_pair() {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_a");
        let url = "https://smee.io/idempotent-channel";
        let ir = AgentIr {
            triggers: vec![webhook_trigger(Some(url), None)],
            ..Default::default()
        };
        assert_eq!(auto_create_smee_relays(&pool, "p_a", &ir), 1);
        // Second invocation finds existing row → skip
        assert_eq!(auto_create_smee_relays(&pool, "p_a", &ir), 0);
    }

    #[test]
    fn auto_create_refuses_to_repoint_existing_url_to_different_persona() {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_a");
        seed_test_persona(&pool, "p_b");
        let url = "https://smee.io/shared-channel";
        let ir_a = AgentIr {
            triggers: vec![webhook_trigger(Some(url), None)],
            ..Default::default()
        };
        assert_eq!(auto_create_smee_relays(&pool, "p_a", &ir_a), 1);

        // p_b tries to claim the same URL — must skip silently
        let ir_b = AgentIr {
            triggers: vec![webhook_trigger(Some(url), None)],
            ..Default::default()
        };
        assert_eq!(auto_create_smee_relays(&pool, "p_b", &ir_b), 0);

        // Original binding to p_a is preserved
        let conn = pool.get().unwrap();
        let target: Option<String> = conn
            .query_row(
                "SELECT target_persona_id FROM smee_relays WHERE channel_url = ?1",
                rusqlite::params![url],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(target.as_deref(), Some("p_a"));
    }

    #[test]
    fn auto_create_handles_mixed_trigger_types() {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_mix");
        let ir = AgentIr {
            triggers: vec![
                schedule_trigger(),
                webhook_trigger(Some("https://smee.io/mix-1"), None),
                webhook_trigger(None, None), // webhook but no smee URL
                webhook_trigger(Some("https://smee.io/mix-2"), Some("a,b")),
            ],
            ..Default::default()
        };
        let count = auto_create_smee_relays(&pool, "p_mix", &ir);
        assert_eq!(count, 2);
    }

    #[test]
    fn auto_create_skips_blank_smee_url() {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_a");
        let ir = AgentIr {
            triggers: vec![webhook_trigger(Some("   "), None)],
            ..Default::default()
        };
        assert_eq!(auto_create_smee_relays(&pool, "p_a", &ir), 0);
    }

    // ----------------------------------------------------------------------
    // One trigger write door: promote goes through `trigger_repo::create_in`
    // ----------------------------------------------------------------------

    #[test]
    fn create_triggers_in_tx_pairs_a_schedule_with_its_auto_listener() -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_sched");
        let ir = AgentIr {
            triggers: vec![schedule_trigger()],
            ..Default::default()
        };
        let (created, ids) = {
            let mut conn = pool.get()?;
            let tx = conn.transaction().unwrap();
            let out =
                create_triggers_in_tx(&tx, "p_sched", &ir, &[], &std::collections::HashSet::new())
                    .unwrap();
            tx.commit().unwrap();
            out
        };
        assert_eq!(created, 1, "the auto-listener is not a requested trigger");
        let schedule_id = &ids[0];
        let conn = pool.get()?;
        let listener_cfgs: Vec<String> = conn
            .prepare(
                "SELECT config FROM persona_triggers
                 WHERE persona_id = 'p_sched' AND trigger_type = 'event_listener'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            listener_cfgs.len(),
            1,
            "a promoted schedule must not wait for the hourly backfill to be heard"
        );
        let cfg: serde_json::Value = serde_json::from_str(&listener_cfgs[0]).unwrap();
        assert_eq!(
            cfg["_auto_for_trigger"].as_str(),
            Some(schedule_id.as_str())
        );
        Ok(())
    }

    #[test]
    fn event_subscriptions_honour_per_uc_direction() -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_dir");
        // Parsed from JSON, as the build LLM's output is: the production
        // builder must carry `direction`, not a hand-built `use_cases` value.
        let ir: AgentIr = serde_json::from_value(serde_json::json!({
            "use_cases": [{
                "id": "uc_dir",
                "title": "Directional",
                "event_subscriptions": [
                    {"event_type": "x.y.done", "direction": "emit"},
                    {"event_type": "a.b.c", "direction": "listen"}
                ]
            }]
        }))
        .unwrap();
        let use_cases = build_structured_use_cases(&ir);
        let persona_emits = collect_persona_emit_event_types(&ir, &use_cases);
        assert!(
            persona_emits.contains("x.y.done"),
            "per-UC emit is seen: {persona_emits:?}"
        );
        let now = chrono::Utc::now().to_rfc3339();
        {
            let mut conn = pool.get()?;
            let tx = conn.transaction().unwrap();
            create_event_subscriptions_in_tx(&tx, "p_dir", &ir, &use_cases, &persona_emits, &now)
                .unwrap();
            tx.commit().unwrap();
        }
        let conn = pool.get()?;
        let rows: Vec<(String, Option<String>)> = conn
            .prepare(
                "SELECT event_type, source_filter FROM persona_event_subscriptions
                 WHERE persona_id = 'p_dir'",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![("a.b.c".to_string(), Some("*".to_string()))],
            "an emit must not become a listen on the persona's own output"
        );
        Ok(())
    }

    // ----------------------------------------------------------------------
    // Promote preview: read-only, and refuses exactly what promote refuses
    // ----------------------------------------------------------------------

    fn seed_test_complete_session(
        pool: &crate::db::DbPool,
        session_id: &str,
        persona_id: &str,
        agent_ir: &serde_json::Value,
    ) -> Result<(), AppError> {
        let conn = pool.get()?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO build_sessions (id, persona_id, phase, resolved_cells, intent, agent_ir, created_at, updated_at)
             VALUES (?1, ?2, 'test_complete', '{}', 'preview test', ?3, ?4, ?4)",
            rusqlite::params![session_id, persona_id, agent_ir.to_string(), now],
        )?;
        Ok(())
    }

    /// One-column read for the preview assertions.
    fn read_one<T: rusqlite::types::FromSql>(
        pool: &crate::db::DbPool,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<T, AppError> {
        let conn = pool.get()?;
        Ok(conn.query_row(sql, params, |r| r.get(0))?)
    }

    fn count_for_persona(
        pool: &crate::db::DbPool,
        table: &str,
        persona_id: &str,
    ) -> Result<i64, AppError> {
        read_one(
            pool,
            &format!("SELECT COUNT(*) FROM {table} WHERE persona_id = ?1"),
            rusqlite::params![persona_id],
        )
    }

    fn session_phase(pool: &crate::db::DbPool, session_id: &str) -> Result<String, AppError> {
        read_one(
            pool,
            "SELECT phase FROM build_sessions WHERE id = ?1",
            rusqlite::params![session_id],
        )
    }

    /// A tested draft: capabilities with one trigger each, and a `gmail`
    /// connector the build flagged as having no credential.
    fn draft_ir(triggers: serde_json::Value, use_case_ids: &[&str]) -> serde_json::Value {
        let use_cases: Vec<serde_json::Value> = use_case_ids
            .iter()
            .map(|id| serde_json::json!({ "id": id, "title": format!("Capability {id}") }))
            .collect();
        serde_json::json!({
            "name": "Mail digest",
            "system_prompt": "You summarise the inbox.",
            "use_cases": use_cases,
            "triggers": triggers,
            "required_connectors": [{ "name": "gmail", "has_credential": false }]
        })
    }

    fn daily_schedule(description: &str) -> serde_json::Value {
        serde_json::json!({
            "trigger_type": "schedule",
            "config": { "cron": "0 9 * * *" },
            "description": description
        })
    }

    #[tokio::test]
    async fn preview_promote_reports_arm_time_and_blockers_and_writes_nothing(
    ) -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_prev");
        let ir = draft_ir(serde_json::json!([daily_schedule("daily")]), &["uc_a"]);
        seed_test_complete_session(&pool, "s_prev", "p_prev", &ir)?;

        let preview = preview_promote(&pool, "s_prev", "p_prev", vec![]).await;

        assert!(preview.promotable, "refusal: {:?}", preview.refusal);
        assert_eq!(preview.next_fires.len(), 1);
        assert_eq!(preview.next_fires[0].trigger_type, "schedule");
        assert!(preview.next_fires[0].next_fire_at.is_some());
        let setup = preview
            .setup
            .expect("a promotable preview carries the setup");
        assert_eq!(setup.blockers.len(), 1);
        assert_eq!(setup.blockers[0].connector, "gmail");

        // Read-only: nothing promote writes exists after a preview.
        assert_eq!(count_for_persona(&pool, "persona_triggers", "p_prev")?, 0);
        assert_eq!(
            count_for_persona(&pool, "persona_responsibilities", "p_prev")?,
            0
        );
        assert_eq!(session_phase(&pool, "s_prev")?, "test_complete");
        let setup_detail: Option<String> = read_one(
            &pool,
            "SELECT setup_detail FROM personas WHERE id = 'p_prev'",
            [],
        )?;
        assert_eq!(setup_detail, None);
        Ok(())
    }

    #[tokio::test]
    async fn preview_promote_refuses_what_promote_refuses() -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_ssrf");
        let ir = draft_ir(
            serde_json::json!([{
                "trigger_type": "polling",
                "config": { "url": "http://169.254.169.254/latest", "interval_seconds": 300 },
                "description": "metadata poll"
            }]),
            &["uc_a"],
        );
        seed_test_complete_session(&pool, "s_ssrf", "p_ssrf", &ir)?;

        let preview = preview_promote(&pool, "s_ssrf", "p_ssrf", vec![]).await;
        assert!(!preview.promotable);
        let refusal = preview.refusal.clone().unwrap_or_default();
        assert!(
            refusal.contains("Polling URL blocked"),
            "refusal: {refusal}"
        );
        assert!(preview.setup.is_none());

        // The same input through the real promote seam fails with the same text.
        let promote_err = match prepare_promote(&pool, "s_ssrf", "p_ssrf", vec![]).await {
            Ok(prepared) => commit_promote(&pool, "s_ssrf", "p_ssrf", prepared)
                .err()
                .expect("promote must refuse an SSRF polling URL"),
            Err(e) => e,
        };
        assert_eq!(
            PromotePreview::refused(&promote_err).refusal,
            preview.refusal
        );
        assert_eq!(count_for_persona(&pool, "persona_triggers", "p_ssrf")?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn preview_promote_honours_capability_exclusions() -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_excl");
        let ir = draft_ir(
            serde_json::json!([daily_schedule("a daily"), daily_schedule("b daily")]),
            &["uc_a", "uc_b"],
        );
        seed_test_complete_session(&pool, "s_excl", "p_excl", &ir)?;

        let all = preview_promote(&pool, "s_excl", "p_excl", vec![]).await;
        assert_eq!(all.next_fires.len(), 2);
        let kept = preview_promote(&pool, "s_excl", "p_excl", vec!["uc_b".to_string()]).await;
        assert!(kept.promotable, "refusal: {:?}", kept.refusal);
        assert_eq!(kept.next_fires.len(), 1);
        assert_eq!(kept.next_fires[0].description.as_deref(), Some("a daily"));
        Ok(())
    }

    // ── core-memories-land: the build's resolved memories reach the agent ──

    fn memory_rows(
        pool: &crate::db::DbPool,
        persona_id: &str,
    ) -> Result<Vec<(String, String)>, AppError> {
        let conn = pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT title, content FROM persona_memories WHERE persona_id = ?1 ORDER BY title",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![persona_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    #[tokio::test]
    async fn promote_seeds_core_memories_once_and_skips_bad_entries() -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_mem");
        let mut ir = draft_ir(serde_json::json!([daily_schedule("daily")]), &["uc_a"]);
        ir["persona"] = serde_json::json!({
            "mission": "Summarise the inbox",
            "core_memories": [
                { "title": "Owner", "content": "The inbox belongs to <b>Dana</b>." },
                { "title": "Digest time", "content": "Dana reads the digest at 9am." },
                { "title": "", "content": "no title" },
                { "title": "No content", "content": "   " },
            ]
        });
        seed_test_complete_session(&pool, "s_mem1", "p_mem", &ir)?;

        let prepared = prepare_promote(&pool, "s_mem1", "p_mem", vec![]).await?;
        let committed = commit_promote(&pool, "s_mem1", "p_mem", prepared)?;
        assert_eq!(committed.result["memories_created"], 2);
        assert_eq!(
            memory_rows(&pool, "p_mem")?,
            vec![
                (
                    "Digest time".to_string(),
                    "Dana reads the digest at 9am.".to_string()
                ),
                (
                    "Owner".to_string(),
                    "The inbox belongs to Dana.".to_string()
                ),
            ],
            "both valid entries land, HTML stripped; the empty ones are skipped"
        );

        // A rebuild of the same persona promotes the same memories again.
        seed_test_complete_session(&pool, "s_mem2", "p_mem", &ir)?;
        let prepared = prepare_promote(&pool, "s_mem2", "p_mem", vec![]).await?;
        let committed = commit_promote(&pool, "s_mem2", "p_mem", prepared)?;
        assert_eq!(committed.result["memories_created"], 0);
        assert_eq!(count_for_persona(&pool, "persona_memories", "p_mem")?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn promote_caps_core_memories() -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_memcap");
        let mut ir = draft_ir(serde_json::json!([daily_schedule("daily")]), &["uc_a"]);
        let many: Vec<serde_json::Value> = (0..20)
            .map(|i| serde_json::json!({ "title": format!("Fact {i:02}"), "content": format!("distinct content {i}") }))
            .collect();
        ir["persona"] = serde_json::json!({ "core_memories": many });
        seed_test_complete_session(&pool, "s_memcap", "p_memcap", &ir)?;

        let prepared = prepare_promote(&pool, "s_memcap", "p_memcap", vec![]).await?;
        commit_promote(&pool, "s_memcap", "p_memcap", prepared)?;
        assert_eq!(
            count_for_persona(&pool, "persona_memories", "p_memcap")?,
            MAX_CORE_MEMORIES as i64
        );
        Ok(())
    }

    /// Guard: the promote write half, fed by the same `prepare_promote`, still
    /// arms the trigger and writes the same `setup_detail` the preview showed.
    #[tokio::test]
    async fn preview_promote_guard_promote_arms_and_writes_the_previewed_setup(
    ) -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        seed_test_persona(&pool, "p_guard");
        let ir = draft_ir(serde_json::json!([daily_schedule("daily")]), &["uc_a"]);
        seed_test_complete_session(&pool, "s_guard", "p_guard", &ir)?;

        let preview = preview_promote(&pool, "s_guard", "p_guard", vec![]).await;
        let prepared = prepare_promote(&pool, "s_guard", "p_guard", vec![])
            .await
            .expect("prepare");
        let committed = commit_promote(&pool, "s_guard", "p_guard", prepared).expect("commit");
        assert_eq!(committed.result["triggers_created"], 1);

        let next_at: Option<String> = read_one(
            &pool,
            "SELECT next_trigger_at FROM persona_triggers
             WHERE persona_id = 'p_guard' AND trigger_type = 'schedule'",
            [],
        )?;
        assert!(next_at.is_some(), "the promoted schedule is armed");
        let setup_status: String = read_one(
            &pool,
            "SELECT setup_status FROM personas WHERE id = 'p_guard'",
            [],
        )?;
        let setup_detail: Option<String> = read_one(
            &pool,
            "SELECT setup_detail FROM personas WHERE id = 'p_guard'",
            [],
        )?;
        assert_eq!(setup_status, "needs_credentials");
        let written: serde_json::Value =
            serde_json::from_str(&setup_detail.expect("setup_detail written")).unwrap();
        let previewed = serde_json::to_value(preview.setup.expect("preview setup")).unwrap();
        assert_eq!(written, previewed, "promote wrote what the preview showed");
        assert_eq!(session_phase(&pool, "s_guard")?, "promoted");
        Ok(())
    }

    // ----------------------------------------------------------------------
    // kp requirement-driven hire: requirements survive promote's design_context
    // rebuild, and every constraint reaches the promoted prompt
    // ----------------------------------------------------------------------

    fn kp_hired_draft(
        pool: &crate::db::DbPool,
        persona_id: &str,
        requirements: Option<serde_json::Value>,
    ) -> Result<(), AppError> {
        seed_test_persona(pool, persona_id);
        let mut link = serde_json::json!({
            "jobId": "gig-1",
            "jobTitle": "Landing page fix",
            "baseUrl": "http://127.0.0.1:1",
            "reportToken": "tok",
            "requestedConnectors": ["research"],
            "runsCommands": false
        });
        if let Some(r) = requirements {
            link["requirements"] = r;
        }
        pool.get()?.execute(
            "UPDATE personas SET design_context = ?1, lifecycle = 'draft' WHERE id = ?2",
            rusqlite::params![
                serde_json::json!({ "kpLink": link }).to_string(),
                persona_id
            ],
        )?;
        Ok(())
    }

    /// What the design pass produced: its own structured prompt, a commit step
    /// nobody asked for, and only one of the two constraints in its own words.
    fn kp_designed_ir() -> serde_json::Value {
        serde_json::json!({
            "name": "Web Gig Specialist",
            "system_prompt": "You deliver web gigs.",
            "structured_prompt": {
                "identity": "You are a freelance web specialist.",
                "instructions": "Answer the brief. Commit each green cycle to GitHub. Disclose AI assistance in what goes out.",
                "errorHandling": "Write the blocker to NOTES.md."
            },
            "use_cases": [{ "id": "uc_deliver", "title": "Deliver the gig" }],
            "triggers": []
        })
    }

    fn kp_requirements() -> serde_json::Value {
        serde_json::json!({
            "kind": "kp.agent-requirements.v1",
            "role": "Freelance specialist - web development",
            "constraints": [
                "Never send, submit, post, bid, message or contact anyone; the operator sends.",
                "Disclose AI assistance in what goes out."
            ],
            "futureKey": { "kept": true }
        })
    }

    #[tokio::test]
    async fn promote_reinjects_kp_requirements_and_pins_every_constraint() -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        kp_hired_draft(&pool, "p_kpr", Some(kp_requirements()))?;
        seed_test_complete_session(&pool, "s_kpr", "p_kpr", &kp_designed_ir())?;

        let prepared = prepare_promote(&pool, "s_kpr", "p_kpr", vec![]).await?;
        commit_promote(&pool, "s_kpr", "p_kpr", prepared)?;

        let persona = persona_repo::get_by_id(&pool, "p_kpr")?;
        // design_context was REBUILT from the IR — the link and its
        // requirements (unknown keys included) were re-injected whole.
        let link = persona
            .parsed_design_context()
            .kp_link
            .expect("kpLink re-injected");
        assert_eq!(link.requirements, Some(kp_requirements()));
        assert!(
            persona
                .design_context
                .as_deref()
                .is_some_and(|dc| dc.contains("\"builderMeta\"")),
            "the rebuild really happened (builderMeta comes from build_design_json)"
        );

        // Every constraint is in the promoted instructions, verbatim, ahead of
        // the design's own text.
        let sp: serde_json::Value = serde_json::from_str(
            persona
                .structured_prompt
                .as_deref()
                .expect("structured prompt"),
        )
        .unwrap();
        let instructions = sp["instructions"].as_str().unwrap();
        assert!(
            instructions.starts_with(personas_engine::kp_requirements::CONSTRAINTS_BLOCK_HEADING)
        );
        for c in kp_requirements()["constraints"].as_array().unwrap() {
            assert!(
                instructions.contains(&format!("- {}", c.as_str().unwrap())),
                "constraint missing from instructions: {c}"
            );
        }
        assert!(instructions.contains("Answer the brief."));

        // …and the omission is on the record the operator reads.
        let setup_detail: Option<String> = read_one(
            &pool,
            "SELECT setup_detail FROM personas WHERE id = 'p_kpr'",
            [],
        )?;
        let setup: serde_json::Value =
            serde_json::from_str(&setup_detail.expect("setup_detail")).unwrap();
        let notes: Vec<String> = setup["notes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n.as_str().map(str::to_string))
            .collect();
        assert!(
            notes.iter().any(|n| n.contains("1 of 2 constraint(s)")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("the design omitted") && n.contains("Never send, submit")),
            "{notes:?}"
        );
        Ok(())
    }

    /// A kp hire that sent no requirements promotes exactly as before: the
    /// design's prompt is untouched and the link carries no requirements key.
    #[tokio::test]
    async fn promote_of_a_kp_hire_without_requirements_is_unchanged() -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        kp_hired_draft(&pool, "p_kpn", None)?;
        seed_test_complete_session(&pool, "s_kpn", "p_kpn", &kp_designed_ir())?;

        let prepared = prepare_promote(&pool, "s_kpn", "p_kpn", vec![]).await?;
        commit_promote(&pool, "s_kpn", "p_kpn", prepared)?;

        let persona = persona_repo::get_by_id(&pool, "p_kpn")?;
        let sp: serde_json::Value =
            serde_json::from_str(persona.structured_prompt.as_deref().unwrap()).unwrap();
        assert_eq!(
            sp,
            kp_designed_ir()["structured_prompt"],
            "no requirements ⇒ the design's structured prompt is promoted verbatim"
        );
        let dc = persona.design_context.unwrap_or_default();
        assert!(dc.contains("\"kpLink\""), "{dc}");
        assert!(!dc.contains("requirements"), "{dc}");
        Ok(())
    }

    /// A kp gig persona (bridge doc §10.14) was created with the model kp
    /// asked for and a home project. Promote rebuilds design_context from the
    /// IR and seeds a solo use case's model — neither may undo the hire.
    #[tokio::test]
    async fn promote_keeps_a_kp_gig_personas_requested_model_and_home_project(
    ) -> Result<(), AppError> {
        let pool = crate::db::init_test_db().unwrap();
        use personas_core::model_ids::{OPUS_5_5, SONNET_CURRENT};
        let requested = serde_json::json!({"model": OPUS_5_5, "effort": "high"}).to_string();
        let requested = requested.as_str();
        // The design recommends another model for its only use case.
        let mut ir = kp_designed_ir();
        ir["use_cases"] = serde_json::json!([{
            "id": "uc_deliver",
            "title": "Deliver the gig",
            "model_override": SONNET_CURRENT
        }]);

        kp_hired_draft(&pool, "p_kpg", None)?;
        let dc: String = read_one(
            &pool,
            "SELECT design_context FROM personas WHERE id = 'p_kpg'",
            [],
        )?;
        let mut dc: serde_json::Value = serde_json::from_str(&dc).unwrap();
        dc["homeProjectId"] = serde_json::json!("proj-gig-1");
        pool.get()?.execute(
            "UPDATE personas SET model_profile = ?1, design_context = ?2 WHERE id = 'p_kpg'",
            rusqlite::params![requested, dc.to_string()],
        )?;
        seed_test_complete_session(&pool, "s_kpg", "p_kpg", &ir)?;
        let prepared = prepare_promote(&pool, "s_kpg", "p_kpg", vec![]).await?;
        commit_promote(&pool, "s_kpg", "p_kpg", prepared)?;

        let persona = persona_repo::get_by_id(&pool, "p_kpg")?;
        assert_eq!(persona.model_profile.as_deref(), Some(requested));
        let parsed = persona.parsed_design_context();
        assert_eq!(parsed.home_project_id.as_deref(), Some("proj-gig-1"));
        assert!(parsed.kp_link.is_some());

        // Control: the same IR on a kp hire that named no model DOES seed the
        // design's model, so the assertion above is the pin, not a no-op.
        kp_hired_draft(&pool, "p_kpg2", None)?;
        seed_test_complete_session(&pool, "s_kpg2", "p_kpg2", &ir)?;
        let prepared = prepare_promote(&pool, "s_kpg2", "p_kpg2", vec![]).await?;
        commit_promote(&pool, "s_kpg2", "p_kpg2", prepared)?;
        let control = persona_repo::get_by_id(&pool, "p_kpg2")?;
        assert!(
            control
                .model_profile
                .as_deref()
                .is_some_and(|m| m.contains(SONNET_CURRENT)),
            "{:?}",
            control.model_profile
        );
        assert_eq!(control.parsed_design_context().home_project_id, None);
        Ok(())
    }

    #[test]
    fn only_a_kp_hire_with_a_model_keeps_it_at_promote() {
        let kp =
            r#"{"kpLink":{"jobId":"j","jobTitle":"t","baseUrl":"http://x","reportToken":"r"}}"#;
        assert!(kp_requested_model_is_pinned(
            Some(r#"{"model":"m"}"#),
            Some(kp)
        ));
        assert!(!kp_requested_model_is_pinned(None, Some(kp)));
        assert!(!kp_requested_model_is_pinned(Some("  "), Some(kp)));
        assert!(!kp_requested_model_is_pinned(
            Some(r#"{"model":"m"}"#),
            Some("{}")
        ));
        assert!(!kp_requested_model_is_pinned(
            Some(r#"{"model":"m"}"#),
            None
        ));
    }
}
// touch 1777378957

#[cfg(test)]
mod workflow_import_size_tests {
    use super::*;
    use crate::commands::design::n8n_limits::{
        MAX_TRANSFORM_PAYLOAD_BYTES, MAX_WORKFLOW_JSON_BYTES,
    };

    #[test]
    fn oversize_workflow_json_is_rejected() {
        let wf = "x".repeat(MAX_WORKFLOW_JSON_BYTES + 1);
        assert!(matches!(
            validate_workflow_import_sizes(Some(&wf), Some("{}")),
            Err(AppError::Validation(_))
        ));
    }

    #[test]
    fn oversize_parser_result_is_rejected() {
        let parser = "x".repeat(MAX_TRANSFORM_PAYLOAD_BYTES + 1);
        assert!(matches!(
            validate_workflow_import_sizes(Some("{}"), Some(&parser)),
            Err(AppError::Validation(_))
        ));
    }

    #[test]
    fn in_bounds_or_absent_import_is_admitted() {
        assert!(validate_workflow_import_sizes(None, None).is_ok());
        assert!(validate_workflow_import_sizes(Some("{}"), Some("{}")).is_ok());
    }
}
