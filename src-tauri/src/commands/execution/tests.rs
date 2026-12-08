use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;
use serde::Serialize;
use tauri::{Emitter, State};
use tokio::io::AsyncBufReadExt;
use ts_rs::TS;

use crate::db::models::{LabRunStatus, PersonaTestResult, PersonaTestRun};
use crate::db::repos::core::personas as persona_repo;
use crate::db::repos::execution::test_runs as repo;
use crate::db::repos::execution::test_suites as suite_repo;
use crate::db::repos::resources::tools as tool_repo;
use crate::engine::cli_process::CliProcessDriver;
use crate::engine::event_registry::event_name;
use crate::engine::test_runner::{self, parse_model_configs, TestScenario};
use crate::engine::types::{EphemeralPersona, StreamLineType};
use crate::engine::{eval, parser, prompt};
use crate::error::AppError;
use crate::ipc_auth::{require_auth, require_auth_sync};
use crate::utils::extract_panic_message;
use crate::AppState;

#[tauri::command]
pub async fn start_test_run(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    persona_id: String,
    models: Vec<serde_json::Value>,
    use_case_filter: Option<String>,
    suite_id: Option<String>,
    fixture_inputs: Option<String>,
) -> Result<PersonaTestRun, AppError> {
    require_auth(&state).await?;
    let persona = persona_repo::get_by_id(&state.db, &persona_id)?;
    let tools = tool_repo::get_tools_for_persona(&state.db, &persona_id)?;
    let ephemeral = EphemeralPersona::from_persisted(persona, tools);

    // Parse model configs from frontend
    let model_configs = parse_model_configs(models)?;

    // If a suite_id is provided, load the saved scenarios
    let preloaded_scenarios: Option<Vec<TestScenario>> = if let Some(ref sid) = suite_id {
        let suite = suite_repo::get_by_id(&state.db, sid)?;
        let scenarios: Vec<TestScenario> = serde_json::from_str(&suite.scenarios)
            .map_err(|e| AppError::Validation(format!("Failed to parse suite scenarios: {e}")))?;
        Some(scenarios)
    } else {
        None
    };

    let models_json =
        serde_json::to_string(&model_configs.iter().map(|m| &m.id).collect::<Vec<_>>())
            .unwrap_or_default();

    let run = repo::create_run(&state.db, &persona_id, &models_json)?;
    let run_id = run.id.clone();

    let pool = state.db.clone();

    // Register cancellation flag in process registry.
    // The guard ensures unregister_run is called even if the task panics.
    let (cancelled, run_guard) = state.process_registry.register_run_guarded("test", &run_id);

    let cancelled_clone = cancelled.clone();
    let run_id_for_cancel = run_id.clone();
    let pool_for_panic = pool.clone();
    let run_id_for_panic = run_id_for_cancel.clone();

    tokio::spawn(async move {
        let _guard = run_guard;
        let work = AssertUnwindSafe(test_runner::run_test(
            app,
            pool,
            run_id_for_cancel.clone(),
            ephemeral,
            model_configs,
            std::env::temp_dir(),
            cancelled_clone,
            use_case_filter,
            preloaded_scenarios,
            fixture_inputs,
        ))
        .catch_unwind()
        .await;

        if let Err(panic) = work {
            let msg = extract_panic_message(panic);
            tracing::error!(run_id = %run_id_for_panic, panic = %msg, "test run task panicked — marking run as failed");
            let now = chrono::Utc::now().to_rfc3339();
            let _ = repo::update_run_status(
                &pool_for_panic,
                &run_id_for_panic,
                LabRunStatus::Failed,
                None,
                None,
                None,
                Some(&now),
            );
        }
    });

    Ok(run)
}

#[tauri::command]
pub fn list_test_runs(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    limit: Option<i64>,
) -> Result<Vec<PersonaTestRun>, AppError> {
    require_auth_sync(&state)?;
    repo::get_runs_by_persona(&state.db, &persona_id, limit)
}

#[tauri::command]
pub fn get_test_results(
    state: State<'_, Arc<AppState>>,
    test_run_id: String,
) -> Result<Vec<PersonaTestResult>, AppError> {
    require_auth_sync(&state)?;
    repo::get_results_by_run(&state.db, &test_run_id)
}

#[tauri::command]
pub async fn delete_test_run(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<bool, AppError> {
    require_auth(&state).await?;

    // If the run is still active, cancel it and wait briefly for the background task to wind down.
    if state.process_registry.is_run_registered("test", &id) {
        state.process_registry.cancel_run("test", &id);
        // Give the background task up to 500ms to notice cancellation and unregister.
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if !state.process_registry.is_run_registered("test", &id) {
                break;
            }
        }
        // Force-unregister if it didn't stop in time — the task will no-op on next DB write.
        state.process_registry.unregister_run("test", &id);
    }

    repo::delete_run(&state.db, &id)
}

#[tauri::command]
pub fn cancel_test_run(state: State<'_, Arc<AppState>>, id: String) -> Result<(), AppError> {
    require_auth_sync(&state)?;
    // Set cancellation flag -- the test runner checks this between iterations
    state.process_registry.cancel_run("test", &id);

    // Update DB status immediately
    let now = chrono::Utc::now().to_rfc3339();
    repo::update_run_status(
        &state.db,
        &id,
        LabRunStatus::Cancelled,
        None,
        None,
        None,
        Some(&now),
    )?;

    Ok(())
}

// -- Draft Validation & Streaming Test --------------------------

#[derive(Serialize, TS)]
#[ts(export)]
pub struct ToolIssue {
    tool_name: String,
    issue: String,
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct DraftValidationResult {
    passed: bool,
    error: Option<String>,
    output_preview: Option<String>,
    tool_issues: Vec<ToolIssue>,
}

/// Tauri event emitted for each line of CLI output during a draft test.
#[derive(Clone, Serialize)]
struct N8nTestOutputEvent {
    test_id: String,
    line: String,
}

/// Tauri event emitted when a draft test changes status.
#[derive(Clone, Serialize)]
struct N8nTestStatusEvent {
    test_id: String,
    status: String, // "running" | "completed" | "failed"
    error: Option<String>,
    passed: Option<bool>,
}

/// Static-only validation: checks tool script paths without spawning CLI.
/// Used for quick pre-checks. Returns immediately.
#[tauri::command]
pub async fn validate_n8n_draft(
    state: State<'_, Arc<AppState>>,
    draft_json: String,
) -> Result<DraftValidationResult, AppError> {
    require_auth(&state).await?;
    let ephemeral = EphemeralPersona::from_draft_json(&draft_json).map_err(AppError::Validation)?;
    let tools = &ephemeral.tools;

    // Check for tools with non-empty script_path pointing to missing files
    let mut tool_issues: Vec<ToolIssue> = Vec::new();
    for tool in tools {
        let script = &tool.script_path;
        if script.is_empty() {
            continue; // Empty = uses Bash tool, no script needed
        }
        let path = std::path::Path::new(script);
        if path.is_absolute() {
            if !path.exists() {
                tool_issues.push(ToolIssue {
                    tool_name: tool.name.clone(),
                    issue: format!("Script not found: {script}"),
                });
            }
        } else {
            // Relative path -- no mechanism creates these
            tool_issues.push(ToolIssue {
                tool_name: tool.name.clone(),
                issue: format!("Script '{script}' does not exist."),
            });
        }
    }

    if !tool_issues.is_empty() {
        let names: Vec<&str> = tool_issues.iter().map(|t| t.tool_name.as_str()).collect();
        return Ok(DraftValidationResult {
            passed: false,
            error: Some(format!(
                "{} tool(s) reference missing scripts: {}.",
                tool_issues.len(),
                names.join(", ")
            )),
            output_preview: None,
            tool_issues,
        });
    }

    Ok(DraftValidationResult {
        passed: true,
        error: None,
        output_preview: None,
        tool_issues: vec![],
    })
}

/// Streaming draft test: spawns Claude CLI with --max-turns 1 in background,
/// emits real-time output events, and reports pass/fail on completion.
/// Returns immediately after spawning.
#[tauri::command]
pub async fn test_n8n_draft(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    test_id: String,
    draft_json: String,
) -> Result<(), AppError> {
    require_auth(&state).await?;

    // Reject duplicate spawns: if a draft test with this test_id is already running, bail out.
    if state
        .process_registry
        .is_run_registered("draft_test", &test_id)
    {
        return Err(AppError::Validation(format!(
            "A draft test with id '{test_id}' is already running"
        )));
    }

    // A template preview sends `{ name, design_result }`: the stored template
    // payload, flattened here by the same Rust mapping adoption uses.
    let draft_json = resolve_preview_draft(&state.db, draft_json)?;
    let ephemeral = EphemeralPersona::from_draft_json(&draft_json).map_err(AppError::Validation)?;
    let persona = &ephemeral.persona;
    let tools = &ephemeral.tools;

    // Static pre-check: tools with non-empty script_path that don't exist
    for tool in tools {
        let script = &tool.script_path;
        if script.is_empty() {
            continue;
        }
        let path = std::path::Path::new(script);
        let missing = if path.is_absolute() {
            !path.exists()
        } else {
            true
        };
        if missing {
            let _ = app.emit(
                event_name::N8N_TEST_STATUS,
                N8nTestStatusEvent {
                    test_id,
                    status: "failed".to_string(),
                    error: Some(format!(
                        "Tool '{}' references script '{}' that does not exist.",
                        tool.name, script
                    )),
                    passed: Some(false),
                },
            );
            return Ok(());
        }
    }

    // Build prompt and CLI args
    let model_profile = prompt::parse_model_profile(persona.model_profile.as_deref());
    let mut cli_args = prompt::build_cli_args(Some(persona), model_profile.as_ref());
    if !cli_args.args.iter().any(|a| a == "--max-turns") {
        cli_args.args.push("--max-turns".to_string());
        cli_args.args.push("1".to_string());
    }
    // Build credential hints from tools' requires_credential_type
    let credential_hint_strings: Vec<String> = tools
        .iter()
        .filter_map(|t| t.requires_credential_type.as_ref())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .flat_map(|cred_type| {
            let prefix = cred_type.to_uppercase().replace(['-', ' '], "_");
            vec![
                format!("{}_ACCESS_TOKEN", prefix),
                format!("{}_REFRESH_TOKEN", prefix),
                format!("{}_API_KEY", prefix),
            ]
        })
        .collect();
    let credential_hint_refs: Vec<&str> =
        credential_hint_strings.iter().map(|s| s.as_str()).collect();
    let cred_hints = if credential_hint_refs.is_empty() {
        None
    } else {
        Some(credential_hint_refs.as_slice())
    };

    let prompt_text = prompt::assemble_prompt(
        persona,
        tools,
        None,
        cred_hints,
        None,
        None,
        #[cfg(feature = "desktop")]
        None,
    );

    // Spawn CLI process via CliProcessDriver (with piped stderr)
    let mut driver = match CliProcessDriver::spawn_temp(&cli_args, "personas-test") {
        Ok(d) => d,
        Err(e) => {
            let _ = app.emit(
                event_name::N8N_TEST_STATUS,
                N8nTestStatusEvent {
                    test_id,
                    status: "failed".to_string(),
                    error: Some(e),
                    passed: Some(false),
                },
            );
            return Ok(());
        }
    };

    // Emit running status
    let _ = app.emit(
        event_name::N8N_TEST_STATUS,
        N8nTestStatusEvent {
            test_id: test_id.clone(),
            status: "running".to_string(),
            error: None,
            passed: None,
        },
    );

    // Write prompt to stdin
    driver.write_stdin(prompt_text.as_bytes()).await;

    // Track whether the draft has tools -- confused agents without tool use should fail
    let has_tools = !tools.is_empty();

    // Register in process registry so duplicate spawns are rejected.
    // The guard auto-unregisters on drop (task completion or panic).
    let (_cancelled, run_guard) = state
        .process_registry
        .register_run_guarded("draft_test", &test_id);

    // Background task: read stdout, emit events, determine result
    let test_id_bg = test_id.clone();
    let app_bg = app.clone();
    let test_id_for_panic = test_id_bg.clone();
    let app_for_panic = app_bg.clone();
    tokio::spawn(async move {
        let _guard = run_guard;
        let work = AssertUnwindSafe(async move {
        let mut reader = match driver.take_stdout_reader() {
            Some(r) => r.lines(),
            None => {
                let _ = app_bg.emit(
                    event_name::N8N_TEST_STATUS,
                    N8nTestStatusEvent {
                        test_id: test_id_bg,
                        status: "failed".to_string(),
                        error: Some("Failed to capture stdout from CLI process".to_string()),
                        passed: Some(false),
                    },
                );
                return;
            }
        };

        let mut saw_init = false;
        let mut saw_text = false;
        let mut saw_tool_use = false;
        let mut assistant_full_text = String::new();
        let mut error_text = String::new();

        let timeout = tokio::time::Duration::from_secs(60);
        let read_result = tokio::time::timeout(timeout, async {
            while let Ok(Some(line)) = reader.next_line().await {
                let (line_type, display) = parser::parse_stream_line(&line);

                // Emit each display line as output event
                if let Some(ref d) = display {
                    if !d.trim().is_empty() {
                        let _ = app_bg.emit(
                            event_name::N8N_TEST_OUTPUT,
                            N8nTestOutputEvent {
                                test_id: test_id_bg.clone(),
                                line: d.clone(),
                            },
                        );
                    }
                }

                match line_type {
                    StreamLineType::SystemInit { .. } => {
                        saw_init = true;
                    }
                    StreamLineType::AssistantText { .. } => {
                        saw_text = true;
                        if let Some(ref d) = display {
                            assistant_full_text.push_str(d);
                            assistant_full_text.push('\n');
                        }
                    }
                    StreamLineType::AssistantToolUse { .. } => {
                        saw_text = true;
                        saw_tool_use = true;
                    }
                    _ => {
                        if let Some(ref d) = display {
                            if (d.contains("error") || d.contains("Error") || d.contains("ERROR"))
                                && error_text.is_empty()
                            {
                                error_text = d.clone();
                            }
                        }
                    }
                }
            }
        })
        .await;

        // Emit final status -- enhanced validation with confusion detection
        let (status, passed, error) = if read_result.is_err() {
            // Timeout: kill process first, then cleanup
            driver.kill().await;
            let _ = tokio::time::timeout(tokio::time::Duration::from_secs(5), driver.wait()).await;
            driver.cleanup_dir();
            (
                "failed".to_string(),
                Some(false),
                Some("Test timed out after 60 seconds".to_string()),
            )
        } else {
            // Normal exit: wait for process, then cleanup
            let _ = tokio::time::timeout(tokio::time::Duration::from_secs(5), driver.wait()).await;
            driver.cleanup_dir();

            if !saw_init {
                let err = if !error_text.is_empty() {
                    error_text
                } else {
                    "Claude CLI failed to initialize. Check your API key and network connection."
                        .to_string()
                };
                ("failed".to_string(), Some(false), Some(err))
            } else if !saw_text {
                let err = if !error_text.is_empty() {
                    error_text
                } else {
                    "Persona started but produced no output. The prompt may be invalid.".to_string()
                };
                ("failed".to_string(), Some(false), Some(err))
            } else {
                // saw_init && saw_text -- apply confusion detection via eval framework
                let actual_tools_empty: Vec<String> = Vec::new();
                let actual_tools: &[String] = if saw_tool_use {
                    &["_tool_used".to_string()]
                } else {
                    &actual_tools_empty
                };
                let eval_input = eval::EvalInput {
                    output: &assistant_full_text,
                    expected_behavior: None,
                    expected_tools: None,
                    actual_tools: Some(actual_tools),
                    expected_protocols: None,
                    has_tools,
                };
                let confusion_result = eval::eval_confusion_detect(&eval_input);

                if confusion_result.passed == Some(false) {
                    (
                        "failed".to_string(),
                        Some(false),
                        Some(confusion_result.explanation),
                    )
                } else {
                    ("completed".to_string(), Some(true), None)
                }
            }
        };

        let _ = app_bg.emit(
            event_name::N8N_TEST_STATUS,
            N8nTestStatusEvent {
                test_id: test_id_bg,
                status,
                error,
                passed,
            },
        );
        })
        .catch_unwind()
        .await;

        if let Err(panic) = work {
            let msg = extract_panic_message(panic);
            tracing::error!(test_id = %test_id_for_panic, panic = %msg, "draft n8n test task panicked — marking test as failed");
            let _ = app_for_panic.emit(
                event_name::N8N_TEST_STATUS,
                N8nTestStatusEvent {
                    test_id: test_id_for_panic,
                    status: "failed".to_string(),
                    error: Some(format!("Internal error: test task panicked: {msg}")),
                    passed: Some(false),
                },
            );
        }
    });

    Ok(())
}

// =============================================================================
// Template preview draft ("Try it" -> "Run preview")
// =============================================================================
//
// The gallery's preview used to build its draft in TypeScript from
// `design_result.structured_prompt`, a field no shipped (v3) template payload
// carries: the click handler threw and the button looked dead on every
// built-in template. The modal now sends the stored payload untouched as
// `{ "name": .., "design_result": "<payload json>" }` and the flattening runs
// here, through the same `hydrate_recipe_refs` -> `normalize_v3_to_flat`
// mapping adoption uses, with the adoption questions' DEFAULTS standing in for
// answers. A preview is not an adoption: nothing is persisted.

/// Return `draft_json` unchanged unless it is a template-preview envelope, in
/// which case return the flat draft built from its `design_result`.
fn resolve_preview_draft(pool: &crate::db::DbPool, draft_json: String) -> Result<String, AppError> {
    let Ok(serde_json::Value::Object(envelope)) =
        serde_json::from_str::<serde_json::Value>(&draft_json)
    else {
        return Ok(draft_json);
    };
    if envelope.contains_key("system_prompt") {
        return Ok(draft_json);
    }
    let Some(raw_design) = envelope.get("design_result") else {
        return Ok(draft_json);
    };
    let design: serde_json::Value = match raw_design {
        serde_json::Value::String(s) => serde_json::from_str(s).map_err(|e| {
            AppError::Validation(format!(
                "Template preview: the stored design is not valid JSON ({e})"
            ))
        })?,
        other => other.clone(),
    };
    let name = envelope
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Template preview");
    let lookup = |id: &str| crate::db::repos::resources::recipes::get_by_id(pool, id);
    let draft = preview_draft_from_design(design, name, lookup)?;
    serde_json::to_string(&draft)
        .map_err(|e| AppError::Internal(format!("template preview: serialise draft: {e}")))
}

/// Build the flat draft `EphemeralPersona::from_draft_json` reads from a stored
/// design payload: a v3 template (hydrated and flattened) or a legacy flat
/// design that already carries `structured_prompt`.
fn preview_draft_from_design<F>(
    mut design: serde_json::Value,
    name: &str,
    lookup_recipe: F,
) -> Result<serde_json::Value, AppError>
where
    F: Fn(&str) -> Result<crate::db::models::RecipeDefinition, AppError>,
{
    if !design.is_object() {
        return Err(AppError::Validation(
            "Template preview: the stored design is not an object".into(),
        ));
    }
    let defaults = question_defaults(&design);
    crate::engine::template_v3::hydrate_recipe_refs(&mut design, lookup_recipe).map_err(|e| {
        AppError::Validation(format!(
            "Template preview: could not load the template's capabilities: {e}"
        ))
    })?;
    if crate::engine::template_v3::is_v3_shape(&design) {
        crate::engine::template_v3::normalize_v3_to_flat(&mut design);
    }

    // Only the prompt-bearing fields matter to a preview; the rest of a
    // hydrated v3 payload (use cases, flows) is adoption's business, and its
    // shapes are not all `AgentIr`-readable.
    let text = |k: &str| design.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let mut ir = crate::db::models::AgentIr {
        description: text("description"),
        system_prompt: text("system_prompt").or_else(|| text("full_prompt_markdown")),
        structured_prompt: design
            .get("structured_prompt")
            .filter(|v| v.is_object())
            .cloned(),
        ..Default::default()
    };
    let answers = crate::engine::adoption_answers::AdoptionAnswers {
        answers: defaults,
        questions: Vec::new(),
        credential_bindings: std::collections::HashMap::new(),
    };
    crate::engine::adoption_answers::substitute_variables(&mut ir, &answers);

    let sections = ir
        .structured_prompt
        .as_ref()
        .map(compose_preview_prompt)
        .unwrap_or_default();
    let system_prompt = if sections.trim().is_empty() {
        ir.system_prompt.clone().unwrap_or_default()
    } else {
        sections
    };
    if system_prompt.trim().is_empty() {
        return Err(AppError::Validation(
            "Template preview: this design has no prompt to run (no structured_prompt or persona block)".into(),
        ));
    }
    let description = ir.description.clone().or_else(|| {
        design
            .get("summary")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    });

    let mut draft = serde_json::json!({
        "name": name,
        "description": description,
        "system_prompt": system_prompt,
        "structured_prompt": ir.structured_prompt,
        "model_profile": null,
        "max_budget_usd": null,
        "design_context": null,
    });
    // A placeholder no default answered renders as the runtime's own
    // "not provided" marker, never as literal `{{param.x}}` template syntax.
    mark_unbound_in_strings(&mut draft);
    Ok(draft)
}

/// `{{param.KEY}}` -> default, from the design's adoption questions (keyed by
/// the `persona.parameters[KEY]` they map to, their `variable_name` and their
/// `id`) and `suggested_parameters[]`.
fn question_defaults(design: &serde_json::Value) -> std::collections::HashMap<String, String> {
    fn as_text(v: &serde_json::Value) -> Option<String> {
        match v {
            serde_json::Value::Null => None,
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Array(items) => Some(
                items
                    .iter()
                    .map(|i| {
                        i.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| i.to_string())
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            other => Some(other.to_string()),
        }
    }
    let mut out = std::collections::HashMap::new();
    if let Some(params) = design
        .get("suggested_parameters")
        .and_then(|v| v.as_array())
    {
        for p in params {
            let key = p.get("key").and_then(|v| v.as_str());
            let value = p
                .get("default")
                .or_else(|| p.get("value"))
                .and_then(as_text);
            if let (Some(k), Some(v)) = (key, value) {
                out.insert(k.to_string(), v);
            }
        }
    }
    if let Some(questions) = design.get("adoption_questions").and_then(|v| v.as_array()) {
        for q in questions {
            let Some(value) = q.get("default").and_then(as_text) else {
                continue;
            };
            let maps_to_key = q
                .get("maps_to")
                .and_then(|v| v.as_str())
                .and_then(|m| m.strip_prefix("persona.parameters["))
                .and_then(|m| m.strip_suffix(']'));
            for key in [
                maps_to_key,
                q.get("variable_name").and_then(|v| v.as_str()),
                q.get("id").and_then(|v| v.as_str()),
            ]
            .into_iter()
            .flatten()
            {
                out.entry(key.to_string()).or_insert_with(|| value.clone());
            }
        }
    }
    out
}

/// The system prompt text of a structured prompt, section by section (the
/// order the gallery's former TypeScript builder used).
fn compose_preview_prompt(sp: &serde_json::Value) -> String {
    let field = |k: &str| {
        sp.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let mut sections: Vec<String> = vec![field("identity"), field("instructions")];
    for (key, label) in [
        ("toolGuidance", "Tool Guidance"),
        ("errorHandling", "Error Handling"),
        ("examples", "Examples"),
    ] {
        let text = field(key);
        if !text.is_empty() {
            sections.push(format!("{label}:\n{text}"));
        }
    }
    if let Some(custom) = sp.get("customSections").and_then(|v| v.as_array()) {
        for s in custom {
            let label = s.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let content = s.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if !content.trim().is_empty() {
                sections.push(format!("{label}:\n{content}"));
            }
        }
    }
    sections.retain(|s| !s.is_empty());
    sections.join("\n\n")
}

fn mark_unbound_in_strings(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) if s.contains("param.") => {
            *s = crate::engine::recipe_parameters::mark_unbound_params(s);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(mark_unbound_in_strings),
        serde_json::Value::Object(map) => map.values_mut().for_each(mark_unbound_in_strings),
        _ => {}
    }
}

#[cfg(test)]
mod preview_draft_tests {
    use super::*;

    /// Every shipped template payload, as the gallery stores it in
    /// `design_result` (the file's `payload`).
    fn shipped_payloads() -> Vec<(String, serde_json::Value)> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/templates");
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("templates dir").flatten() {
                let path = entry.path();
                let file = entry.file_name().to_string_lossy().to_string();
                if file.starts_with('_') {
                    continue;
                }
                if path.is_dir() {
                    stack.push(path);
                } else if file.ends_with(".json") {
                    let raw = std::fs::read_to_string(&path).expect("read template");
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                        continue;
                    };
                    if let Some(payload) = v.get("payload") {
                        out.push((path.display().to_string(), payload.clone()));
                    }
                }
            }
        }
        out
    }

    fn seeded_pool() -> crate::db::DbPool {
        let pool = crate::db::init_test_db().expect("test db");
        crate::engine::recipe_seed::seed_recipes_from_bundle(&pool).expect("seed recipes");
        pool
    }

    #[test]
    fn a_v3_router_payload_previews_with_a_real_prompt() {
        let pool = seeded_pool();
        let raw = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../scripts/templates/productivity/router.json"),
        )
        .expect("router.json");
        let file: serde_json::Value = serde_json::from_str(&raw).expect("router parses");
        let envelope = serde_json::json!({
            "name": "Router",
            "design_result": file["payload"].to_string(),
        });
        let draft_json = resolve_preview_draft(&pool, envelope.to_string()).expect("preview draft");
        let ephemeral = EphemeralPersona::from_draft_json(&draft_json).expect("draft loads");
        assert!(!ephemeral.persona.system_prompt.trim().is_empty());
        assert_eq!(ephemeral.persona.name, "Router");
        assert!(
            !draft_json.contains("{{param."),
            "unresolved placeholder in {draft_json}"
        );
    }

    #[test]
    fn every_shipped_template_previews_without_placeholders() {
        let pool = seeded_pool();
        let lookup = |id: &str| crate::db::repos::resources::recipes::get_by_id(&pool, id);
        let payloads = shipped_payloads();
        assert!(
            payloads.len() >= 40,
            "found only {} template payloads",
            payloads.len()
        );
        let mut failures = Vec::new();
        for (path, payload) in payloads {
            match preview_draft_from_design(payload, "t", lookup) {
                Ok(draft) => {
                    let text = draft.to_string();
                    if draft["system_prompt"]
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .is_empty()
                    {
                        failures.push(format!("{path}: empty system_prompt"));
                    } else if text.contains("{{param.") {
                        failures.push(format!("{path}: literal {{{{param.}}}} left"));
                    }
                }
                Err(e) => failures.push(format!("{path}: {e}")),
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn a_question_default_answers_its_placeholder() {
        let design = serde_json::json!({
            "structured_prompt": { "identity": "Watch spend over {{param.spending_threshold}}.", "instructions": "Go." },
            "adoption_questions": [{
                "id": "aq_threshold",
                "default": "500",
                "maps_to": "persona.parameters[spending_threshold]",
            }],
        });
        let draft = preview_draft_from_design(design, "x", |_| {
            Err(AppError::NotFound("no recipes".into()))
        })
        .expect("legacy flat design previews");
        assert!(draft["system_prompt"]
            .as_str()
            .unwrap()
            .contains("over 500."));
    }

    #[test]
    fn a_legacy_flat_design_still_previews() {
        let design = serde_json::json!({
            "summary": "Old one",
            "structured_prompt": { "identity": "I am old.", "instructions": "Do it.", "toolGuidance": "Use x." },
        });
        let draft = preview_draft_from_design(design, "Legacy", |_| {
            Err(AppError::NotFound("no recipes".into()))
        })
        .expect("legacy previews");
        assert_eq!(
            draft["system_prompt"].as_str().unwrap(),
            "I am old.\n\nDo it.\n\nTool Guidance:\nUse x."
        );
        assert_eq!(draft["description"], "Old one");
    }

    #[test]
    fn a_design_with_no_prompt_is_a_visible_error() {
        let err = preview_draft_from_design(serde_json::json!({ "foo": 1 }), "x", |_| {
            Err(AppError::NotFound("no recipes".into()))
        })
        .expect_err("nothing to run");
        assert!(err.to_string().contains("no prompt"), "{err}");
    }

    #[test]
    fn a_plain_draft_passes_through_untouched() {
        let pool = crate::db::init_test_db().expect("test db");
        let raw = r#"{"system_prompt":"hi","name":"n"}"#.to_string();
        assert_eq!(resolve_preview_draft(&pool, raw.clone()).expect("ok"), raw);
    }
}
