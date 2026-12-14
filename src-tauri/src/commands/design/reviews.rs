use std::panic::AssertUnwindSafe;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::utils::extract_panic_message;
use futures_util::FutureExt;
use serde::Serialize;
use serde_json::json;
use tauri::{Emitter, State};
use tokio::io::AsyncBufReadExt;

use crate::db::models::{
    CategoryWithCount, ConnectorWithCount, CreateChannelMessageInput, CreateDesignReviewInput,
    CreatePersonaEventInput, CreateReviewMessageInput, ImportDesignReviewInput, LearnedMemoryRef,
    ManualReviewCounts, ManualReviewPage, PersonaDesignReview, PersonaManualReview, ReviewMessage,
};
use crate::db::repos::communication::{
    events as event_repo, manual_reviews as manual_repo, reviews as repo,
};
use crate::db::repos::core::personas as persona_repo;
use crate::db::repos::resources::{connectors as connector_repo, tools as tool_repo};
use crate::engine::design;
use crate::engine::event_registry::{emit_event_bus, event_name};
use crate::engine::inflight_guard::InflightGuard;
use crate::error::AppError;
use crate::ipc_auth::{require_auth, require_auth_sync};
use crate::AppState;
use std::sync::LazyLock;

use super::analysis::extract_display_text;

/// Call class of the design-review turns (batch test-case generation and the
/// single-review rebuild). Model and effort come from the class table
/// (`personas_core::model_class`). Until 2026-10-08 these spawns passed no
/// `--model` and rode the CLI account default.
const REVIEW_CLASS: personas_core::model_class::CallClass =
    personas_core::model_class::CallClass::Verdict;

/// Single-flight per design review for rebuilds. The tracking job id is unique
/// per invocation (so each rebuild's snapshot/status stream is independent),
/// which means it can no longer double as the dedup key — this guard keyed by
/// review id is what actually prevents a concurrent rebuild from spawning a
/// second paid CLI run that races the first on the same review row.
static REBUILD_INFLIGHT: LazyLock<InflightGuard> = LazyLock::new(InflightGuard::new);

// -- Event payloads ----------------------------------------------

#[derive(Clone, Serialize)]
struct DesignReviewStatusEvent {
    run_id: String,
    test_case_index: usize,
    total: usize,
    status: String,
    test_case_name: String,
    error_message: Option<String>,
    elapsed_ms: Option<u64>,
}

#[derive(Clone, Serialize)]
struct DesignReviewOutputEvent {
    run_id: String,
    test_case_index: usize,
    line: String,
}

// -- Commands ----------------------------------------------------

#[tauri::command]
pub fn list_design_reviews(
    state: State<'_, Arc<AppState>>,
    test_run_id: Option<String>,
    limit: Option<i64>,
) -> Result<Vec<PersonaDesignReview>, AppError> {
    require_auth_sync(&state)?;
    repo::get_reviews(&state.db, test_run_id.as_deref(), limit)
}

/// How many design reviews exist — the TRUE row count, not the length of a
/// page.
///
/// `list_design_reviews` defaults to `LIMIT 50` when the caller passes no
/// limit, so any UI that used `reviews.length` as a total silently displayed
/// "50" for a catalog of 124+ seeded templates plus team presets. A count is
/// the right instrument for a count: one indexed aggregate instead of paging
/// the whole table into the webview to measure it.
///
/// `test_run_id` mirrors `list_design_reviews` so the two always agree about
/// which population is being described.
#[tauri::command]
pub fn count_design_reviews(
    state: State<'_, Arc<AppState>>,
    test_run_id: Option<String>,
) -> Result<i64, AppError> {
    require_auth_sync(&state)?;
    let conn = state.db.get()?;
    let count = match test_run_id.as_deref() {
        Some(run_id) => conn.query_row(
            "SELECT COUNT(*) FROM persona_design_reviews WHERE test_run_id = ?1",
            [run_id],
            |row| row.get::<_, i64>(0),
        )?,
        None => conn.query_row("SELECT COUNT(*) FROM persona_design_reviews", [], |row| {
            row.get::<_, i64>(0)
        })?,
    };
    Ok(count)
}

#[tauri::command]
pub fn get_design_review(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<PersonaDesignReview, AppError> {
    require_auth_sync(&state)?;
    repo::get_review_by_id(&state.db, &id)
}

#[tauri::command]
pub fn delete_design_review(state: State<'_, Arc<AppState>>, id: String) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    repo::delete_review(&state.db, &id)
}

/// Remove seed templates whose IDs are no longer in the catalog.
///
/// Called during frontend seed sync to clean up templates that were renamed
/// or deleted from `scripts/templates/`.
#[tauri::command]
pub fn delete_stale_seed_templates(
    state: State<'_, Arc<AppState>>,
    seed_run_id: String,
    active_ids: Vec<String>,
) -> Result<usize, AppError> {
    require_auth_sync(&state)?;
    repo::delete_stale_seed_templates(&state.db, &seed_run_id, &active_ids)
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub fn list_design_reviews_paginated(
    state: State<'_, Arc<AppState>>,
    search: Option<String>,
    connector_filter: Option<Vec<String>>,
    category_filter: Option<Vec<String>>,
    sort_by: Option<String>,
    sort_dir: Option<String>,
    page: Option<i64>,
    per_page: Option<i64>,
    coverage_filter: Option<String>,
    coverage_service_types: Option<Vec<String>>,
) -> Result<serde_json::Value, AppError> {
    require_auth_sync(&state)?;
    let result = repo::get_reviews_paginated(
        &state.db,
        search.as_deref(),
        connector_filter.as_deref(),
        category_filter.as_deref(),
        sort_by.as_deref(),
        sort_dir.as_deref(),
        page.unwrap_or(0),
        per_page.unwrap_or(10),
        coverage_filter.as_deref(),
        coverage_service_types.as_deref(),
    )?;
    Ok(serde_json::json!({
        "items": result.items,
        "total": result.total,
    }))
}

#[tauri::command]
pub fn list_review_connectors(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<ConnectorWithCount>, AppError> {
    require_auth_sync(&state)?;
    repo::get_distinct_connectors(&state.db)
}

#[tauri::command]
pub fn list_review_categories(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<CategoryWithCount>, AppError> {
    require_auth_sync(&state)?;
    repo::get_distinct_categories(&state.db)
}

#[tauri::command]
pub fn get_trending_templates(
    state: State<'_, Arc<AppState>>,
    limit: Option<i64>,
) -> Result<Vec<PersonaDesignReview>, AppError> {
    require_auth_sync(&state)?;
    repo::get_trending_templates(&state.db, limit.unwrap_or(10))
}

#[tauri::command]
pub async fn cleanup_duplicate_reviews(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, AppError> {
    require_auth_sync(&state)?;
    let state = state.inner().clone();
    crate::commands::blocking::run_blocking("cleanup_duplicate_reviews", move || {
        cleanup_duplicate_reviews_blocking(&state)
    })
    .await
}

fn cleanup_duplicate_reviews_blocking(
    state: &Arc<AppState>,
) -> Result<serde_json::Value, AppError> {
    let deleted = repo::cleanup_duplicate_reviews(&state.db)?;
    Ok(serde_json::json!({ "deleted": deleted }))
}

#[tauri::command]
pub async fn start_design_review_run(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    persona_id: String,
    test_cases: Vec<serde_json::Value>,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;
    let persona = persona_repo::get_by_id(&state.db, &persona_id)?;
    let tools = tool_repo::get_all_definitions(&state.db)?;
    let connectors = connector_repo::get_all(&state.db)?;

    let run_id = uuid::Uuid::new_v4().to_string();
    let total = test_cases.len();

    let pool = state.db.clone();
    let run_id_clone = run_id.clone();
    let tool_names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    let connector_names: Vec<String> = connectors.iter().map(|c| c.name.clone()).collect();

    // Register cancellation flag in process registry.
    // The guard ensures unregister_run is called even if the task panics.
    let (cancel_flag, run_guard) = state
        .process_registry
        .register_run_guarded("review", &run_id);
    let registry = state.process_registry.clone();

    let app_for_panic = app.clone();
    let run_id_for_panic = run_id_clone.clone();

    tokio::spawn(async move {
        let _guard = run_guard;
        let work = AssertUnwindSafe(async move {
        // Track per-item failures (CLI error, JSON-extraction miss, or DB-write
        // failure) so the run-completion event reflects reality. Without this
        // the run always emitted "completed" with no error even when every
        // item failed — run-level success theater that hid a fully-broken run.
        let mut failed_count: usize = 0;
        for (i, test_case) in test_cases.iter().enumerate() {
            // Check cancellation
            if cancel_flag.load(Ordering::Relaxed) {
                let _ = app.emit(
                    event_name::DESIGN_REVIEW_STATUS,
                    DesignReviewStatusEvent {
                        run_id: run_id_clone.clone(),
                        test_case_index: i,
                        total,
                        status: "cancelled".into(),
                        test_case_name: String::new(),
                        error_message: None,
                        elapsed_ms: None,
                    },
                );
                break;
            }

            let test_case_id = test_case
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let test_case_name = test_case
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("Unnamed test")
                .to_string();
            let instruction = test_case
                .get("instruction")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            // Extract optional metadata hints from test case
            let tools_hint = test_case
                .get("tools")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let trigger_hint = test_case
                .get("trigger")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let category_hint = test_case
                .get("category")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            // Emit "generating" status
            let _ = app.emit(
                event_name::DESIGN_REVIEW_STATUS,
                DesignReviewStatusEvent {
                    run_id: run_id_clone.clone(),
                    test_case_index: i,
                    total,
                    status: "generating".into(),
                    test_case_name: test_case_name.clone(),
                    error_message: None,
                    elapsed_ms: None,
                },
            );

            let start_time = std::time::Instant::now();

            // Enrich instruction with metadata hints
            let enriched_instruction = enrich_instruction(
                &instruction,
                tools_hint.as_deref(),
                trigger_hint.as_deref(),
                category_hint.as_deref(),
            );

            // Build design prompt
            let design_prompt = design::build_design_prompt(
                &persona,
                &tools,
                &connectors,
                &enriched_instruction,
                persona.design_context.as_deref(),
                None,
            );

            // Spawn Claude CLI and collect output
            let route = REVIEW_CLASS.route();
            let cli_args =
                crate::engine::cli_process::headless_claude_args(route.model, route.effort, &[]);
            let cli_result =
                run_cli_for_template(&cli_args, &design_prompt, &app, &run_id_clone, i, &registry)
                    .await;

            let elapsed = start_time.elapsed().as_millis() as u64;

            // Check cancellation after CLI completes but before persisting review
            if cancel_flag.load(Ordering::Relaxed) {
                let _ = app.emit(
                    event_name::DESIGN_REVIEW_STATUS,
                    DesignReviewStatusEvent {
                        run_id: run_id_clone.clone(),
                        test_case_index: i,
                        total,
                        status: "cancelled".into(),
                        test_case_name: test_case_name.clone(),
                        error_message: None,
                        elapsed_ms: Some(elapsed),
                    },
                );
                break;
            }

            let now = chrono::Utc::now().to_rfc3339();
            let mut input = CreateDesignReviewInput::base(
                test_case_id,
                test_case_name.clone(),
                instruction,
                run_id_clone.clone(),
                now,
            );

            match cli_result {
                Ok(full_output) => {
                    // Check for a question (skip in batch mode)
                    if design::extract_design_question(&full_output).is_some() {
                        tracing::warn!(
                            test_case = %test_case_name,
                            "Claude asked a question during batch generation -- skipping"
                        );
                        input.structural_score = Some(0);
                        input.semantic_score = Some(0);
                        input.suggested_adjustment = Some(
                            "Claude asked a clarification question instead of generating. Re-run with a more specific instruction.".into()
                        );
                        failed_count += 1;
                        if let Err(e) = repo::create_review(&pool, &input) {
                            tracing::error!(
                                test_case = %test_case_name,
                                error = %e,
                                "Failed to persist design review to database"
                            );
                            emit_status(
                                &app,
                                &run_id_clone,
                                i,
                                total,
                                "error",
                                &test_case_name,
                                Some(format!("DB write failed: {e}")),
                                Some(elapsed),
                            );
                            continue;
                        }
                        emit_status(
                            &app,
                            &run_id_clone,
                            i,
                            total,
                            "error",
                            &test_case_name,
                            Some("Claude asked a question instead of generating".into()),
                            Some(elapsed),
                        );
                        continue;
                    }

                    // Extract design result
                    match design::extract_design_result(&full_output) {
                        Some(mut result) => {
                            // Attach feasibility
                            let feasibility = design::check_feasibility(
                                &result.to_string(),
                                &tool_names,
                                &connector_names,
                            );
                            if let Some(obj) = result.as_object_mut() {
                                obj.insert(
                                    "feasibility".into(),
                                    json!({
                                        "confirmed_capabilities": feasibility.confirmed_capabilities,
                                        "issues": feasibility.issues,
                                        "overall_feasibility": feasibility.overall,
                                    }),
                                );
                            }

                            let result_json = result.to_string();
                            let connectors_used = extract_connectors_from_result(&result);
                            let trigger_types = extract_triggers_from_result(&result);
                            let (structural_score, semantic_score) = score_design_result(&result);

                            let status = if structural_score >= 55 {
                                "passed"
                            } else {
                                "failed"
                            };

                            input.status = status.into();
                            input.structural_score = Some(structural_score);
                            input.semantic_score = Some(semantic_score);
                            input.connectors_used = Some(connectors_used.clone());
                            input.trigger_types = Some(trigger_types);
                            input.design_result = Some(result_json);
                            input.use_case_flows = extract_use_case_flows_from_result(&result);
                            // Auto-categorize if no category was provided
                            if input.category.is_none() {
                                input.category = Some(infer_template_category(
                                    &input.instruction,
                                    Some(&connectors_used),
                                ));
                            }
                            if let Err(e) = repo::create_review(&pool, &input) {
                                failed_count += 1;
                                tracing::error!(
                                    test_case = %test_case_name,
                                    error = %e,
                                    "Failed to persist design review to database"
                                );
                                emit_status(
                                    &app,
                                    &run_id_clone,
                                    i,
                                    total,
                                    "error",
                                    &test_case_name,
                                    Some(format!("DB write failed: {e}")),
                                    Some(elapsed),
                                );
                            } else {
                                emit_status(
                                    &app,
                                    &run_id_clone,
                                    i,
                                    total,
                                    status,
                                    &test_case_name,
                                    None,
                                    Some(elapsed),
                                );
                            }
                        }
                        None => {
                            tracing::warn!(
                                test_case = %test_case_name,
                                "Failed to extract design result from Claude output"
                            );
                            input.structural_score = Some(0);
                            input.semantic_score = Some(0);
                            input.suggested_adjustment =
                                Some("Failed to extract valid JSON from Claude output".into());
                            failed_count += 1;
                            if let Err(e) = repo::create_review(&pool, &input) {
                                tracing::error!(
                                    test_case = %test_case_name,
                                    error = %e,
                                    "Failed to persist design review to database"
                                );
                            }
                            emit_status(
                                &app,
                                &run_id_clone,
                                i,
                                total,
                                "error",
                                &test_case_name,
                                Some("Failed to extract design result".into()),
                                Some(elapsed),
                            );
                        }
                    }
                }
                Err(error_msg) => {
                    tracing::error!(
                        test_case = %test_case_name,
                        error = %error_msg,
                        "CLI failed for template generation"
                    );
                    input.structural_score = Some(0);
                    input.semantic_score = Some(0);
                    input.semantic_evaluation = Some(error_msg.clone());
                    failed_count += 1;
                    if let Err(e) = repo::create_review(&pool, &input) {
                        tracing::error!(
                            test_case = %test_case_name,
                            error = %e,
                            "Failed to persist design review to database"
                        );
                    }
                    emit_status(
                        &app,
                        &run_id_clone,
                        i,
                        total,
                        "error",
                        &test_case_name,
                        Some(error_msg),
                        Some(elapsed),
                    );
                }
            }
        }

        // Guard handles unregister_run on drop.

        // Emit completion — reflect per-item failures so a fully- or
        // partially-broken run isn't reported as a clean success.
        let (final_status, error_message) = if total > 0 && failed_count == total {
            ("error".to_string(), Some(format!("All {total} review(s) failed")))
        } else if failed_count > 0 {
            (
                "completed".to_string(),
                Some(format!("{failed_count} of {total} review(s) failed")),
            )
        } else {
            ("completed".to_string(), None)
        };
        let _ = app.emit(
            event_name::DESIGN_REVIEW_STATUS,
            DesignReviewStatusEvent {
                run_id: run_id_clone,
                test_case_index: total,
                total,
                status: final_status,
                test_case_name: String::new(),
                error_message,
                elapsed_ms: None,
            },
        );
        })
        .catch_unwind()
        .await;

        if let Err(panic) = work {
            let msg = extract_panic_message(panic);
            tracing::error!(run_id = %run_id_for_panic, panic = %msg, "design review run task panicked — marking run as failed");
            let _ = app_for_panic.emit(
                event_name::DESIGN_REVIEW_STATUS,
                DesignReviewStatusEvent {
                    run_id: run_id_for_panic,
                    test_case_index: total,
                    total,
                    status: "error".to_string(),
                    test_case_name: String::new(),
                    error_message: Some(format!("Internal error: review run panicked: {msg}")),
                    elapsed_ms: None,
                },
            );
        }
    });

    Ok(json!({ "run_id": run_id, "total": total }))
}

#[tauri::command]
pub fn cancel_design_review_run(
    state: State<'_, Arc<AppState>>,
    run_id: String,
) -> Result<(), AppError> {
    require_auth_sync(&state)?;
    state.process_registry.cancel_run("review", &run_id);

    // Kill the currently-running CLI child process to stop API credit consumption immediately.
    if let Some(pid) = state.process_registry.take_run_pid("review", &run_id) {
        tracing::info!(run_id = %run_id, pid = pid, "Killing review CLI child process");
        crate::engine::kill_process(pid);
    }

    Ok(())
}

// -- Rebuild -----------------------------------------------------

fn build_rebuild_prompt(
    test_case_name: &str,
    instruction: &str,
    user_direction: Option<&str>,
    existing_design_result: Option<&str>,
    tools: &[crate::db::models::PersonaToolDefinition],
    connectors: &[crate::db::models::ConnectorDefinition],
) -> String {
    let user_direction_section = user_direction
        .filter(|d| !d.trim().is_empty())
        .map(|d| format!("\n## User Custom Direction\nThe user has provided specific requirements for this rebuild:\n{d}\nHonor these requirements when generating the persona design.\n"))
        .unwrap_or_default();

    let existing_design_section = existing_design_result
        .filter(|d| !d.trim().is_empty())
        .map(|d| format!(
            "\n## Current Design (preserve and improve)\nThe template already has a design. Preserve what works, fix what's incomplete, and enhance based on the instructions. Pay special attention to filling in missing dimensions (flows, events, notifications, structured_prompt).\n```json\n{d}\n```\n"
        ))
        .unwrap_or_default();

    let mut tools_section = String::new();
    if !tools.is_empty() {
        tools_section.push_str("\n## Available Tools\n");
        for tool in tools {
            tools_section.push_str(&format!(
                "- **{}** ({}): {}\n",
                tool.name, tool.category, tool.description
            ));
        }
    }

    let mut connectors_section = String::new();
    if !connectors.is_empty() {
        connectors_section.push_str("\n## Available Connectors\n");
        for conn in connectors {
            connectors_section.push_str(&format!(
                "- **{}** ({}): {}\n",
                conn.name, conn.category, conn.label
            ));
        }
    }

    format!(
        r##"You are a senior Personas architect. Analyze the template concept below and generate a complete, production-ready persona design with ALL data dimensions filled.

## Template: {test_case_name}

## App Capabilities (Personas Platform)
- Personas has a built-in LLM execution engine. Do NOT suggest external LLM API tools.
  No Anthropic API, no OpenAI API calls. The persona's system_prompt IS the AI brain.
- Tools are external scripts that interact with APIs (Gmail, Slack, HTTP, etc.)
- Triggers start the persona (schedule, webhook, polling, manual)
- Each tool can reference a connector (credential type) it requires

## Persona Protocol System (CRITICAL -- embed these in the structured_prompt)

During execution, the persona can output special JSON protocol messages to communicate
with the user, persist knowledge, and request human approval. You MUST reference these
in the structured_prompt instructions and toolGuidance wherever the design involves
human interaction, data storage, notifications, or approval gates.

### Protocol 1: User Messages (notify the user)
Output: {{"user_message": {{"title": "string", "content": "string", "content_type": "text|markdown", "priority": "low|normal|high|critical"}}}}

Use for: status updates, summaries, alerts, draft previews, completion reports.

### Protocol 2: Agent Memory (ACTIVE business knowledge -- improves every run)
Output: {{"agent_memory": {{"title": "string", "content": "string", "category": "fact|preference|instruction|context|learned", "importance": 1-10, "tags": ["tag1"]}}}}

CRITICAL: Memory is the persona's competitive advantage. Each execution should
make the persona smarter at its business domain. Memory must be ACTIVE (consulted
before decisions) and PROGRESSIVE (each run builds on previous knowledge).

Categories:
- "fact": Business facts extracted from data (e.g., "Client X prefers morning meetings")
- "preference": Stakeholder and system preferences (e.g., "Marketing team wants Slack over email")
- "instruction": Learned procedures and rules (e.g., "Always CC legal on contracts above $10k")
- "context": Ongoing business situations (e.g., "Q4 budget freeze -- hold non-critical purchases")
- "learned": Patterns and optimizations discovered through operation

### Protocol 3: Manual Review (human-in-the-loop approval gate)
Output: {{"manual_review": {{"title": "string", "description": "string", "severity": "info|warning|error|critical", "context_data": "string", "suggested_actions": ["Approve", "Reject", "Edit"]}}}}

Use for: draft review before sending, data deletion confirmation, high-stakes decisions.

### Protocol 4: Events (inter-persona communication)
Output: {{"emit_event": {{"type": "event_name", "data": {{}}}}}}

Use for: multi-agent coordination, triggering downstream workflows.

## Design Pattern Mapping

Apply these patterns when designing:

1. HUMAN-IN-THE-LOOP: If the persona sends emails, posts messages, modifies databases,
   or performs any externally-visible action -> add manual_review BEFORE the action.
   Include a "human_in_the_loop" customSection in structured_prompt.

2. KNOWLEDGE EXTRACTION: If the persona processes data (emails, documents, API responses)
   -> add agent_memory instructions to extract and store BUSINESS-RELEVANT information.

3. PROGRESSIVE LEARNING: For recurring tasks -> instruct the persona to CHECK memories
   before acting and STORE new patterns after. Create a feedback loop:
   CHECK -> ACT -> LEARN -> IMPROVE.
   ALWAYS include a "memory_strategy" customSection describing what to capture and when.

4. NOTIFICATIONS: Map status updates to user_message with appropriate priority levels.

5. ERROR ESCALATION: Map critical errors to user_message with priority "critical".

## Composition Philosophy
1. Produce robust prompt architecture (identity, instructions, toolGuidance, examples, errorHandling, customSections).
2. Keep instructions deterministic, testable, and failure-aware.
3. Ensure ALL 9 data dimensions are filled: structured_prompt, tools, triggers, connectors, flows, events, notifications, summary, service_flow.
4. ALWAYS include a "memory_strategy" customSection.
5. ALWAYS include a "human_in_the_loop" customSection when external actions are involved.
6. Use the protocol system throughout the instructions and examples.
{tools_section}{connectors_section}{existing_design_section}{user_direction_section}
## Template Instruction
{instruction}

{DESIGN_OUTPUT_SCHEMA}
"##,
        DESIGN_OUTPUT_SCHEMA = crate::engine::design::DESIGN_OUTPUT_SCHEMA,
    )
}

#[tauri::command]
pub async fn rebuild_design_review(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    id: String,
    user_instruction: Option<String>,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;
    use crate::commands::design::n8n_transform::job_state as n8n_job_state;
    use crate::commands::design::n8n_transform::run_claude_prompt_text;
    use tokio_util::sync::CancellationToken;

    // Refuse a concurrent rebuild of the same review (single-flight). The RAII
    // handle is moved into the spawned task below so the lock is held for the
    // whole rebuild and released when the task finishes.
    let rebuild_guard = REBUILD_INFLIGHT.guard(&id).ok_or_else(|| {
        AppError::Validation("A rebuild for this design review is already in progress".into())
    })?;

    let review = repo::get_review_by_id(&state.db, &id)?;
    let tools = tool_repo::get_all_definitions(&state.db)?;
    let connectors = connector_repo::get_all(&state.db)?;

    // Unique per invocation so each rebuild's job-state snapshot + status event
    // stream is independent; a deterministic `rebuild-{id}` let a fresh rebuild
    // collide with a prior one's lingering (completed/failed) entry.
    let rebuild_id = format!("rebuild-{id}-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    let pool = state.db.clone();
    let tool_names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    let connector_names: Vec<String> = connectors.iter().map(|c| c.name.clone()).collect();

    // Initialize job in n8n job_state for background tracking
    let cancel_token = CancellationToken::new();
    n8n_job_state::manager().insert_running(
        rebuild_id.clone(),
        cancel_token.clone(),
        n8n_job_state::N8nTransformExtra::default(),
    )?;
    n8n_job_state::set_n8n_transform_status(&app, &rebuild_id, "running", None);

    let rebuild_id_ret = rebuild_id.clone();
    let app_for_panic = app.clone();
    let rebuild_id_for_panic = rebuild_id.clone();

    tokio::spawn(async move {
        // Hold the single-flight lock for the lifetime of the rebuild; dropping
        // it here (task completion) frees the review for a subsequent rebuild.
        let _rebuild_guard = rebuild_guard;
        let work = AssertUnwindSafe(async move {
        n8n_job_state::emit_n8n_transform_line(
            &app,
            &rebuild_id,
            "[Milestone] Building design prompt...",
        );

        // Build the rich rebuild prompt
        let design_prompt = build_rebuild_prompt(
            &review.test_case_name,
            &review.instruction,
            user_instruction.as_deref(),
            review.design_result.as_deref(),
            &tools,
            &connectors,
        );

        n8n_job_state::emit_n8n_transform_line(
            &app,
            &rebuild_id,
            "[Milestone] Running Claude CLI...",
        );

        // Use the n8n CLI runner with streaming output
        let route = REVIEW_CLASS.route();
        let cli_args =
            crate::engine::cli_process::headless_claude_args(route.model, route.effort, &[]);
        let cli_result =
            run_claude_prompt_text(design_prompt, &cli_args, Some((&app, &rebuild_id))).await;

        let now = chrono::Utc::now().to_rfc3339();

        match cli_result {
            Ok((full_output, _session_id)) => {
                n8n_job_state::emit_n8n_transform_line(
                    &app,
                    &rebuild_id,
                    "[Milestone] Extracting design result...",
                );

                match design::extract_design_result(&full_output) {
                    Some(mut result) => {
                        // Attach feasibility
                        let feasibility = design::check_feasibility(
                            &result.to_string(),
                            &tool_names,
                            &connector_names,
                        );
                        if let Some(obj) = result.as_object_mut() {
                            obj.insert(
                                "feasibility".into(),
                                json!({
                                    "confirmed_capabilities": feasibility.confirmed_capabilities,
                                    "issues": feasibility.issues,
                                    "overall_feasibility": feasibility.overall,
                                }),
                            );
                        }

                        let result_json = result.to_string();
                        let connectors_used = extract_connectors_from_result(&result);
                        let trigger_types = extract_triggers_from_result(&result);
                        let use_case_flows = extract_use_case_flows_from_result(&result);
                        let (structural_score, semantic_score) = score_design_result(&result);

                        let status = if structural_score >= 55 {
                            "passed"
                        } else {
                            "failed"
                        };

                        // Branch on the persistence Result. The rebuild-{id} job
                        // key is deterministic, so a concurrent delete (or any DB
                        // error) can make this write fail — reporting "completed"
                        // anyway would show a stale review as freshly rebuilt and
                        // silently drop the new design. Only mark completed once the
                        // write actually persisted; otherwise surface the failure.
                        match repo::update_review_result(
                            &pool,
                            &review.id,
                            status,
                            Some(structural_score),
                            Some(semantic_score),
                            Some(&connectors_used),
                            Some(&trigger_types),
                            Some(&result_json),
                            use_case_flows.as_deref(),
                            None,
                            &now,
                        ) {
                            Ok(_) => {
                                n8n_job_state::emit_n8n_transform_line(
                                    &app,
                                    &rebuild_id,
                                    format!(
                                        "[Milestone] Rebuild complete -- quality: {structural_score}%"
                                    ),
                                );
                                n8n_job_state::set_n8n_transform_status(
                                    &app,
                                    &rebuild_id,
                                    "completed",
                                    None,
                                );
                            }
                            Err(e) => {
                                tracing::error!(
                                    review_id = %review.id,
                                    error = %e,
                                    "Failed to persist rebuilt design review result"
                                );
                                n8n_job_state::set_n8n_transform_status(
                                    &app,
                                    &rebuild_id,
                                    "failed",
                                    Some(format!("Failed to save rebuilt design: {e}")),
                                );
                            }
                        }
                    }
                    None => {
                        let _ = repo::update_review_result(
                            &pool,
                            &review.id,
                            "error",
                            Some(0),
                            Some(0),
                            None,
                            None,
                            None,
                            None,
                            Some("Failed to extract valid JSON from Claude output"),
                            &now,
                        );
                        n8n_job_state::set_n8n_transform_status(
                            &app,
                            &rebuild_id,
                            "failed",
                            Some("Failed to extract design result from Claude output".into()),
                        );
                    }
                }
            }
            Err(error_msg) => {
                let _ = repo::update_review_result(
                    &pool,
                    &review.id,
                    "error",
                    Some(0),
                    Some(0),
                    None,
                    None,
                    None,
                    None,
                    Some(&error_msg),
                    &now,
                );
                n8n_job_state::set_n8n_transform_status(
                    &app,
                    &rebuild_id,
                    "failed",
                    Some(error_msg),
                );
            }
        }
        })
        .catch_unwind()
        .await;

        if let Err(panic) = work {
            let msg = extract_panic_message(panic);
            tracing::error!(rebuild_id = %rebuild_id_for_panic, panic = %msg, "design review rebuild task panicked — marking job as failed");
            n8n_job_state::set_n8n_transform_status(
                &app_for_panic,
                &rebuild_id_for_panic,
                "failed",
                Some(msg),
            );
        }
    });

    Ok(json!({ "rebuild_id": rebuild_id_ret }))
}

#[tauri::command]
pub fn get_rebuild_snapshot(
    state: State<'_, Arc<AppState>>,
    rebuild_id: String,
) -> Result<serde_json::Value, AppError> {
    require_auth_sync(&state)?;
    let snapshot =
        crate::commands::design::n8n_transform::job_state::get_n8n_transform_snapshot_internal(
            &rebuild_id,
        )
        .ok_or_else(|| AppError::NotFound("rebuild not found".into()))?;
    Ok(serde_json::to_value(snapshot).unwrap_or_else(|_| serde_json::json!({})))
}

#[tauri::command]
pub fn cancel_rebuild(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    rebuild_id: String,
) -> Result<(), AppError> {
    require_auth_sync(&state)?;
    crate::commands::design::n8n_transform::job_state::manager().cancel_or_preempt(
        &app,
        &rebuild_id,
        crate::commands::design::n8n_transform::job_state::N8nTransformExtra::default(),
    )
}

// -- Manual Review Commands -----------------------------------

#[tauri::command]
pub fn list_manual_reviews(
    state: State<'_, Arc<AppState>>,
    persona_id: Option<String>,
    status: Option<String>,
) -> Result<Vec<PersonaManualReview>, AppError> {
    require_auth_sync(&state)?;
    #[allow(unused_mut)]
    let mut rows = match persona_id {
        Some(ref pid) => manual_repo::get_by_persona(&state.db, pid, status.as_deref())?,
        None => manual_repo::get_all(&state.db, status.as_deref())?,
    };
    // LOAD-HARNESS HOOK — see the twin in `commands::teams::team_channel`.
    // Pending reads only: a caller asking for approved or rejected rows is
    // reconciling history, and answering that with rows that were never decided
    // would corrupt the counts this surface exists to report.
    #[cfg(feature = "test-automation")]
    {
        let synthetic = crate::load_harness_sources::review_overlay(status.as_deref());
        if !synthetic.is_empty() {
            let wanted = persona_id.as_deref();
            rows.extend(
                synthetic
                    .into_iter()
                    .filter(|r| wanted.is_none_or(|p| r.persona_id == p)),
            );
        }
    }
    Ok(rows)
}

/// Decode an opaque `"<created_at>|<id>"` page cursor. `created_at` is
/// RFC3339 and `id` a UUID — neither contains `|`, so a first-`|` split is
/// unambiguous. Returns `None` for malformed cursors (treated as page 1).
fn parse_review_cursor(raw: &str) -> Option<(String, String)> {
    let (created_at, id) = raw.split_once('|')?;
    if created_at.is_empty() || id.is_empty() {
        return None;
    }
    Some((created_at.to_string(), id.to_string()))
}

/// Keyset-paginated manual reviews — the L1/L2 ("first viewport" + "lazy
/// continuation") layer of the overview layered-fetch contract.
///
/// Replaces the unbounded `list_manual_reviews` fetch for list rendering:
/// pass `cursor = None` for the first page, then feed back `next_cursor`
/// from each response. `limit` is clamped to 1..=200 (default 40).
#[tauri::command]
pub fn list_manual_reviews_page(
    state: State<'_, Arc<AppState>>,
    persona_id: Option<String>,
    status: Option<String>,
    cursor: Option<String>,
    limit: Option<u32>,
) -> Result<ManualReviewPage, AppError> {
    require_auth_sync(&state)?;
    let limit = limit.unwrap_or(40).clamp(1, 200) as i64;
    let cursor_parts = cursor.as_deref().and_then(parse_review_cursor);
    let (rows, has_more) = manual_repo::list_page(
        &state.db,
        persona_id.as_deref(),
        status.as_deref(),
        cursor_parts.as_ref().map(|(c, i)| (c.as_str(), i.as_str())),
        limit,
    )?;
    let next_cursor = if has_more {
        rows.last().map(|r| format!("{}|{}", r.created_at, r.id))
    } else {
        None
    };
    Ok(ManualReviewPage {
        rows,
        next_cursor,
        has_more,
    })
}

/// Status-bucketed manual-review counts — the L0 ("skeleton") layer.
/// One `GROUP BY` query; drives filter-tab badges and virtual-list sizing
/// without loading any row data.
#[tauri::command]
pub fn get_manual_review_counts(
    state: State<'_, Arc<AppState>>,
    persona_id: Option<String>,
) -> Result<ManualReviewCounts, AppError> {
    require_auth_sync(&state)?;
    manual_repo::counts(&state.db, persona_id.as_deref())
}

/// Per-persona pending-review badge counts. One `GROUP BY`; no row payloads.
/// Activity tiles badge from this instead of dumping the pending queue.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonaPendingReviewCount {
    pub persona_id: String,
    pub pending: i64,
    pub critical: i64,
    pub warning: i64,
    pub info: i64,
}

/// Collapse a raw severity token the same way the Activity board does
/// (`severityBucket` in `monitorModel.ts`): unknown tokens take the loudest
/// bucket so they cannot hide. `medium` is a real producer token (the
/// five-step low/medium/high scale) and sits with `high` in the warning
/// bucket; before it was listed it fell through to critical.
fn bucket_review_severity(sev: &str) -> &'static str {
    match sev.trim().to_ascii_lowercase().as_str() {
        "critical" | "error" => "critical",
        "high" | "medium" | "warning" => "warning",
        "low" | "info" => "info",
        _ => "critical",
    }
}

#[tauri::command]
pub fn get_pending_review_counts_by_persona(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<PersonaPendingReviewCount>, AppError> {
    require_auth_sync(&state)?;
    let rows = manual_repo::pending_counts_by_persona(&state.db)?;
    Ok(fold_pending_review_counts(rows))
}

/// Fold `(persona_id, severity, n)` rows into one badge per persona, bucketed
/// by [`bucket_review_severity`].
fn fold_pending_review_counts(rows: Vec<(String, String, i64)>) -> Vec<PersonaPendingReviewCount> {
    let mut by_persona: std::collections::HashMap<String, PersonaPendingReviewCount> =
        std::collections::HashMap::new();
    for (persona_id, severity, n) in rows {
        let entry =
            by_persona
                .entry(persona_id.clone())
                .or_insert_with(|| PersonaPendingReviewCount {
                    persona_id,
                    pending: 0,
                    critical: 0,
                    warning: 0,
                    info: 0,
                });
        entry.pending += n;
        match bucket_review_severity(&severity) {
            "critical" => entry.critical += n,
            "warning" => entry.warning += n,
            "info" => entry.info += n,
            _ => entry.critical += n,
        }
    }
    by_persona.into_values().collect()
}

/// Reviews tied to one execution — the cockpit linked-decisions slice.
/// `manual_repo::get_by_execution` already exists for simulation artefacts;
/// this is the thin IPC adapter so the widget does not dump a persona's queue.
#[tauri::command]
pub fn list_manual_reviews_by_execution(
    state: State<'_, Arc<AppState>>,
    execution_id: String,
) -> Result<Vec<PersonaManualReview>, AppError> {
    require_auth_sync(&state)?;
    manual_repo::get_by_execution(&state.db, &execution_id)
}

/// A-grade Phase 8 (2026-05-04) — auto-resolve manual reviews left in
/// `pending` for longer than the configured threshold. Days are
/// converted to an RFC3339 cutoff inside the command so callers don't
/// need to know about the date library. Default 7 days when omitted —
/// short enough that the reviews list stays actionable, long enough
/// that legitimate "I'll get to it tomorrow" reviews aren't disturbed.
///
/// Each resolved row writes one `policy_events` audit entry with
/// `policy_kind = "review"` and `action = "stale_gc.resolved"` so the
/// resolution is traceable in the same place as auto_triage decisions.
/// Returns the number of rows resolved (0 when nothing was stale).
#[tauri::command]
pub fn gc_stale_manual_reviews(
    state: State<'_, Arc<AppState>>,
    threshold_days: Option<u32>,
) -> Result<u32, AppError> {
    require_auth_sync(&state)?;
    let days = threshold_days.unwrap_or(7).max(1) as i64;
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();
    gc_stale_manual_reviews_inner(&state.db, &cutoff)
}

/// Operator "Delete all". Keeps a pending review that gates a HELD team
/// assignment — it is the only thing `react_to_review_decision` can resume
/// that assignment from, so deleting it would strand the assignment in
/// `awaiting_review` forever. Every other row is hard-deleted, and each one is
/// audited the way the GC sibling audits its resolutions. Returns the number
/// of rows deleted.
#[tauri::command]
pub fn delete_all_manual_reviews(state: State<'_, Arc<AppState>>) -> Result<usize, AppError> {
    require_auth_sync(&state)?;
    delete_all_manual_reviews_inner(&state.db)
}

/// Inner of [`delete_all_manual_reviews`], callable without a `tauri::State`.
/// Best-effort audit fan-out, as in [`gc_stale_manual_reviews_inner`]: one
/// `policy_events` row (`review` / `bulk_delete.deleted`) per deleted review
/// that has an execution to file it under; a review raised outside any run
/// is covered by the summary log line only. An audit-insert failure logs warn
/// and does not undo the delete.
pub(crate) fn delete_all_manual_reviews_inner(pool: &crate::db::DbPool) -> Result<usize, AppError> {
    let outcome = manual_repo::delete_all_except_held_gates(pool)?;
    for row in &outcome.deleted {
        let Some(execution_id) = row.execution_id.as_deref() else {
            continue;
        };
        if let Err(e) = crate::db::repos::execution::policy_events::insert(
            pool,
            execution_id,
            &row.persona_id,
            row.use_case_id.as_deref(),
            "review",
            "bulk_delete.deleted",
            None,
            Some(&format!(
                "Deleted by the operator's Delete all — review created {}",
                row.created_at
            )),
        ) {
            tracing::warn!(
                review_id = %row.id,
                error = %e,
                "Bulk review delete: failed to write policy_events audit row"
            );
        }
    }
    tracing::info!(
        deleted = outcome.deleted.len(),
        kept_held_gates = outcome.kept_held_gates,
        "Operator deleted all manual reviews (pending gates of held team assignments kept)"
    );
    Ok(outcome.deleted.len())
}

/// Inner sweep — extracted so the startup hook (which doesn't have a
/// `tauri::State`) can call it directly without going through IPC.
/// Best-effort audit fan-out: a `policy_events::insert` failure logs
/// warn but does not roll back the resolution.
///
/// The sweep is a raw status flip, not a decision: it never reaches
/// [`react_to_review_decision`], so it must not touch a review that gates a
/// held team assignment (nothing else would resume it). The repo's
/// `gc_stale_pending` spares those rows; they age out once the assignment
/// leaves `awaiting_review` / `paused`.
pub(crate) fn gc_stale_manual_reviews_inner(
    pool: &crate::db::DbPool,
    cutoff_iso: &str,
) -> Result<u32, AppError> {
    let resolved = manual_repo::gc_stale_pending(pool, cutoff_iso)?;
    let count = resolved.len() as u32;
    for row in &resolved {
        // `policy_events` is an execution's audit trail. A review raised
        // outside any run (e60) has no execution to file the line under, so
        // its aging-out is recorded on the review alone (the reviewer note).
        let Some(execution_id) = row.execution_id.as_deref() else {
            tracing::debug!(
                review_id = %row.id,
                "Stale-review GC: no execution behind this review; no policy_events row"
            );
            continue;
        };
        if let Err(e) = crate::db::repos::execution::policy_events::insert(
            pool,
            execution_id,
            &row.persona_id,
            row.use_case_id.as_deref(),
            "review",
            "stale_gc.resolved",
            None,
            Some(&format!(
                "Auto-resolved by GC sweep — review created {} was still pending past the threshold",
                row.created_at
            )),
        ) {
            tracing::warn!(
                review_id = %row.id,
                error = %e,
                "Stale-review GC: failed to write policy_events audit row"
            );
        }
    }
    Ok(count)
}

#[derive(Clone, Serialize)]
struct ManualReviewResolvedEvent {
    review_id: String,
    /// `None` for a review raised outside any run (e60).
    execution_id: Option<String>,
    persona_id: String,
    status: String,
    /// What the resolution taught the fleet (Phase 2 — visible learning).
    /// `None` when no new memory was written (e.g. dedup-skip, pending).
    learned: Option<LearnedMemoryRef>,
}

/// Emitted when an approved review's chosen action could NOT be carried out
/// (the follow-up run failed to start — commonly `needs_credentials`). GAP 1:
/// the decision is still recorded, but the user is told it wasn't executed.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReviewDispatchBlockedEvent {
    review_id: String,
    persona_id: String,
    persona_name: Option<String>,
    action: String,
    reason: String,
}

#[tauri::command]
pub fn update_manual_review_status(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    id: String,
    status: crate::db::models::ManualReviewStatus,
    reviewer_notes: Option<String>,
) -> Result<PersonaManualReview, AppError> {
    require_auth_sync(&state)?;
    resolve_manual_review(&state, &app, &id, status, reviewer_notes)
}

/// The database half of a manual-review resolution: the chokepoint status
/// write (`manual_reviews::update_status`, which also writes the one `learned`
/// memory) and the row as that write returned it. Pool-only, so it is tested on its
/// own; [`resolve_manual_review`] is the whole resolution.
pub(crate) fn record_review_decision(
    pool: &crate::db::DbPool,
    id: &str,
    status: crate::db::models::ManualReviewStatus,
    reviewer_notes: Option<String>,
) -> Result<(PersonaManualReview, Option<LearnedMemoryRef>), AppError> {
    manual_repo::update_status_returning(pool, id, status, reviewer_notes)
}

/// One manual-review resolution with every side effect: the status write and
/// its learned memory, the `MANUAL_REVIEW_RESOLVED` event, the
/// `review_decision.*` bus event, the team-channel bridge, the goal signal,
/// App master probation and ask reactions, and the held-team-step resume loop.
///
/// The desk's Approve / Reject (`update_manual_review_status`) and a paired
/// phone's `review_decide` (`cloud::review_decide`, PHASE2-SPEC 1.6 / M20)
/// both come through here, so a decision made on either surface reacts the
/// same way. A lost compare-and-swap (someone else decided first) is an `Err`
/// and fires none of the side effects.
pub(crate) fn resolve_manual_review(
    state: &State<'_, Arc<AppState>>,
    app: &tauri::AppHandle,
    id: &str,
    status: crate::db::models::ManualReviewStatus,
    reviewer_notes: Option<String>,
) -> Result<PersonaManualReview, AppError> {
    let (review, learned) = record_review_decision(&state.db, id, status, reviewer_notes)?;
    react_to_recorded_resolution(state, app, &review, learned);
    Ok(review)
}

/// Every side effect of a recorded resolution (see [`resolve_manual_review`]),
/// for a caller that has already made the status write itself.
/// `dispatch_review_action` routes a chosen verdict-word branch ("Reject",
/// "Approve") here so it reacts exactly like the plain Approve / Reject pair.
fn react_to_recorded_resolution(
    state: &State<'_, Arc<AppState>>,
    app: &tauri::AppHandle,
    review: &PersonaManualReview,
    learned: Option<LearnedMemoryRef>,
) {
    if matches!(
        review.status,
        crate::db::models::ManualReviewStatus::Approved
            | crate::db::models::ManualReviewStatus::Rejected
            | crate::db::models::ManualReviewStatus::Resolved
    ) {
        // Notify frontend via Tauri IPC. `learned` surfaces what the resolution
        // taught the fleet so the UI can show a "Learned: …" confirmation (P2).
        let _ = app.emit(
            event_name::MANUAL_REVIEW_RESOLVED,
            ManualReviewResolvedEvent {
                review_id: review.id.clone(),
                execution_id: review.execution_id.clone(),
                persona_id: review.persona_id.clone(),
                status: review.status.as_str().to_string(),
                learned: learned.clone(),
            },
        );

        // (Review→learned-memory synthesis now lives in the single chokepoint
        // `manual_reviews::update_status`, so EVERY resolution path — this command
        // AND the companion-approval path — produces exactly one importance-5
        // `learned` memory, use_case-scoped. Don't duplicate it here.)

        // Publish review_decision.{status} to the event bus so downstream
        // personas can subscribe. Shared with Athena's resolution path
        // (companion/approvals.rs) so the signal is SYMMETRIC regardless of who
        // resolved the review — P1b fixed the asymmetry where the Athena path
        // never published this.
        publish_review_decision(&state.db, app, review);

        // GAP 3: surface the decision in the source persona's team channel.
        bridge_review_decision_to_channel(state, review);
        // GAP 5: mark the human decision on the linked goal timeline.
        record_review_goal_signal(state, review);

        // App master probation (P4): approve ⇒ activate (suggest → full),
        // reject ⇒ retire. Runs before the resume-loop because a probation
        // packet never links a team assignment, so the two are disjoint.
        react_to_app_master_probation(state, review, None, None);

        // App Master operator ask: the plain Approve / Reject controls are the
        // other way an operator answers one, and they must mean the same thing
        // as clicking the ask's own action — otherwise the same decision moves
        // the backlog or not depending on which button was nearer.
        react_to_app_master_ask(
            state,
            review,
            match review.status {
                crate::db::models::ManualReviewStatus::Approved => {
                    Some(crate::engine::subscription::ASK_ACCEPT_ACTION)
                }
                crate::db::models::ManualReviewStatus::Rejected => {
                    Some(crate::engine::subscription::ASK_REJECT_ACTION)
                }
                // `Resolved` is "filed, not decided" — the same as Decide later.
                _ => Some(crate::engine::subscription::ASK_LATER_ACTION),
            },
        );

        // Resume-loop (Phase 1): if this review gated a team step that is still
        // held, an APPROVAL resumes the blocked assignment. Shared with the
        // Athena path so resolution reacts identically regardless of who acted.
        react_to_review_decision(state, app, review);
    }
}

/// Carry an **App master probation** decision to the autopilot mode and to kp
/// (P4). Returns `true` when this review WAS a probation packet, so callers
/// skip whatever they would otherwise do with an approval — in particular
/// `dispatch_review_action`'s follow-up persona run, which would tell the App
/// master to "carry out the chosen action" it has no business carrying out.
///
/// This function reads the **review** — is it a probation packet, and what did
/// the answer say: `activate` (approve) ⇒ `activated`, `extend_30` ⇒
/// `extended`, `retire` (reject) ⇒ `retired`. What each of those three then
/// changes is [`apply_app_master_probation_decision`], which the headless
/// bridge reaches too.
///
/// Retire disables rather than deletes: the persona, its project, its KPIs and
/// its violation ledger stay readable. A retirement that erased the record
/// would destroy the evidence for the decision at the moment it was made.
/// `headless_incomplete_streak` is the headless bridge's consecutive
/// `incomplete` counter, which the carry-out stamps onto the mandate. Every
/// human call site passes `None`: nothing a person clicks ever writes it.
/// Carry out an **App Master operator ask** (`context_data.source =
/// "app_master_ask"`) when the operator answers it.
///
/// The ask channel exists because an App Master can be blocked on a decision
/// only a person can take — most often an un-triaged backlog, where the loop
/// dispatches nothing and sleeps while 27 ideas sit `pending`. Raising the
/// question is half of it; this is the other half, so that answering it in the
/// review queue actually moves the backlog instead of only closing a row.
///
/// Only `kind = "accept_ideas"` has an action to apply. Returns `true` when the
/// caller should skip its follow-up persona run: applying the verdicts IS the
/// carry-out, and re-running the App Master to "accept the listed ideas" would
/// ask an agent to perform the operator's own decision. A `decision` or
/// `unblock` ask returns `false` on purpose — there the follow-up run is how
/// the persona learns what the operator chose.
///
/// Never fails the resolution: a verdict that cannot be applied is appended to
/// the review's own notes, where the person who made the decision will see it.
pub(crate) fn react_to_app_master_ask(
    state: &State<'_, Arc<AppState>>,
    review: &crate::db::models::PersonaManualReview,
    chosen_action: Option<&str>,
) -> bool {
    let outcome = apply_ask_verdicts(&state.db, review, chosen_action);
    // The persona asked because it was blocked; it is not blocked any more.
    // Waking it now is the difference between the operator's answer landing in
    // minutes and landing after the two-hour sleep the block produced.
    if outcome.applied > 0 {
        crate::engine::subscription::request_wake(&state.db, &review.persona_id);
    }
    outcome.handled
}

/// What answering an ask did.
pub(crate) struct AskOutcome {
    /// This WAS an App Master `accept_ideas` ask, so the caller must not also
    /// dispatch a follow-up run.
    pub handled: bool,
    /// How many named ideas the verdict actually moved.
    pub applied: usize,
}

/// The pool-only half of [`react_to_app_master_ask`] — everything except the
/// wake signal, which needs no `AppState` and so needs no `AppState` to test.
pub(crate) fn apply_ask_verdicts(
    pool: &crate::db::DbPool,
    review: &crate::db::models::PersonaManualReview,
    chosen_action: Option<&str>,
) -> AskOutcome {
    use crate::commands::infrastructure::dev_tools::{apply_idea_verdict_cas, IdeaVerdict};
    use crate::engine::subscription::{
        ASK_ACCEPT_ACTION, ASK_ACCEPT_IDEAS, ASK_LATER_ACTION, ASK_REJECT_ACTION, ASK_SOURCE,
    };

    let untouched = |handled: bool| AskOutcome {
        handled,
        applied: 0,
    };

    let ctx: serde_json::Value = review
        .context_data
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(serde_json::Value::Null);
    if ctx.get("source").and_then(|v| v.as_str()) != Some(ASK_SOURCE) {
        return untouched(false);
    }
    if ctx.get("kind").and_then(|v| v.as_str()) != Some(ASK_ACCEPT_IDEAS) {
        return untouched(false);
    }

    // The operator's answer, as one of the three actions the ask offered. An
    // action this ask never offered is not a verdict — close the row and do
    // nothing, rather than guessing which way the person meant it.
    let verdict = match chosen_action.map(str::trim) {
        Some(a) if a == ASK_ACCEPT_ACTION => IdeaVerdict::Accept,
        Some(a) if a == ASK_REJECT_ACTION => IdeaVerdict::Reject {
            reason: review
                .reviewer_notes
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string),
        },
        Some(a) if a == ASK_LATER_ACTION => {
            tracing::info!(review_id = %review.id,
                "app_master ask: operator chose to decide later — no verdicts applied");
            return untouched(true);
        }
        other => {
            tracing::info!(review_id = %review.id, action = ?other,
                "app_master ask: resolved without choosing one of its actions — \
                 no verdicts applied");
            return untouched(true);
        }
    };
    let accepting = matches!(verdict, IdeaVerdict::Accept);

    let idea_ids: Vec<String> = ctx
        .get("ideaIds")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if idea_ids.is_empty() {
        tracing::info!(review_id = %review.id,
            "app_master ask: accept_ideas ask names no ideas — nothing to apply");
        return untouched(true);
    }

    let mut applied = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for id in &idea_ids {
        // `expected = "pending"` is what "each listed idea that is still
        // pending" means as a compare-and-swap: an idea already carrying this
        // verdict is a no-op `Ok`, and one decided the OTHER way is a failure
        // the operator should read rather than a write that overrules them.
        let one = if accepting {
            IdeaVerdict::Accept
        } else {
            IdeaVerdict::Reject {
                reason: match &verdict {
                    IdeaVerdict::Reject { reason } => reason.clone(),
                    IdeaVerdict::Accept => None,
                },
            }
        };
        match apply_idea_verdict_cas(pool, id, one, "Human", Some("pending")) {
            Ok(_) => applied += 1,
            Err(e) => {
                let short: String = id.chars().take(8).collect();
                failures.push(format!("{short}: {e}"));
            }
        }
    }

    if !failures.is_empty() {
        let note = format!(
            "App Master ask: {applied} of {} idea(s) updated. Not applied — {}",
            idea_ids.len(),
            failures.join("; ")
        );
        tracing::warn!(review_id = %review.id, %note, "app_master ask: partial verdict application");
        if let Err(e) = manual_repo::append_reviewer_note(pool, &review.id, &note) {
            tracing::warn!(review_id = %review.id, error = %e,
                "app_master ask: could not record the failed verdicts on the review");
        }
    } else {
        tracing::info!(review_id = %review.id, applied,
            "app_master ask: applied the operator's verdict to the named ideas");
    }

    AskOutcome {
        handled: true,
        applied,
    }
}

pub(crate) fn react_to_app_master_probation(
    state: &State<'_, Arc<AppState>>,
    review: &crate::db::models::PersonaManualReview,
    chosen_action: Option<&str>,
    headless_incomplete_streak: Option<u32>,
) -> bool {
    use crate::db::models::ManualReviewStatus;
    use crate::engine::app_master_probation as probation;

    // Is this a probation packet at all? The typed check is the JSON `kind`;
    // anything else is an ordinary review and this function does nothing.
    let ctx: serde_json::Value = review
        .context_data
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(serde_json::Value::Null);
    if ctx.get("kind").and_then(|k| k.as_str()) != Some(probation::PACKET_KIND) {
        return false;
    }
    let Some(project_id) = ctx.get("projectId").and_then(|v| v.as_str()) else {
        tracing::warn!(review_id = %review.id, "app_master: probation packet has no projectId");
        return false;
    };

    // An explicitly chosen action wins; otherwise approve ⇒ activate,
    // reject ⇒ retire. `Resolved` is treated as an approval, matching
    // `react_to_review_decision`.
    //
    // An action this build does not recognise applies NOTHING. Falling through
    // to the status (which on the action path is always `Approved`) would turn
    // any unknown string into an activation — granting unattended spend on a
    // real repository because a caller sent a typo. `true` is still returned so
    // the caller does not dispatch its follow-up run either: the honest outcome
    // of an unrecognised action is that nothing happened, loudly.
    let decision: &'static str = match chosen_action {
        Some(a) if a == probation::ACTION_EXTEND_30 => "extended",
        Some(a) if a == probation::ACTION_RETIRE => "retired",
        Some(a) if a == probation::ACTION_ACTIVATE => "activated",
        Some(a) => {
            tracing::warn!(
                review_id = %review.id, project_id, action = %a,
                "app_master: unrecognised probation action — NOTHING was applied. Expected {}, {} or {}",
                probation::ACTION_ACTIVATE,
                probation::ACTION_EXTEND_30,
                probation::ACTION_RETIRE
            );
            return true;
        }
        None => match review.status {
            ManualReviewStatus::Rejected => "retired",
            ManualReviewStatus::Approved | ManualReviewStatus::Resolved => "activated",
            // Still pending — nothing was decided, so nothing is applied.
            ManualReviewStatus::Pending => return false,
        },
    };

    // The packet carries the backbone the human read. Re-derive the verdict and
    // the unmeasured list from it with the same pure functions the headless
    // path uses, so the memory row says the same thing whichever hand decided.
    let reading = personas_engine::headless::backbone_reading_from_json(
        ctx.get("backbone").unwrap_or(&serde_json::Value::Null),
    );
    let verdict = personas_engine::headless::backbone_verdict(&reading);
    let unmeasured: Vec<String> = personas_engine::headless::unmeasured_rules(&reading)
        .into_iter()
        .map(str::to_string)
        .collect();

    apply_app_master_probation_decision(
        state,
        ProbationCarryOut {
            project_id,
            decision,
            // The reviewer's own words when they wrote any; otherwise the
            // carry-out's default sentence for the decision.
            note: review
                .reviewer_notes
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .map(str::to_string),
            headless_incomplete_streak,
            review_id: Some(&review.id),
            verdict: Some(verdict.as_str()),
            unmeasured: &unmeasured,
        },
    )
}

/// One probation decision, ready to be carried out. The **decision** is already
/// taken — by a human's click, or by the headless bridge's backbone verdict —
/// and this is the record of what to do about it.
pub(crate) struct ProbationCarryOut<'a> {
    /// The `dev_projects.id` the mandate is bound to.
    pub project_id: &'a str,
    /// `activated` | `extended` | `retired`.
    pub decision: &'static str,
    /// The note the kp lifecycle event carries. `None` ⇒ the default sentence
    /// for this decision.
    pub note: Option<String>,
    /// Stamped onto the mandate when `Some` — the headless bridge's consecutive
    /// `incomplete` counter, which is what makes its loop terminate. `None`
    /// leaves whatever is on the record alone.
    pub headless_incomplete_streak: Option<u32>,
    /// The review this came from, for logs. `None` on the headless anchorless
    /// path, where there deliberately is no review row.
    pub review_id: Option<&'a str>,
    /// kp's three-valued backbone verdict behind the decision, when the path
    /// that decided had one. `None` is written into the holder's memory as
    /// *no verdict recorded* — never as a pass.
    pub verdict: Option<&'a str>,
    /// The backbone rules that had no reading. Carried verbatim into the
    /// memory row rather than summarised into a count: an `incomplete` verdict
    /// is only actionable if the holder can see WHAT was not measured.
    pub unmeasured: &'a [String],
}

/// **The carry-out.** Apply an already-taken App master probation decision to
/// the autopilot mode, the mandate record, the cadence triggers and kp — and
/// nothing else. Returns `false` only when the mandate record is gone, i.e.
/// when there was nothing to apply the decision to.
///
/// Both decision paths reach this one function:
///
/// * [`react_to_app_master_probation`] — a human answered a review card;
/// * `engine::app_master_probation::headless_probation_sweep` — the headless
///   bridge decided, either from a raised review or (for a persona that has
///   never executed, and so can never anchor one) from the backbone directly.
///
/// Which is the point of it existing: the mode changes *who decides*, never
/// *what a decision does*.
///
/// | decision | autopilot | mandate record | kp lifecycle |
/// | --- | --- | --- | --- |
/// | activated | `suggest` → `full` | decided `activated` | `probation_review {activated}` |
/// | extended | unchanged (`suggest`) | window +30 days, NOT decided | `probation_review {extended}` |
/// | retired | → `off`, cadence triggers disabled | decided `retired` | `probation_review {retired}` |
pub(crate) fn apply_app_master_probation_decision(
    state: &State<'_, Arc<AppState>>,
    carry: ProbationCarryOut<'_>,
) -> bool {
    use crate::engine::app_master_probation as probation;

    let ProbationCarryOut {
        project_id,
        decision,
        note,
        headless_incomplete_streak,
        review_id,
        verdict,
        unmeasured,
    } = carry;

    let Some(mut record) =
        personas_engine::responsibility::mandate_for_project_or_none(&state.db, project_id)
    else {
        tracing::warn!(
            review_id,
            project_id,
            "app_master: probation decided but the mandate record is gone; nothing to apply"
        );
        return false;
    };

    let now = chrono::Utc::now();
    let mode = match decision {
        "activated" => Some(personas_engine::autopilot::AutopilotMode::Full),
        "retired" => Some(personas_engine::autopilot::AutopilotMode::Off),
        // Extending changes the clock, not the autonomy: the App master keeps
        // proposing on `suggest` for another window. Flipping the mode here
        // would make "give it more time" mean "give it more power".
        _ => None,
    };
    if let Some(mode) = mode {
        let key = personas_engine::autopilot::setting_key(project_id);
        if let Err(e) = crate::db::repos::core::settings::set(&state.db, &key, mode.as_str()) {
            tracing::error!(
                review_id, project_id, error = %e,
                "app_master: probation decided `{decision}` but the autopilot mode could NOT be \
                 changed — the project keeps its previous mode"
            );
        }
    }
    if decision == "retired" {
        disable_app_master_triggers(state, &record.persona_id);
        // A retired hire is not one kp may keep dispatching work to: the key
        // that hired it loses `personas:execute:persona:<id>` (bridge doc
        // §10.8). Best-effort and idempotent — it logs its own failures.
        personas_engine::kp_execute_grant::revoke_on_retire(
            &state.db,
            &state.user_db,
            &record.persona_id,
        );
    }

    match decision {
        "extended" => {
            record.probation_ends_at =
                (now + chrono::Duration::days(probation::EXTEND_DAYS)).to_rfc3339();
            // Cleared so the tick raises a FRESH packet when the new window
            // closes; `probation_decided_at` stays None because extending is
            // explicitly not a decision.
            record.probation_review_id = None;
        }
        _ => {
            record.probation_decided_at = Some(now.to_rfc3339());
            record.probation_decision = Some(decision.to_string());
        }
    }
    // Written HERE rather than by the caller: this function reloads the mandate
    // record, so a streak stamped before the call would be silently clobbered
    // by the write below.
    if let Some(streak) = headless_incomplete_streak {
        record.headless_incomplete_streak = streak;
    }
    if let Err(e) = personas_engine::responsibility::store_mandate_record(&state.db, &record) {
        tracing::error!(
            review_id, project_id, error = %e,
            "app_master: could not record the probation decision on the mandate"
        );
    }

    // What this decision taught the holder (App master §8.2 — episodic
    // capture). ONE write site covers BOTH decision paths: the human's click
    // reaches it through `react_to_app_master_probation`, and the headless
    // anchorless sweep calls this function directly — which is exactly why the
    // carry-out exists.
    //
    // Governance: `learned`, importance 4, tagged `probation`. Nothing here
    // writes `core`, nothing writes a `preference` about the reviewer, and the
    // row records what was decided — never what is henceforth permitted.
    remember_probation_decision(
        &state.db,
        &record.persona_id,
        project_id,
        decision,
        verdict,
        unmeasured,
    );

    // Tell kp. Best-effort and never blocking, like every other kp push.
    if let Ok(persona) = crate::db::repos::core::personas::get_by_id(&state.db, &record.persona_id)
    {
        if let Some(link) = persona.parsed_design_context().kp_link {
            let note = note.unwrap_or_else(|| match decision {
                "extended" => format!(
                    "probation extended by {} days; autopilot stays on `suggest`",
                    probation::EXTEND_DAYS
                ),
                "retired" => "retired at probation review; autopilot off and cadence \
                              triggers disabled"
                    .to_string(),
                _ => "activated at probation review; autopilot suggest → full".to_string(),
            });
            crate::engine::kp_reporter::push_probation_review(
                &link,
                &record.persona_id,
                &persona.name,
                decision,
                &note,
            );
        }
    }
    tracing::info!(
        review_id,
        project_id,
        persona_id = %record.persona_id,
        decision,
        anchor = if review_id.is_some() {
            personas_engine::headless::ANCHOR_REVIEW
        } else {
            personas_engine::headless::ANCHOR_NONE
        },
        "app_master: applied the probation decision"
    );
    true
}

/// Write one probation decision into the holder's own memory.
///
/// A probation verdict is the most consequential thing that happens to a
/// tenure, and before this it existed only in a log line, a mandate field and a
/// kp lifecycle push — none of which the App master's next prompt can read. The
/// row is deliberately singular and factual: decision, verdict, and the list of
/// backbone rules that had **no reading** (a coverage gap is not a zero).
///
/// Best-effort: the mandate record is the record of truth for the decision, and
/// a memory that cannot be written must not stop one being applied.
fn remember_probation_decision(
    pool: &crate::db::DbPool,
    persona_id: &str,
    project_id: &str,
    decision: &str,
    verdict: Option<&str>,
    unmeasured: &[String],
) {
    // The project's name if it is readable, else its id — never a blank.
    let project_name = crate::db::repos::dev_tools::get_project_by_id(pool, project_id)
        .map(|p| p.name)
        .unwrap_or_else(|_| project_id.to_string());
    let draft = personas_engine::app_master_memory::probation_memory_row(
        &project_name,
        decision,
        verdict,
        unmeasured,
    );
    let input = crate::db::models::CreatePersonaMemoryInput {
        persona_id: persona_id.to_string(),
        title: draft.title,
        content: draft.content,
        category: Some(draft.category.to_string()),
        source_execution_id: None,
        importance: Some(draft.importance),
        tags: Some(crate::db::models::Json(draft.tags)),
        use_case_id: None,
    };
    match crate::db::repos::core::memories::batch_create(pool, vec![input]) {
        Ok(r) if r.inserted == 0 => tracing::debug!(
            persona_id,
            project_id,
            "app_master: probation memory was skipped (duplicate or invalid)"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            persona_id, project_id, error = %e,
            "app_master: could not record the probation decision in the holder's memory"
        ),
    }
}

/// Disable a retired App master's cadence triggers so it genuinely stops
/// waking up. Nothing is deleted — the wiring stays inspectable, and re-enabling
/// is one toggle if the retirement is reconsidered.
fn disable_app_master_triggers(state: &State<'_, Arc<AppState>>, persona_id: &str) {
    use crate::db::repos::resources::triggers as trigger_repo;
    match trigger_repo::get_by_persona_id(&state.db, persona_id) {
        Ok(triggers) => {
            for t in triggers.iter().filter(|t| t.enabled) {
                if let Err(e) = trigger_repo::set_enabled(&state.db, &t.id, false) {
                    tracing::warn!(
                        persona_id, trigger_id = %t.id, error = %e,
                        "app_master: could not disable a retired App master's trigger — it may \
                         still fire"
                    );
                }
            }
        }
        Err(e) => tracing::warn!(
            persona_id, error = %e,
            "app_master: could not read triggers to disable on retirement"
        ),
    }
}

/// Resume-loop reaction (Phase 1). On an APPROVAL whose review links a team step
/// that is genuinely held (assignment `awaiting_review`/`paused` + step
/// `failed`), reset+re-run the step via the orchestrator's retry primitive so
/// the blocked assignment advances. Advisory reviews (no link, or the run
/// already moved on) are a safe no-op. Best-effort: failures are logged.
///
/// Conservative by design: only approve/resolve resume; reject is recorded but
/// does not auto-abort (that mapping is a later increment). Called from both the
/// user path (here) and Athena's `execute_resolve_human_review`.
/// Returns `true` if it took the held-resume path (so callers like Phase 4's
/// action dispatch can avoid double-running the work).
pub(crate) fn react_to_review_decision(
    state: &State<'_, Arc<AppState>>,
    app: &tauri::AppHandle,
    review: &crate::db::models::PersonaManualReview,
) -> bool {
    use crate::db::models::ManualReviewStatus;
    if !matches!(
        review.status,
        ManualReviewStatus::Approved | ManualReviewStatus::Resolved
    ) {
        return false;
    }
    let Some(assignment_id) = review.assignment_id.clone() else {
        return false; // advisory review — not linked to a team assignment
    };

    // GAP 2 fix: resume the assignment's ACTUAL blocking step(s), not the
    // review's linked step (the linked step is the one whose run emitted the
    // review — typically `done`; the blocker is a DIFFERENT `failed` step). Only
    // act when the assignment is genuinely held (awaiting_review / paused).
    let (asg_held, failed_steps): (bool, Vec<String>) = match state.db.get() {
        Ok(conn) => {
            let held = conn
                .query_row(
                    "SELECT 1 FROM team_assignments
                     WHERE id = ?1 AND status IN ('awaiting_review','paused') LIMIT 1",
                    rusqlite::params![assignment_id],
                    |_| Ok(()),
                )
                .is_ok();
            let mut steps = Vec::new();
            if held {
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT id FROM team_assignment_steps WHERE assignment_id = ?1 AND status = 'failed'",
                ) {
                    if let Ok(rows) = stmt.query_map(rusqlite::params![assignment_id], |r| r.get::<_, String>(0)) {
                        steps.extend(rows.flatten());
                    }
                }
            }
            (held, steps)
        }
        Err(_) => (false, Vec::new()),
    };
    if !asg_held {
        tracing::debug!(review_id = %review.id, "review linked an assignment that is not held — no resume");
        return false;
    }

    let pool = Arc::new(state.db.clone());
    let engine = state.engine.clone();
    let embedding_manager = crate::commands::teams::assignments::embedding_manager_for_state(state);
    if failed_steps.is_empty() {
        // Held but no failed step (a soft-pause / gate hold) — re-spawn the tick
        // loop so the assignment advances from its current step states.
        crate::engine::team_assignment_orchestrator::resume_assignment(
            pool,
            app.clone(),
            engine,
            embedding_manager,
            assignment_id.clone(),
        );
        tracing::info!(review_id = %review.id, assignment_id = %assignment_id, "Resumed held assignment (no failed step) on review approval");
    } else {
        match crate::engine::team_assignment_orchestrator::auto_resume_retryable_steps(
            pool,
            app.clone(),
            engine,
            embedding_manager,
            &assignment_id,
            &failed_steps,
        ) {
            Ok(()) => tracing::info!(
                review_id = %review.id, assignment_id = %assignment_id, steps = failed_steps.len(),
                "Resumed blocked team step(s) on review approval"
            ),
            Err(e) => tracing::warn!(
                review_id = %review.id, error = %e,
                "Failed to resume blocked steps on review approval"
            ),
        }
    }
    true // took the held-resume path → caller skips the detached carry-out run
}

/// Suggested-action labels that ARE a "no". A review's `suggested_actions` is
/// a bare list of label strings with no typed verdict beside them, and the
/// app's own design prompts tell personas to offer `["Approve", "Reject",
/// "Edit"]` — so the label is the only signal. Matched against the WHOLE
/// trimmed, case-folded label, never a substring: "Reject and escalate to
/// legal" is a branch to carry out, not a verdict.
const REJECT_ACTION_LABELS: &[&str] = &["reject", "deny", "decline"];
/// Suggested-action labels that are a bare "yes" with nothing to carry out.
const APPROVE_ACTION_LABELS: &[&str] = &["approve"];

/// What choosing one suggested action means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChosenAction {
    /// A verdict word for "no": recorded as a rejection, nothing is run or resumed.
    Reject,
    /// A verdict word for "yes": recorded as a plain approval (the Approve
    /// button's path), with no follow-up run told to "carry out: Approve".
    Approve,
    /// Any other branch: an approval whose action a follow-up run carries out.
    CarryOut,
}

fn classify_chosen_action(action: &str) -> ChosenAction {
    let label = action.trim().to_lowercase();
    if REJECT_ACTION_LABELS.contains(&label.as_str()) {
        ChosenAction::Reject
    } else if APPROVE_ACTION_LABELS.contains(&label.as_str()) {
        ChosenAction::Approve
    } else {
        ChosenAction::CarryOut
    }
}

/// The database half of [`dispatch_review_action`]: the status the chosen
/// action means, written through the chokepoint (which also writes the one
/// learned memory), with the chosen label kept as the reviewer note.
fn record_chosen_action(
    pool: &crate::db::DbPool,
    review_id: &str,
    action: &str,
) -> Result<(PersonaManualReview, Option<LearnedMemoryRef>, ChosenAction), AppError> {
    let chosen = classify_chosen_action(action);
    let status = match chosen {
        ChosenAction::Reject => crate::db::models::ManualReviewStatus::Rejected,
        ChosenAction::Approve | ChosenAction::CarryOut => {
            crate::db::models::ManualReviewStatus::Approved
        }
    };
    let (review, learned) = manual_repo::update_status_returning(
        pool,
        review_id,
        status,
        Some(format!("Chose action: {action}")),
    )?;
    Ok((review, learned, chosen))
}

/// Phase 4 — resolve a review by CHOOSING a suggested action, then DISPATCH a
/// follow-up persona run to carry it out. This is what makes an advisory
/// approval *do something*: the chosen branch is recorded (reviewer_notes →
/// the `review_decision` event + the learning memory) and — unless the review
/// gated a held team step that was just resumed instead — the persona is re-run
/// with the chosen action as its task. Best-effort dispatch: a spawn failure is
/// logged, never propagated (the resolution itself already succeeded).
///
/// A chosen label that is itself a verdict word ([`REJECT_ACTION_LABELS`],
/// [`APPROVE_ACTION_LABELS`]) is recorded as that verdict and reacts like the
/// plain Approve / Reject pair, with no follow-up run.
#[tauri::command]
pub async fn dispatch_review_action(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    review_id: String,
    action: String,
) -> Result<PersonaManualReview, AppError> {
    require_auth_sync(&state)?;
    // The review comes back from the decision's own UPDATE ... RETURNING, so a
    // failed re-read can no longer skip the side effects of a committed decision.
    let (review, learned, chosen) = record_chosen_action(&state.db, &review_id, &action)?;

    // A branch labelled "Reject" (or "Approve") is the verdict itself, not work
    // to carry out: it reacts exactly like the plain Reject / Approve pair, so
    // a "no" never resumes a held team step or starts a follow-up run.
    if chosen != ChosenAction::CarryOut {
        react_to_recorded_resolution(&state, &app, &review, learned);
        return Ok(review);
    }

    // Surface the resolution exactly like the plain path (Phase 2 toast + bus).
    let _ = app.emit(
        event_name::MANUAL_REVIEW_RESOLVED,
        ManualReviewResolvedEvent {
            review_id: review.id.clone(),
            execution_id: review.execution_id.clone(),
            persona_id: review.persona_id.clone(),
            status: review.status.as_str().to_string(),
            learned,
        },
    );
    publish_review_decision(&state.db, &app, &review);

    // GAP 3: surface the decision in the source persona's team channel.
    bridge_review_decision_to_channel(&state, &review);
    // GAP 5: mark the human decision on the linked goal timeline.
    record_review_goal_signal(&state, &review);

    // App master probation (P4): the chosen action IS the decision, and applying
    // it (autopilot mode + mandate record + the kp lifecycle push) is the whole
    // carry-out. Dispatching a follow-up run here would tell the App master to
    // "carry out" its own activation or retirement, which is not its call to
    // make — so this short-circuits both the resume-loop and the run below.
    if react_to_app_master_probation(&state, &review, Some(action.as_str()), None) {
        return Ok(review);
    }

    // App Master operator ask: the chosen action IS the decision, and for an
    // `accept_ideas` ask applying it to the backlog is the whole carry-out.
    if react_to_app_master_ask(&state, &review, Some(action.as_str())) {
        return Ok(review);
    }

    // If this gated a held team step, resuming IS carrying out the action — don't
    // also spawn a standalone run. Otherwise dispatch a follow-up persona run.
    let resumed = react_to_review_decision(&state, &app, &review);
    if !resumed {
        let task = format!(
            "A human reviewed your item \"{}\" and chose this action: \"{}\".{} Carry out the chosen action now and report what you did.",
            review.title,
            action,
            review
                .description
                .as_deref()
                .map(|d| format!(" Original context: {d}"))
                .unwrap_or_default(),
        );
        match crate::commands::execution::executions::execute_persona_inner(
            &state,
            app.clone(),
            review.persona_id.clone(),
            None,
            Some(task),
            review.use_case_id.clone(),
            None,
            None,
            false,
        )
        .await
        {
            Ok(exec) => tracing::info!(
                review_id = %review.id, persona_id = %review.persona_id, exec_id = %exec.id,
                "Dispatched follow-up run from chosen review action"
            ),
            Err(e) => {
                // GAP 1 fix: the carry-out run could not start (commonly the
                // persona is `needs_credentials`). Do NOT swallow — surface it
                // so the user knows their approval was recorded but the action
                // wasn't carried out, and why.
                tracing::warn!(
                    review_id = %review.id, error = %e,
                    "Could not dispatch follow-up run from review action — surfacing to user"
                );
                let persona_name: Option<String> = state.db.get().ok().and_then(|conn| {
                    conn.query_row(
                        "SELECT name FROM personas WHERE id = ?1",
                        rusqlite::params![review.persona_id],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                });
                // A real blocker → an INCIDENT (not a transient toast). Lands in
                // the Incidents inbox AND — because it's attributed to the
                // persona — gets surfaced in that persona's run context under
                // "known incidents to avoid" (runner/team_context.rs
                // gather_open_incidents), so future runs don't burn tokens
                // re-attempting blocked work until the user clears it. Deduped
                // by (source_table, source_id=review.id).
                let reason = e.to_string();
                let kind = if reason.to_lowercase().contains("credential") {
                    "missing_credential"
                } else {
                    "blocked_dependency"
                };
                let _ = crate::db::repos::execution::audit_incidents::promote(
                    &state.db,
                    crate::db::models::CreateAuditIncidentInput {
                        source_table: "review_dispatch".to_string(),
                        source_id: review.id.clone(),
                        persona_id: Some(review.persona_id.clone()),
                        persona_name: persona_name.clone(),
                        execution_id: review.execution_id.clone(),
                        severity: "high".to_string(),
                        kind: kind.to_string(),
                        title: format!("Couldn't carry out approved action: {}", review.title),
                        detail: Some(format!(
                            "The human approved \"{action}\" but the follow-up run could not start: {reason}"
                        )),
                    },
                );
                // The bell notification (frontend turns this into a persistent
                // Notification-Center entry deep-linking to the Incidents inbox).
                let _ = app.emit(
                    event_name::REVIEW_DISPATCH_BLOCKED,
                    ReviewDispatchBlockedEvent {
                        review_id: review.id.clone(),
                        persona_id: review.persona_id.clone(),
                        persona_name,
                        action: action.clone(),
                        reason,
                    },
                );
            }
        }
    }

    Ok(review)
}

/// GAP 3 — bridge a resolved review's decision into the source persona's team
/// channel, so the human's call is VISIBLE to the team (the #1 expected
/// reaction). Posts a `user`-authored line ("🧑 Human approved …") that the
/// team's next step injects, mirroring `director::bridge_verdicts_to_channel`.
/// No-op for solo personas (no `home_team_id`). Best-effort.
pub(crate) fn bridge_review_decision_to_channel(
    state: &State<'_, Arc<AppState>>,
    review: &crate::db::models::PersonaManualReview,
) {
    let team_id: Option<String> = state.db.get().ok().and_then(|conn| {
        conn.query_row(
            "SELECT home_team_id FROM personas WHERE id = ?1",
            rusqlite::params![review.persona_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
    });
    let Some(team_id) = team_id.filter(|s| !s.is_empty()) else {
        return; // solo persona — no team channel to post into
    };
    let verdict = review.status.as_str();
    let notes = review
        .reviewer_notes
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    let body = format!(
        "🧑 Human {verdict} the review \"{}\"{}.",
        review.title,
        notes.map(|n| format!(" — {n}")).unwrap_or_default(),
    );
    if let Err(e) = crate::db::repos::resources::team_channel::create(
        &state.db,
        CreateChannelMessageInput {
            team_id,
            author_kind: "user".into(),
            author_id: None,
            body,
            addressed_to: None,
            reply_to: None,
            assignment_id: review.assignment_id.clone(),
            consumer: Some("inject".into()),
        },
    ) {
        tracing::warn!(review_id = %review.id, error = %e, "failed to bridge review decision to team channel");
    }
}

/// GAP 5 — goal management. When a resolved review's assignment is linked to a
/// goal, record an immediate `dev_goal_signal` so the goal timeline reflects
/// the human's call the moment it's made ("human approved/rejected X"). The
/// actual progress advance still flows through the existing
/// orchestrator → `apply_resolved_goal_progress` loop when the (now-resumed,
/// per GAP 2) assignment completes — this is the *immediate* marker on top.
/// No-op for reviews not tied to a goal-bearing assignment. Best-effort.
pub(crate) fn record_review_goal_signal(
    state: &State<'_, Arc<AppState>>,
    review: &crate::db::models::PersonaManualReview,
) {
    use crate::db::models::ManualReviewStatus;
    let Some(assignment_id) = review.assignment_id.as_deref() else {
        return;
    };
    let goal_id: Option<String> = state.db.get().ok().and_then(|conn| {
        conn.query_row(
            "SELECT goal_id FROM team_assignments WHERE id = ?1",
            rusqlite::params![assignment_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
    });
    let Some(goal_id) = goal_id.filter(|s| !s.is_empty()) else {
        return; // assignment isn't tied to a goal
    };
    let signal_type = match review.status {
        ManualReviewStatus::Approved => "human_review_approved",
        ManualReviewStatus::Rejected => "human_review_rejected",
        _ => "human_review_resolved",
    };
    if let Err(e) = crate::db::repos::dev_tools::create_goal_signal(
        &state.db,
        &goal_id,
        signal_type,
        Some(&review.id),
        None, // timeline marker, not a progress delta — completion advances progress
        Some(&review.title),
    ) {
        tracing::warn!(review_id = %review.id, error = %e, "failed to record review goal signal");
    }
}

/// Publish a `review_decision.{status}` event to the persona event bus so
/// downstream personas can subscribe to human-review outcomes.
///
/// Called by BOTH review-resolution paths — `update_manual_review_status`
/// (user-driven, this file) and Athena's `execute_resolve_human_review`
/// (companion-driven, `commands/companion/approvals.rs`) — so the bus signal is
/// identical no matter who resolved the review. Best-effort: a publish failure
/// is logged, never propagated (the resolution itself already succeeded).
///
/// Event names are registered for discoverability in
/// `engine::event_registry` as `REVIEW_DECISION_{APPROVED,REJECTED,RESOLVED}`.
pub(crate) fn publish_review_decision(
    pool: &crate::db::DbPool,
    app: &tauri::AppHandle,
    review: &crate::db::models::PersonaManualReview,
) {
    let event_type = format!("review_decision.{}", review.status.as_str());
    match event_repo::publish(
        pool,
        CreatePersonaEventInput {
            event_type: event_type.clone(),
            source_type: "manual_review".into(),
            source_id: Some(review.id.clone()),
            target_persona_id: Some(review.persona_id.clone()),
            payload: Some(
                json!({
                    "review_id": review.id,
                    "execution_id": review.execution_id,
                    "persona_id": review.persona_id,
                    "title": review.title,
                    "decision": review.status.as_str(),
                    "reviewer_notes": review.reviewer_notes,
                    "context_data": review.context_data,
                })
                .to_string(),
            ),
            project_id: None,
            use_case_id: None,
        },
    ) {
        Ok(event) => {
            emit_event_bus(app, &event);
            tracing::info!(
                review_id = %review.id,
                event_type = %event_type,
                event_id = %event.id,
                "Published review decision to event bus"
            );
        }
        Err(e) => {
            tracing::warn!(
                review_id = %review.id,
                error = %e,
                "Failed to publish review decision to event bus"
            );
        }
    }
}

#[tauri::command]
pub fn get_pending_review_count(
    state: State<'_, Arc<AppState>>,
    persona_id: Option<String>,
) -> Result<i64, AppError> {
    require_auth_sync(&state)?;
    manual_repo::get_pending_count(&state.db, persona_id.as_deref())
}

// -- Review Message Commands (Conversational Thread) ----------

#[tauri::command]
pub fn list_review_messages(
    state: State<'_, Arc<AppState>>,
    review_id: String,
) -> Result<Vec<ReviewMessage>, AppError> {
    require_auth_sync(&state)?;
    manual_repo::list_messages(&state.db, &review_id)
}

#[tauri::command]
pub fn add_review_message(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    review_id: String,
    role: String,
    content: String,
    metadata: Option<String>,
) -> Result<ReviewMessage, AppError> {
    require_auth_sync(&state)?;
    let msg = manual_repo::create_message(
        &state.db,
        CreateReviewMessageInput {
            review_id: review_id.clone(),
            role,
            content,
            metadata,
        },
    )?;

    let _ = app.emit(event_name::REVIEW_MESSAGE_ADDED, &msg);
    Ok(msg)
}

// -- Dev Seed: create a mock manual review --------------------
// pending: consumed by the debug-only body of `seed_mock_manual_review`,
// which IS registered in invoke_handler; `#[allow(dead_code)]` only covers
// the release build, where that body is compiled out.

#[allow(dead_code)]
const MOCK_TITLES: &[&str] = &[
    "Verify email notification content before sending",
    "Review generated API response schema",
    "Confirm financial transaction amount",
    "Approve customer data export request",
    "Check auto-generated report accuracy",
    "Validate pipeline output format",
    "Review suggested configuration changes",
    "Confirm deletion of stale records",
];

#[allow(dead_code)]
const MOCK_DESCRIPTIONS: &[&str] = &[
    "The generated output contains customer-facing content that should be reviewed for tone and accuracy before delivery.",
    "This action involves modifying production data. Please verify the changes are correct before approving.",
    "Automated analysis detected a potential anomaly in the results. Human review recommended.",
    "The agent produced an output that exceeds the expected confidence threshold. Manual verification suggested.",
    "A scheduled task completed with warnings. Please review the output and decide whether to proceed.",
];

#[allow(dead_code)]
const MOCK_SEVERITIES: &[&str] = &["info", "warning", "critical"];

#[allow(dead_code)]
const MOCK_ACTIONS: &[&str] = &[
    r#"["Approve and send","Edit content first","Reject and regenerate"]"#,
    r#"["Accept changes","Request revision","Escalate to admin"]"#,
    r#"["Confirm","Skip this step","Add manual override"]"#,
];

#[allow(dead_code)]
const MOCK_CONTEXT: &[&str] = &[
    r#"{"source":"email-pipeline","recipients":3,"confidence":0.87}"#,
    r#"{"records_affected":42,"estimated_cost":"$12.50","region":"us-east-1"}"#,
    r#"{"model":"claude-sonnet-4-5-20250514","tokens_used":1580,"latency_ms":2340}"#,
    r#"{"trigger":"cron-daily","last_success":"2026-03-06T08:00:00Z","retry_count":0}"#,
];

#[tauri::command]
pub fn seed_mock_manual_review(
    state: State<'_, Arc<AppState>>,
) -> Result<PersonaManualReview, AppError> {
    require_auth_sync(&state)?;

    #[cfg(not(debug_assertions))]
    {
        return Err(AppError::Validation(
            "seed_mock_manual_review is only available in debug builds".into(),
        ));
    }

    #[cfg(debug_assertions)]
    {
        // Pick a random persona (or use a fallback id)
        let personas = persona_repo::get_all(&state.db)?;
        let idx =
            (chrono::Utc::now().timestamp_millis() as usize) % std::cmp::max(personas.len(), 1);

        let persona_id = personas
            .get(idx)
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "mock-persona".to_string());

        // Create a dummy execution id
        let execution_id = format!("mock-exec-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        let t = chrono::Utc::now().timestamp_millis() as usize;
        let title = MOCK_TITLES[t % MOCK_TITLES.len()].to_string();
        let description = Some(MOCK_DESCRIPTIONS[t % MOCK_DESCRIPTIONS.len()].to_string());
        let sev = MOCK_SEVERITIES[t % MOCK_SEVERITIES.len()].to_string();
        let suggested_actions = Some(MOCK_ACTIONS[t % MOCK_ACTIONS.len()].to_string());
        let context_data = Some(MOCK_CONTEXT[t % MOCK_CONTEXT.len()].to_string());

        // Insert directly -- disable FK checks for dev seed (execution_id is fake)
        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let conn = state.db.get()?;
        let result = {
            let _fk_guard = crate::db::FkDisabledGuard::new(&conn)?;
            conn.execute(
                "INSERT INTO persona_manual_reviews
                 (id, execution_id, persona_id, title, description, severity, status,
                  context_data, suggested_actions, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8, ?9, ?9)",
                rusqlite::params![
                    id,
                    execution_id,
                    persona_id,
                    title,
                    description,
                    sev,
                    context_data,
                    suggested_actions,
                    now
                ],
            )
        }; // _fk_guard dropped here → FK restored
        result?;

        manual_repo::get_by_id(&state.db, &id)
    }
}

/// Backfill categories for all reviews that currently have `category = NULL`.
/// Uses the `infer_template_category` function to derive a category from
/// the instruction text and connector names.  Returns the count of updated rows.
#[tauri::command]
pub async fn backfill_review_categories(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, AppError> {
    require_auth_sync(&state)?;
    let state = state.inner().clone();
    crate::commands::blocking::run_blocking("backfill_review_categories", move || {
        backfill_review_categories_blocking(&state)
    })
    .await
}

fn backfill_review_categories_blocking(
    state: &Arc<AppState>,
) -> Result<serde_json::Value, AppError> {
    let uncategorized = repo::get_uncategorized_reviews(&state.db)?;
    let mut updated = 0i64;

    for (id, instruction, connectors_used) in &uncategorized {
        let category = infer_template_category(instruction, connectors_used.as_deref());
        if let Err(e) = repo::update_review_category(&state.db, id, &category) {
            tracing::warn!(id = %id, error = %e, "Failed to backfill category");
        } else {
            updated += 1;
        }
    }

    tracing::info!(
        total = uncategorized.len(),
        updated = updated,
        "Backfilled review categories"
    );
    Ok(serde_json::json!({ "total": uncategorized.len(), "updated": updated }))
}

/// Backfill `service_flow` for all reviews whose design_result is missing it
/// or has it in the legacy string-array format.
/// Converts `["Slack", "GitHub"]` -> `[{ connector_name: "slack", action_label: "Slack", order: 0 }, ...]`
/// and derives from `suggested_connectors` when no service_flow exists at all.
#[tauri::command]
pub async fn backfill_service_flow(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, AppError> {
    require_auth_sync(&state)?;
    let state = state.inner().clone();
    crate::commands::blocking::run_blocking("backfill_service_flow", move || {
        backfill_service_flow_blocking(&state)
    })
    .await
}

fn backfill_service_flow_blocking(state: &Arc<AppState>) -> Result<serde_json::Value, AppError> {
    let reviews = repo::get_reviews_with_design_result(&state.db)?;
    let mut updated = 0i64;
    let mut skipped = 0i64;

    for (id, design_result_json) in &reviews {
        let mut result: serde_json::Value = match serde_json::from_str(design_result_json) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let obj = match result.as_object_mut() {
            Some(o) => o,
            None => continue,
        };

        // Check current service_flow state
        let needs_backfill = match obj.get("service_flow") {
            None => true,
            Some(serde_json::Value::Null) => true,
            Some(serde_json::Value::Array(arr)) if arr.is_empty() => true,
            Some(serde_json::Value::Array(arr)) => {
                // Check if it's the old string[] format
                arr.first().is_some_and(|v| v.is_string())
            }
            _ => false,
        };

        if !needs_backfill {
            skipped += 1;
            continue;
        }

        // Build new service_flow
        let new_flow: Vec<serde_json::Value> = match obj.get("service_flow") {
            Some(serde_json::Value::Array(arr)) if !arr.is_empty() && arr[0].is_string() => {
                // Convert old string[] format
                arr.iter()
                    .enumerate()
                    .filter_map(|(i, v)| {
                        v.as_str().map(|name| {
                            json!({
                                "connector_name": name.to_lowercase().replace(' ', "_"),
                                "action_label": name.to_string(),
                                "order": i
                            })
                        })
                    })
                    .collect()
            }
            _ => {
                // Derive from suggested_connectors
                match obj.get("suggested_connectors").and_then(|v| v.as_array()) {
                    Some(connectors) => connectors
                        .iter()
                        .enumerate()
                        .filter_map(|(i, c)| {
                            let name = c.get("name").and_then(|v| v.as_str())?;
                            let label = c.get("role").and_then(|v| v.as_str()).unwrap_or(name);
                            Some(json!({
                                "connector_name": name,
                                "action_label": label.to_string(),
                                "order": i
                            }))
                        })
                        .collect(),
                    None => continue,
                }
            }
        };

        if new_flow.is_empty() {
            continue;
        }

        obj.insert(
            "service_flow".to_string(),
            serde_json::Value::Array(new_flow),
        );

        let updated_json = match serde_json::to_string(&result) {
            Ok(j) => j,
            Err(_) => continue,
        };

        if let Err(e) = repo::update_review_design_result(&state.db, id, &updated_json) {
            tracing::warn!(id = %id, error = %e, "Failed to backfill service_flow");
        } else {
            updated += 1;
        }
    }

    tracing::info!(
        total = reviews.len(),
        updated = updated,
        skipped = skipped,
        "Backfilled service_flow"
    );
    Ok(json!({ "total": reviews.len(), "updated": updated, "skipped": skipped }))
}

/// Backfill `related_tools` for each `suggested_connector` that is missing it.
/// Matches tools from `suggested_tools` to connectors using name-prefix heuristic:
/// e.g. tool `slack_send_message` matches connector `slack`.
#[tauri::command]
pub async fn backfill_related_tools(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, AppError> {
    require_auth_sync(&state)?;
    let state = state.inner().clone();
    crate::commands::blocking::run_blocking("backfill_related_tools", move || {
        backfill_related_tools_blocking(&state)
    })
    .await
}

fn backfill_related_tools_blocking(state: &Arc<AppState>) -> Result<serde_json::Value, AppError> {
    let reviews = repo::get_reviews_with_design_result(&state.db)?;
    let mut updated = 0i64;
    let mut skipped = 0i64;

    for (id, design_result_json) in &reviews {
        let mut result: serde_json::Value = match serde_json::from_str(design_result_json) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let obj = match result.as_object_mut() {
            Some(o) => o,
            None => continue,
        };

        // Collect all suggested_tools for matching
        let all_tools: Vec<String> = obj
            .get("suggested_tools")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        if all_tools.is_empty() {
            skipped += 1;
            continue;
        }

        // Check if any connector is missing related_tools
        let connectors = match obj.get("suggested_connectors").and_then(|v| v.as_array()) {
            Some(arr) => arr.clone(),
            None => {
                skipped += 1;
                continue;
            }
        };

        let any_missing = connectors.iter().any(|c| match c.get("related_tools") {
            None | Some(serde_json::Value::Null) => true,
            Some(serde_json::Value::Array(arr)) if arr.is_empty() => true,
            _ => false,
        });

        if !any_missing {
            skipped += 1;
            continue;
        }

        // Build enriched connectors
        let mut enriched_connectors = connectors;
        for conn in enriched_connectors.iter_mut() {
            let needs_fill = match conn.get("related_tools") {
                None | Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::Array(arr)) if arr.is_empty() => true,
                _ => false,
            };

            if !needs_fill {
                continue;
            }

            let connector_name = match conn.get("name").and_then(|v| v.as_str()) {
                Some(n) => n.to_lowercase(),
                None => continue,
            };

            // Match tools whose name starts with or contains the connector name
            let matched: Vec<serde_json::Value> = all_tools
                .iter()
                .filter(|tool| {
                    let t = tool.to_lowercase();
                    t.starts_with(&connector_name)
                        || t.starts_with(&format!("{connector_name}_"))
                        || t.contains(&format!("_{connector_name}_"))
                })
                .map(|t| serde_json::Value::String(t.clone()))
                .collect();

            if !matched.is_empty() {
                if let Some(obj) = conn.as_object_mut() {
                    obj.insert(
                        "related_tools".to_string(),
                        serde_json::Value::Array(matched),
                    );
                }
            }
        }

        obj.insert(
            "suggested_connectors".to_string(),
            serde_json::Value::Array(enriched_connectors),
        );

        let updated_json = match serde_json::to_string(&result) {
            Ok(j) => j,
            Err(_) => continue,
        };

        if let Err(e) = repo::update_review_design_result(&state.db, id, &updated_json) {
            tracing::warn!(id = %id, error = %e, "Failed to backfill related_tools");
        } else {
            updated += 1;
        }
    }

    tracing::info!(
        total = reviews.len(),
        updated = updated,
        skipped = skipped,
        "Backfilled related_tools"
    );
    Ok(json!({ "total": reviews.len(), "updated": updated, "skipped": skipped }))
}

#[tauri::command]
pub fn import_design_review(
    state: State<'_, Arc<AppState>>,
    input: serde_json::Value,
) -> Result<PersonaDesignReview, AppError> {
    require_auth_sync(&state)?;
    let import_input: ImportDesignReviewInput = serde_json::from_value(input)
        .map_err(|e| AppError::Validation(format!("Invalid design review input: {e}")))?;
    let mut review_input: CreateDesignReviewInput = import_input.into();
    // Auto-categorize if no category was provided
    if review_input.category.is_none() {
        review_input.category = Some(infer_template_category(
            &review_input.instruction,
            review_input.connectors_used.as_deref(),
        ));
    }
    repo::create_review(&state.db, &review_input)
}

#[tauri::command]
pub fn batch_import_design_reviews(
    state: State<'_, Arc<AppState>>,
    inputs: Vec<serde_json::Value>,
) -> Result<u32, AppError> {
    require_auth_sync(&state)?;
    let mut review_inputs = Vec::with_capacity(inputs.len());
    for input in inputs {
        let import_input: ImportDesignReviewInput = serde_json::from_value(input)
            .map_err(|e| AppError::Validation(format!("Invalid design review input: {e}")))?;
        let mut review_input: CreateDesignReviewInput = import_input.into();
        if review_input.category.is_none() {
            review_input.category = Some(infer_template_category(
                &review_input.instruction,
                review_input.connectors_used.as_deref(),
            ));
        }
        review_inputs.push(review_input);
    }
    repo::batch_create_reviews(&state.db, &review_inputs)
}

// -- CLI Runner -------------------------------------------------

/// Spawn Claude CLI for a single template and return the full output string.
async fn run_cli_for_template(
    cli_args: &crate::engine::types::CliArgs,
    prompt_text: &str,
    app: &tauri::AppHandle,
    run_id: &str,
    test_case_index: usize,
    registry: &Arc<crate::ActiveProcessRegistry>,
) -> Result<String, String> {
    let mut driver = match crate::engine::cli_process::CliProcessDriver::spawn_cwd(cli_args) {
        Ok(d) => d,
        Err(e) => {
            return if e.kind() == std::io::ErrorKind::NotFound {
                Err("Claude CLI not found. Install from https://docs.anthropic.com/en/docs/claude-code".into())
            } else {
                Err(format!("Failed to spawn Claude CLI: {e}"))
            };
        }
    };

    // Register child PID so cancel can kill it immediately
    if let Some(pid) = driver.pid() {
        registry.set_run_pid("review", run_id, pid);
    }

    // Write prompt to stdin and close
    driver.write_stdin(prompt_text.as_bytes()).await;

    // Read stdout line by line, emit output events
    let mut reader = driver
        .take_stdout_reader()
        .ok_or_else(|| "Failed to capture stdout from CLI process".to_string())?
        .lines();
    let mut full_output = String::new();

    let timeout_duration = std::time::Duration::from_secs(180); // 3 min per template
    let stream_result = tokio::time::timeout(timeout_duration, async {
        while let Ok(Some(line)) = reader.next_line().await {
            if line.trim().is_empty() {
                continue;
            }

            // Emit display text for streaming progress
            if let Some(text) = extract_display_text(&line) {
                let _ = app.emit(
                    event_name::DESIGN_REVIEW_OUTPUT,
                    DesignReviewOutputEvent {
                        run_id: run_id.to_string(),
                        test_case_index,
                        line: text,
                    },
                );
            }

            full_output.push_str(&line);
            full_output.push('\n');
        }
    })
    .await;

    // If the stream timed out, kill the process first so wait() doesn't block.
    if stream_result.is_err() {
        driver.kill().await;
        registry.clear_run_pid("review", run_id);
        return Err("Template generation timed out after 3 minutes".into());
    }

    let _ = driver.wait().await;
    registry.clear_run_pid("review", run_id);

    if full_output.is_empty() {
        return Err("Claude CLI produced no output".into());
    }

    Ok(full_output)
}

// -- Helper Functions -------------------------------------------

#[allow(clippy::too_many_arguments)]
fn emit_status(
    app: &tauri::AppHandle,
    run_id: &str,
    index: usize,
    total: usize,
    status: &str,
    test_case_name: &str,
    error_message: Option<String>,
    elapsed_ms: Option<u64>,
) {
    let _ = app.emit(
        event_name::DESIGN_REVIEW_STATUS,
        DesignReviewStatusEvent {
            run_id: run_id.to_string(),
            test_case_index: index,
            total,
            status: status.into(),
            test_case_name: test_case_name.to_string(),
            error_message,
            elapsed_ms,
        },
    );
}

/// Infer a template category from the instruction text and (optionally)
/// the connector names embedded in the design result.
///
/// Returns a lowercase category key that matches `CATEGORY_META` in the
/// frontend (TemplateSearchBar.tsx).  Falls back to `"productivity"` when
/// no rule matches.
///
/// Exposed `pub(crate)` in Phase 17 so `template_adopt.rs` can populate the
/// persona's `template_category` column with the same taxonomy used by the
/// reviews flow. Keeping the function here avoids moving the private
/// `RULES` table across modules.
pub(crate) fn infer_template_category(instruction: &str, connectors_used: Option<&str>) -> String {
    let text = instruction.to_lowercase();

    // Ordered by specificity -- more specific patterns first.
    static RULES: &[(&[&str], &str)] = &[
        (
            &[
                "security",
                "vulnerability",
                "audit",
                "cve",
                "penetration",
                "pentest",
            ],
            "security",
        ),
        (
            &[
                "deploy",
                "ci/cd",
                "ci-cd",
                "infrastructure",
                "docker",
                "kubernetes",
                "k8s",
                "terraform",
            ],
            "devops",
        ),
        (
            &["test", "qa ", "quality assurance", "coverage", "e2e"],
            "testing",
        ),
        (
            &[
                "code review",
                "pull request",
                "merge request",
                "commit",
                "branch",
                "refactor",
            ],
            "development",
        ),
        (
            &[
                "monitor",
                "alert",
                "uptime",
                "health check",
                "incident",
                "error track",
                "observ",
            ],
            "monitoring",
        ),
        (
            &[
                "support",
                "ticket",
                "customer service",
                "helpdesk",
                "escalat",
                "sla",
            ],
            "support",
        ),
        (
            &[
                "market",
                "campaign",
                "advertis",
                "seo",
                "audience",
                "newsletter",
                "social media",
            ],
            "marketing",
        ),
        (
            &["sales", "lead", "prospect", "deal", "quota", "pipeline"],
            "sales",
        ),
        (
            &[
                "financ",
                "invoice",
                "billing",
                "payment",
                "accounting",
                "revenue",
                "expense",
            ],
            "finance",
        ),
        (
            &[
                "recruit",
                "hiring",
                "onboard",
                "candidate",
                "applicant",
                "hr ",
            ],
            "hr",
        ),
        (
            &[
                "legal",
                "contract",
                "compliance",
                "gdpr",
                "regulation",
                "nda",
            ],
            "legal",
        ),
        (
            &["email", "inbox", "deliverability", "newsletter", "mail"],
            "email",
        ),
        (
            &["content", "cms", "blog", "publish", "editorial", "article"],
            "content",
        ),
        (
            &["document", "wiki", "knowledge base", "confluence", "readme"],
            "documentation",
        ),
        (
            &[
                "research",
                "intelligence",
                "insight",
                "competitive",
                "trend",
            ],
            "research",
        ),
        (
            &["analytic", "metric", "dashboard", "report", "data analysis"],
            "research",
        ),
        (
            &[
                "project",
                "sprint",
                "backlog",
                "kanban",
                "deadline",
                "roadmap",
                "milestone",
            ],
            "project-management",
        ),
        (
            &["standup", "communication", "notify", "announce", "digest"],
            "communication",
        ),
        (
            &[
                "database",
                "etl",
                "sync",
                "migration",
                "data pipeline",
                "warehouse",
            ],
            "data",
        ),
        (
            &[
                "schedule",
                "cron",
                "automat",
                "workflow",
                "task",
                "productiv",
            ],
            "productivity",
        ),
    ];

    for (keywords, category) in RULES {
        if keywords.iter().any(|kw| text.contains(kw)) {
            return category.to_string();
        }
    }

    // Fallback: infer from connector names in connectors_used JSON
    if let Some(json_str) = connectors_used {
        if let Ok(names) = serde_json::from_str::<Vec<String>>(json_str) {
            let joined = names.join(" ").to_lowercase();

            if joined.contains("sentry")
                || joined.contains("datadog")
                || joined.contains("pagerduty")
            {
                return "monitoring".into();
            }
            if joined.contains("github")
                || joined.contains("gitlab")
                || joined.contains("jira")
                || joined.contains("linear")
            {
                return "development".into();
            }
            if joined.contains("stripe") || joined.contains("quickbooks") || joined.contains("xero")
            {
                return "finance".into();
            }
            if joined.contains("zendesk")
                || joined.contains("freshdesk")
                || joined.contains("intercom")
            {
                return "support".into();
            }
            if joined.contains("hubspot") {
                return "sales".into();
            }
            if joined.contains("mailchimp") || joined.contains("buffer") {
                return "marketing".into();
            }
            if joined.contains("vercel") || joined.contains("netlify") || joined.contains("aws") {
                return "devops".into();
            }
            if joined.contains("shopify") {
                return "sales".into();
            }
        }
    }

    "productivity".into()
}

/// Enrich instruction with metadata hints from list.md format.
fn enrich_instruction(
    instruction: &str,
    tools_hint: Option<&str>,
    trigger_hint: Option<&str>,
    category_hint: Option<&str>,
) -> String {
    let mut enriched = instruction.to_string();

    let has_hints = tools_hint.is_some() || trigger_hint.is_some() || category_hint.is_some();
    if has_hints {
        enriched.push_str("\n\n--- Template Metadata ---");
    }

    if let Some(tools) = tools_hint {
        enriched.push_str(&format!("\nSuggested tools to use: {tools}"));
    }
    if let Some(trigger) = trigger_hint {
        enriched.push_str(&format!("\nSuggested trigger type: {trigger}"));
    }
    if let Some(category) = category_hint {
        enriched.push_str(&format!("\nCategory: {category}"));
    }

    enriched
}

/// Extract connector names from a parsed DesignAnalysisResult as a JSON array string.
fn extract_connectors_from_result(result: &serde_json::Value) -> String {
    let names: Vec<String> = result
        .get("suggested_connectors")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("name").and_then(|n| n.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_string())
}

/// Extract trigger types from a parsed DesignAnalysisResult as a JSON array string.
fn extract_triggers_from_result(result: &serde_json::Value) -> String {
    let types: Vec<String> = result
        .get("suggested_triggers")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.get("trigger_type")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::to_string(&types).unwrap_or_else(|_| "[]".to_string())
}

/// Extract use_case_flows array from a parsed DesignAnalysisResult as a JSON string.
fn extract_use_case_flows_from_result(result: &serde_json::Value) -> Option<String> {
    result
        .get("use_case_flows")
        .filter(|v| v.is_array())
        .map(|v| v.to_string())
}

/// Score a generated DesignAnalysisResult across two independent dimensions:
/// - Structural score: core scaffold completeness (prompt/tools/triggers/connectors/flows)
/// - Semantic score: orchestration richness (events/notifications/summary/service flow)
fn score_design_result(result: &serde_json::Value) -> (i32, i32) {
    let mut structural_passed = 0i32;
    let structural_total = 5i32;
    let mut semantic_passed = 0i32;
    let semantic_total = 4i32;

    // 1. Prompt dimension -- structured_prompt with meaningful identity + instructions
    if let Some(sp) = result.get("structured_prompt") {
        let identity_ok = sp
            .get("identity")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.len() > 20);
        let instructions_ok = sp
            .get("instructions")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.len() > 50);
        let has_guidance = sp
            .get("toolGuidance")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
            || sp
                .get("errorHandling")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());
        if identity_ok && instructions_ok && has_guidance {
            structural_passed += 1;
        }
    }

    // 2. Tools dimension -- non-empty suggested_tools array
    if result
        .get("suggested_tools")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty())
    {
        structural_passed += 1;
    }

    // 3. Triggers dimension -- items with valid trigger_type
    if result
        .get("suggested_triggers")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| {
            !arr.is_empty()
                && arr
                    .iter()
                    .any(|t| t.get("trigger_type").and_then(|v| v.as_str()).is_some())
        })
    {
        structural_passed += 1;
    }

    // 4. Connectors dimension -- items with credential_fields + auth_type
    if result
        .get("suggested_connectors")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| {
            !arr.is_empty()
                && arr.iter().any(|c| {
                    c.get("credential_fields")
                        .and_then(|v| v.as_array())
                        .is_some_and(|f| !f.is_empty())
                        && c.get("auth_type").and_then(|v| v.as_str()).is_some()
                })
        })
    {
        structural_passed += 1;
    }

    // 5. Flows dimension -- at least one flow with start/end nodes and ≥5 nodes
    if result
        .get("use_case_flows")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| {
            !arr.is_empty()
                && arr.iter().any(|flow| {
                    let nodes = flow.get("nodes").and_then(|v| v.as_array());
                    let has_start = nodes.as_ref().is_some_and(|n| {
                        n.iter()
                            .any(|node| node.get("type").and_then(|v| v.as_str()) == Some("start"))
                    });
                    let has_end = nodes.as_ref().is_some_and(|n| {
                        n.iter()
                            .any(|node| node.get("type").and_then(|v| v.as_str()) == Some("end"))
                    });
                    let enough_nodes = nodes.is_some_and(|n| n.len() >= 5);
                    has_start && has_end && enough_nodes
                })
        })
    {
        structural_passed += 1;
    }

    // 6. Events dimension -- non-empty suggested_event_subscriptions
    if result
        .get("suggested_event_subscriptions")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty())
    {
        semantic_passed += 1;
    }

    // 7. Notifications dimension -- non-empty suggested_notification_channels
    if result
        .get("suggested_notification_channels")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty())
    {
        semantic_passed += 1;
    }

    // 8. Summary dimension -- summary string >50 chars
    if result
        .get("summary")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.len() > 50)
    {
        semantic_passed += 1;
    }

    // 9. Service Flow dimension -- non-empty service_flow array
    if result
        .get("service_flow")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty())
    {
        semantic_passed += 1;
    }

    let structural_score =
        ((structural_passed as f64 / structural_total as f64) * 100.0).round() as i32;
    let semantic_score = ((semantic_passed as f64 / semantic_total as f64) * 100.0).round() as i32;
    (structural_score, semantic_score)
}

// ---------------------------------------------------------------------------
// Tests — the App Master operator-ask carry-out
// ---------------------------------------------------------------------------

#[cfg(test)]
mod ask_tests {
    use super::*;
    use crate::db::models::{CreateManualReviewInput, CreatePersonaInput, PersonaManualReview};
    use crate::db::repos::communication::manual_reviews as review_repo;
    use crate::db::repos::core::personas as personas_repo;
    use crate::db::repos::dev::ideas as ideas_repo;
    use crate::db::repos::dev::projects as projects_repo;
    use crate::db::repos::execution::executions as executions_repo;
    use crate::db::DbPool;
    use crate::engine::subscription::{
        ASK_ACCEPT_ACTION, ASK_ACCEPT_IDEAS, ASK_LATER_ACTION, ASK_REJECT_ACTION, ASK_SOURCE,
    };
    use personas_db::init_test_db;

    /// A project, an App Master persona with one execution to anchor reviews
    /// to, and `n` pending backlog ideas.
    fn fixture(pool: &DbPool, n: usize) -> (String, String, Vec<String>) {
        let project = projects_repo::create_project(
            pool,
            "Ascent",
            "C:/repos/ascent",
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let persona = personas_repo::create(
            pool,
            CreatePersonaInput {
                name: "App Master Ascent".into(),
                system_prompt: "sp".into(),
                project_id: None,
                description: None,
                structured_prompt: None,
                icon: None,
                color: None,
                enabled: Some(true),
                max_concurrent: None,
                timeout_ms: None,
                model_profile: None,
                max_budget_usd: None,
                max_turns: None,
                design_context: None,
                notification_channels: None,
                lifecycle: None,
            },
        )
        .unwrap();
        let exec = executions_repo::create(pool, &persona.id, None, None, None, None).unwrap();
        let ideas = (0..n)
            .map(|i| {
                ideas_repo::create_idea(
                    pool,
                    Some(&project.id),
                    None,
                    "manual",
                    None,
                    &format!("Idea {i}"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
                .id
            })
            .collect();
        (persona.id, exec.id, ideas)
    }

    fn seed_ask(
        pool: &DbPool,
        persona_id: &str,
        execution_id: &str,
        idea_ids: &[String],
        kind: &str,
    ) -> PersonaManualReview {
        review_repo::create(
            pool,
            CreateManualReviewInput {
                execution_id: execution_id.to_string(),
                persona_id: persona_id.to_string(),
                title: "App Master Ascent: the backlog needs triage".into(),
                description: Some("Delivery starves without accepts.".into()),
                severity: Some("info".into()),
                context_data: Some(
                    serde_json::json!({
                        "source": ASK_SOURCE,
                        "personaId": persona_id,
                        "projectId": "proj",
                        "kind": kind,
                        "ideaIds": idea_ids,
                        "askTitle": "the backlog needs triage",
                    })
                    .to_string(),
                ),
                suggested_actions: Some(
                    serde_json::json!([ASK_ACCEPT_ACTION, ASK_REJECT_ACTION, ASK_LATER_ACTION])
                        .to_string(),
                ),
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap()
    }

    fn status_of(pool: &DbPool, idea_id: &str) -> String {
        ideas_repo::get_idea_by_id(pool, idea_id).unwrap().status
    }

    /// The whole point: answering the ask moves the backlog. Two pending
    /// ideas, the operator chooses Accept, both end `accepted`.
    #[test]
    fn accepting_an_ask_accepts_every_idea_it_named() {
        let pool = init_test_db().unwrap();
        let (persona_id, exec_id, ideas) = fixture(&pool, 2);
        assert!(ideas.iter().all(|i| status_of(&pool, i) == "pending"));

        let review = seed_ask(&pool, &persona_id, &exec_id, &ideas, ASK_ACCEPT_IDEAS);
        let out = apply_ask_verdicts(&pool, &review, Some(ASK_ACCEPT_ACTION));

        assert!(out.handled, "an accept_ideas ask IS the caller carry-out");
        assert_eq!(out.applied, 2);
        for i in &ideas {
            assert_eq!(status_of(&pool, i), "accepted", "idea {i}");
        }
    }

    /// Reject carries the operator's own note into the idea's rejection reason
    /// — the persona re-reads that, and "rejected because" is worth more to it
    /// than "rejected".
    #[test]
    fn rejecting_an_ask_rejects_with_the_operators_note() {
        let pool = init_test_db().unwrap();
        let (persona_id, exec_id, ideas) = fixture(&pool, 1);
        let review = seed_ask(&pool, &persona_id, &exec_id, &ideas, ASK_ACCEPT_IDEAS);
        review_repo::update_status(
            &pool,
            &review.id,
            crate::db::models::ManualReviewStatus::Rejected,
            Some("Not this quarter.".into()),
        )
        .unwrap();
        let review = review_repo::get_by_id(&pool, &review.id).unwrap();

        let out = apply_ask_verdicts(&pool, &review, Some(ASK_REJECT_ACTION));
        assert_eq!(out.applied, 1);
        let idea = ideas_repo::get_idea_by_id(&pool, &ideas[0]).unwrap();
        assert_eq!(idea.status, "rejected");
        assert_eq!(idea.rejection_reason.as_deref(), Some("Not this quarter."));
    }

    /// "Decide later" is a real answer and must change nothing — while still
    /// telling the caller not to dispatch a follow-up run.
    #[test]
    fn deciding_later_moves_nothing() {
        let pool = init_test_db().unwrap();
        let (persona_id, exec_id, ideas) = fixture(&pool, 2);
        let review = seed_ask(&pool, &persona_id, &exec_id, &ideas, ASK_ACCEPT_IDEAS);

        let out = apply_ask_verdicts(&pool, &review, Some(ASK_LATER_ACTION));
        assert!(out.handled);
        assert_eq!(out.applied, 0);
        assert!(ideas.iter().all(|i| status_of(&pool, i) == "pending"));
    }

    /// A verdict that cannot be applied must not fail the resolution, and must
    /// not vanish either: it lands on the review the operator is looking at.
    #[test]
    fn a_failed_verdict_is_recorded_on_the_review_not_swallowed() {
        let pool = init_test_db().unwrap();
        let (persona_id, exec_id, ideas) = fixture(&pool, 2);
        // One idea was already rejected by somebody else. Accepting the ask now
        // must move the other one and report the one it could not touch.
        crate::commands::infrastructure::dev_tools::apply_idea_verdict_cas(
            &pool,
            &ideas[0],
            crate::commands::infrastructure::dev_tools::IdeaVerdict::Reject { reason: None },
            "Human",
            None,
        )
        .unwrap();

        let review = seed_ask(&pool, &persona_id, &exec_id, &ideas, ASK_ACCEPT_IDEAS);
        let out = apply_ask_verdicts(&pool, &review, Some(ASK_ACCEPT_ACTION));

        assert!(out.handled);
        assert_eq!(out.applied, 1, "the still-pending idea is applied");
        assert_eq!(status_of(&pool, &ideas[0]), "rejected", "unchanged");
        assert_eq!(status_of(&pool, &ideas[1]), "accepted");

        let notes = review_repo::get_by_id(&pool, &review.id)
            .unwrap()
            .reviewer_notes
            .unwrap_or_default();
        let short: String = ideas[0].chars().take(8).collect();
        assert!(
            notes.contains("1 of 2 idea(s) updated") && notes.contains(&short),
            "the operator must be able to see which item their decision missed: {notes}"
        );
    }

    /// Everything that is not an App Master `accept_ideas` ask is left alone —
    /// including the loop's own other ask kinds, whose carry-out IS the
    /// follow-up run this return value would have suppressed.
    #[test]
    fn other_reviews_are_not_touched() {
        let pool = init_test_db().unwrap();
        let (persona_id, exec_id, ideas) = fixture(&pool, 1);

        // A `decision` ask: recognised as an ask, deliberately not handled.
        let decision = seed_ask(&pool, &persona_id, &exec_id, &ideas, "decision");
        let out = apply_ask_verdicts(&pool, &decision, Some(ASK_ACCEPT_ACTION));
        assert!(!out.handled, "a decision ask still wants its follow-up run");
        assert_eq!(status_of(&pool, &ideas[0]), "pending");

        // A Director verdict carrying the same `kind` key from another
        // vocabulary must not be mistaken for an ask.
        let director = review_repo::create(
            &pool,
            CreateManualReviewInput {
                execution_id: exec_id.clone(),
                persona_id: persona_id.clone(),
                title: "Add a precondition check".into(),
                description: None,
                severity: Some("warning".into()),
                context_data: Some(
                    serde_json::json!({ "source": "director", "kind": ASK_ACCEPT_IDEAS })
                        .to_string(),
                ),
                suggested_actions: None,
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap();
        assert!(!apply_ask_verdicts(&pool, &director, Some(ASK_ACCEPT_ACTION)).handled);

        // And a plain review with no context_data at all.
        let plain = review_repo::create(
            &pool,
            CreateManualReviewInput {
                execution_id: exec_id,
                persona_id,
                title: "Check the output".into(),
                description: None,
                severity: None,
                context_data: None,
                suggested_actions: None,
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap();
        assert!(!apply_ask_verdicts(&pool, &plain, Some(ASK_ACCEPT_ACTION)).handled);
    }

    /// The desk's `update_manual_review_status` and the phone's `review_decide`
    /// share one resolution ([`resolve_manual_review`]); its database half is
    /// what both callers' result comes from: the chokepoint status write (and
    /// its one `learned` memory), then the row as it now stands.
    #[test]
    fn the_shared_resolution_records_the_decision_and_returns_the_row() {
        let pool = init_test_db().unwrap();
        let (persona, exec, _) = fixture(&pool, 0);
        let review = review_repo::create(
            &pool,
            CreateManualReviewInput {
                execution_id: exec,
                persona_id: persona.clone(),
                title: "Ship the release notes".into(),
                description: None,
                severity: Some("info".into()),
                context_data: None,
                suggested_actions: None,
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap();

        let (decided, learned) = record_review_decision(
            &pool,
            &review.id,
            crate::db::models::ManualReviewStatus::Approved,
            Some("Looks right".into()),
        )
        .unwrap();
        assert_eq!(
            decided.status,
            crate::db::models::ManualReviewStatus::Approved
        );
        assert_eq!(decided.reviewer_notes.as_deref(), Some("Looks right"));
        assert!(decided.resolved_at.is_some());
        let stored = review_repo::get_by_id(&pool, &review.id).unwrap();
        assert_eq!(
            (stored.status, stored.reviewer_notes, stored.resolved_at),
            (
                decided.status,
                decided.reviewer_notes.clone(),
                decided.resolved_at.clone()
            ),
            "the returned row is the stored row"
        );
        let learned = learned.expect("a resolution teaches the persona once");
        assert_eq!(
            (learned.category.as_str(), learned.persona_id.as_str()),
            ("learned", persona.as_str())
        );

        // A second, different decision is refused by the chokepoint's
        // transition rule, and the first one stands.
        assert!(record_review_decision(
            &pool,
            &review.id,
            crate::db::models::ManualReviewStatus::Rejected,
            None,
        )
        .is_err());
        assert_eq!(
            review_repo::get_by_id(&pool, &review.id).unwrap().status,
            crate::db::models::ManualReviewStatus::Approved
        );
    }

    /// Choosing the branch labelled "Reject" records a rejection, not an
    /// approval: the stored status, the learned memory and the reaction path
    /// all read "no". A free-text branch is still an approval to carry out.
    #[test]
    fn a_reject_branch_records_a_rejection() -> Result<(), AppError> {
        use crate::db::models::ManualReviewStatus;
        let pool = init_test_db()?;
        let (persona, exec, _) = fixture(&pool, 0);
        let mk = |title: &str| {
            review_repo::create(
                &pool,
                CreateManualReviewInput {
                    execution_id: exec.clone(),
                    persona_id: persona.clone(),
                    title: title.into(),
                    description: None,
                    severity: Some("info".into()),
                    context_data: None,
                    suggested_actions: Some(r#"["Approve","Reject","Edit"]"#.into()),
                    use_case_id: None,
                    assignment_id: None,
                    step_id: None,
                },
            )
        };

        let rejected = mk("Send the outreach email")?;
        let (decided, learned, chosen) = record_chosen_action(&pool, &rejected.id, "  Reject ")?;
        assert_eq!(chosen, ChosenAction::Reject);
        assert_eq!(decided.status, ManualReviewStatus::Rejected);
        assert_eq!(
            review_repo::get_by_id(&pool, &rejected.id)?.status,
            ManualReviewStatus::Rejected
        );
        assert_eq!(
            decided.reviewer_notes.as_deref(),
            Some("Chose action:   Reject ")
        );
        let learned = learned.expect("a rejection teaches the persona once");
        assert!(
            learned.title.contains("rejected"),
            "the persona must learn 'no', got: {}",
            learned.title
        );

        let carried = mk("Pick a draft")?;
        let (decided, _, chosen) =
            record_chosen_action(&pool, &carried.id, "Reject and escalate to legal")?;
        assert_eq!(chosen, ChosenAction::CarryOut, "whole-label match only");
        assert_eq!(decided.status, ManualReviewStatus::Approved);

        let approved = mk("Ship it")?;
        let (decided, _, chosen) = record_chosen_action(&pool, &approved.id, "approve")?;
        assert_eq!(chosen, ChosenAction::Approve);
        assert_eq!(decided.status, ManualReviewStatus::Approved);
        Ok(())
    }

    #[test]
    fn chosen_action_classification_is_exact_and_case_folded() {
        for word in ["Reject", "DENY", " decline "] {
            assert_eq!(classify_chosen_action(word), ChosenAction::Reject, "{word}");
        }
        assert_eq!(classify_chosen_action("Approve"), ChosenAction::Approve);
        for free in [
            "Send the shorter draft",
            "Edit",
            "Reject them",
            "Rejected noise",
            "",
        ] {
            assert_eq!(
                classify_chosen_action(free),
                ChosenAction::CarryOut,
                "{free}"
            );
        }
    }

    /// `medium` is a warning, not a critical: the per-persona badge map must
    /// not paint a medium review red. Unknown tokens still go to critical.
    #[test]
    fn medium_severity_counts_as_warning_in_the_pending_badge() {
        let rows = vec![
            ("p1".to_string(), "medium".to_string(), 2),
            ("p1".to_string(), "Medium ".to_string(), 1),
            ("p1".to_string(), "critical".to_string(), 1),
            ("p1".to_string(), "low".to_string(), 3),
            ("p2".to_string(), "sublimating".to_string(), 1),
        ];
        let mut out = fold_pending_review_counts(rows);
        out.sort_by(|a, b| a.persona_id.cmp(&b.persona_id));
        assert_eq!(out.len(), 2);
        let p1 = &out[0];
        assert_eq!((p1.pending, p1.critical, p1.warning, p1.info), (7, 1, 3, 3));
        let p2 = &out[1];
        assert_eq!((p2.pending, p2.critical, p2.warning, p2.info), (1, 1, 0, 0));
        assert_eq!(bucket_review_severity("medium"), "warning");
    }

    /// The operator's Delete all leaves an audit trail: one `policy_events`
    /// row per deleted review, filed under the review's execution, so who
    /// cleared the Approvals list is no longer invisible.
    #[test]
    fn delete_all_audits_every_deleted_review() -> Result<(), AppError> {
        let pool = init_test_db()?;
        let (persona, exec, _) = fixture(&pool, 0);
        for title in ["First", "Second"] {
            review_repo::create(
                &pool,
                CreateManualReviewInput {
                    execution_id: exec.clone(),
                    persona_id: persona.clone(),
                    title: title.into(),
                    description: None,
                    severity: None,
                    context_data: None,
                    suggested_actions: None,
                    use_case_id: None,
                    assignment_id: None,
                    step_id: None,
                },
            )?;
        }

        assert_eq!(delete_all_manual_reviews_inner(&pool)?, 2);

        let audit = crate::db::repos::execution::policy_events::list_by_execution(&pool, &exec)?;
        let bulk: Vec<_> = audit
            .iter()
            .filter(|e| e.policy_kind == "review" && e.action == "bulk_delete.deleted")
            .collect();
        assert_eq!(bulk.len(), 2);
        assert_eq!(review_repo::get_pending_count(&pool, None)?, 0);
        Ok(())
    }
}
