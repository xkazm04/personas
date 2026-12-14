//! Persona execution runner. See [`README.md`](./README.md) for the module
//! map, pipeline stages, and invariants. Public entry point is
//! [`run_execution`]; every other helper is private to the `runner` module
//! or re-exported `pub(crate)` for a small, named set of callers
//! (build_session, tool_runner, mcp_tools).

mod credentials;
mod env;
pub use personas_engine::runner::globals;
pub(crate) mod hooks;
pub use personas_engine::runner::stages;
pub(crate) mod team_context;
pub use personas_engine::runner::workspace_gc;

// Cross-module re-exports. These paths are what external callers (outside
// `engine::runner`) see — matches the layout before the submodule split so no
// caller has to change.
pub(crate) use credentials::{
    force_refresh_credentials_for_tool, inject_connector_credentials, inject_credential,
    resolve_credential_env_vars,
};
pub(crate) use env::sanitize_env_name;

use super::events::emit_to;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::Mutex;

use super::cli_process::{read_line_within_capped_oob, CliProcessDriver, Clip, LineRead};
use super::event_registry::event_name;

use crate::db::models::{EpisodeExcerpt, Persona, PersonaResponsibility, PersonaToolDefinition};
use crate::db::repos::communication::manual_reviews as manual_review_repo;
use crate::db::repos::core::episodes as episode_repo;
use crate::db::repos::core::memories as mem_repo;
use crate::db::repos::core::responsibilities as resp_repo;
use crate::db::repos::core::settings as settings_repo;
use crate::db::repos::execution::executions as exec_repo;
use crate::db::repos::execution::tool_usage as usage_repo;
use crate::db::repos::resources::connectors as connector_repo;
use crate::db::repos::resources::team_memories as team_memory_repo;
use crate::db::repos::resources::teams as team_repo;
use crate::db::DbPool;

use super::failover;
use super::logger::ExecutionLogger;
use super::parser;
use super::prompt;
use super::provider::{self, PromptDelivery};

use self::credentials::inject_design_context_credentials;
use self::globals::{default_result, resolve_global_provider_settings};
use self::stages::RunnerStage;

/// Default per-execution stream timeout when `persona.timeout_ms <= 0`.
///
/// 11 minutes — deliberately above the Claude Code CLI 2.1.113 subagent-stall
/// cutoff (10 minutes) so the CLI's clearer mid-stream error surfaces before
/// personas' generic "timed out after 600s" fires. See
/// `.planning/handoffs/2026-04-17-claude-cli-2-1-111-adapter-drift.md` T6.
pub(crate) const DEFAULT_EXECUTION_TIMEOUT_MS: u64 = 660_000;

/// Per-line cap for the persona runner's stdout. A stream-json `user`
/// tool_result or `assistant` envelope carries a whole reply on one line, so
/// the shared 64 KB default clipped real records (7 of 13,355 logged lines).
/// Same 4 MB the build session took for the same reason.
const RUNNER_STDOUT_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Silence window per stdout read (same 300 s the shared reader uses).
const RUNNER_STDOUT_SILENCE: std::time::Duration = std::time::Duration::from_secs(300);

/// Read one stdout line, reporting a size/silence clip OUT OF BAND.
///
/// The runner feeds a parsing sink: a clipped prefix with an in-band
/// `...[truncated]` marker used to reach `parse_stream_line` as a mutant that
/// classified `Unknown` with no display, so the record vanished. The clip now
/// travels beside the bytes and the caller surfaces it
/// (`parser::parse_stream_line_bounded`). EOF and silence both end the loop
/// (`None`), as `read_line_limited` did.
async fn read_stdout_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<(String, Option<Clip>)>> {
    match read_line_within_capped_oob(reader, RUNNER_STDOUT_SILENCE, RUNNER_STDOUT_MAX_LINE_BYTES)
        .await?
    {
        (LineRead::Line(line), clip) => Ok(Some((line, clip))),
        (LineRead::Eof | LineRead::Silence, _) => Ok(None),
    }
}

/// Input key under which a dispatcher records the authoring worktree it
/// prepared for this run. Mirrors
/// `team_assignment_orchestrator::STEP_WORKTREE_KEY`; kept as its own const so
/// the runner does not reach into the orchestrator for a wire key.
const WORKTREE_ENVELOPE_KEY: &str = "_worktree";

/// The authoring-worktrees root as this process resolves it WITHOUT an
/// `AppHandle`.
///
/// `dev_tools::authoring_worktrees_root` reads `PERSONAS_DATA_DIR` first and
/// otherwise Tauri's app-data dir; this reads the same override and otherwise
/// the platform app-data dir the daemon lock already uses for the same
/// purpose. `run_execution` is handed no `AppHandle`, and a step's
/// `_worktree.path` arrives as an absolute path inside the execution's INPUT,
/// so it needs SOME root to check containment against before that path is
/// allowed to become a working directory.
///
/// If the two ever disagree on a platform, the envelope is rejected and the
/// run falls back to the pre-existing lane — the conservative direction.
fn authoring_worktrees_root_for_runner() -> PathBuf {
    use personas_engine::unattended_worktree::AUTHORING_WORKTREES_DIRNAME;
    let base = std::env::var("PERSONAS_DATA_DIR")
        .ok()
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(crate::daemon::lock::default_data_dir);
    base.join(AUTHORING_WORKTREES_DIRNAME)
}

/// Which lane decides an execution's working directory.
#[derive(Debug, PartialEq, Eq)]
enum ExecDirLane<'a> {
    /// `input_data._projectId`, validated against the persona's workspace.
    BoundProject(&'a std::path::Path),
    /// Per-execution git worktree of a `devProjectId`-pinned repo.
    ExecWorktree(&'a std::path::Path),
    /// A team step's authoring worktree (`_worktree` envelope).
    StepWorktree(&'a std::path::Path),
    /// A workspace-bound persona's `homeProjectId`.
    HomeProject(&'a std::path::Path),
    /// The per-persona scratch dir under the temp dir.
    Scratch,
}

/// The working-directory precedence, as one pure decision: an explicit
/// per-execution project binding first, then the pinned repo's per-execution
/// worktree, then a team step's worktree, then the persona's home project,
/// then scratch. Pure so the order is tested rather than read off a `match`.
fn pick_exec_dir_lane<'a>(
    bound_project: Option<&'a std::path::Path>,
    exec_worktree: Option<&'a std::path::Path>,
    step_worktree: Option<&'a std::path::Path>,
    home_project: Option<&'a std::path::Path>,
) -> ExecDirLane<'a> {
    if let Some(p) = bound_project {
        ExecDirLane::BoundProject(p)
    } else if let Some(p) = exec_worktree {
        ExecDirLane::ExecWorktree(p)
    } else if let Some(p) = step_worktree {
        ExecDirLane::StepWorktree(p)
    } else if let Some(p) = home_project {
        ExecDirLane::HomeProject(p)
    } else {
        ExecDirLane::Scratch
    }
}

/// A cheap fingerprint of a git work tree: the branch `HEAD` points at (or
/// `HEAD` itself when detached) and the number of dirty paths.
///
/// `None` when the directory is not a work tree, or git is not on PATH — the
/// tripwire then simply does not arm, which is the only honest answer.
async fn git_worktree_fingerprint(root: &std::path::Path) -> Option<(String, usize)> {
    // Through the app's one git argv owner, so its hardening flags and the
    // no-console-window flag apply here too (spawning-a-cli-subprocess golden
    // path). A non-zero exit comes back as `Err`, which is the same "not a work
    // tree / no git" answer as before.
    use personas_engine::git_checkpoint::run_git;
    let head = run_git(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .ok()?;
    let status = run_git(root, &["status", "--porcelain"]).await.ok()?;
    Some((
        head.trim().to_string(),
        status.lines().filter(|l| !l.trim().is_empty()).count(),
    ))
}

/// The tripwire's verdict: did a run that stood in the operator's OWN checkout
/// leave it somewhere else? `None` means nothing to report.
///
/// Blocking git verbs inside a CLI child is not feasible, so detect-and-report
/// is the honest guard. Both halves matter on their own: a moved HEAD is the
/// `git checkout -b` that parks the only checkout off its main branch, and new
/// dirt is uncommitted work the operator did not make and will not expect.
fn describe_checkout_drift(before: &(String, usize), after: &(String, usize)) -> Option<String> {
    let (before_branch, before_dirty) = before;
    let (after_branch, after_dirty) = after;
    let mut parts = Vec::new();
    if before_branch != after_branch {
        parts.push(format!("HEAD moved {before_branch} -> {after_branch}"));
    }
    if after_dirty > before_dirty {
        parts.push(format!(
            "{} new uncommitted path(s) ({before_dirty} -> {after_dirty})",
            after_dirty - before_dirty
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

/// Load the living-agent prompt inputs (spark `living-agent-core`, WP2): the
/// persona's ACTIVE standing charters and the last 8 rows of its episodic
/// record, mapped to [`EpisodeExcerpt`] and reversed to OLDEST-FIRST (the
/// order `## Recent Episodes (oldest first)` renders in).
///
/// Best-effort by contract: a failed read logs a `tracing::warn!` and
/// degrades to empty — the living-agent tables being unhappy must never fail
/// an execution, a preview, or a dry run. Shared by the runner main path,
/// `preview_execution` / `prepare_persona_execution`, `preview_prompt`, and
/// `dry_run_persona` so all five surfaces assemble the same prompt.
pub fn load_living_prompt_inputs(
    pool: &DbPool,
    persona_id: &str,
) -> (Vec<PersonaResponsibility>, Vec<EpisodeExcerpt>) {
    let responsibilities = match resp_repo::list_by_persona(pool, persona_id, false) {
        Ok(list) => list.into_iter().filter(|r| r.status == "active").collect(),
        Err(e) => {
            tracing::warn!(persona_id, error = %e, "living-agent: responsibilities load failed (non-fatal)");
            Vec::new()
        }
    };
    // `list_recent` returns newest-first; the prompt section reads oldest-first.
    let recent_episodes = match episode_repo::list_recent_with_runs(pool, persona_id, 8) {
        Ok(eps) => eps
            .into_iter()
            .rev()
            .map(|(e, run)| EpisodeExcerpt {
                id: e.id,
                role: e.role,
                source: e.source,
                body_excerpt: e.body_excerpt,
                created_at: e.created_at,
                charter: run.charter,
                run_status: run.status,
                run_duration_ms: run.duration_ms,
                business_outcome: run.business_outcome,
                blocker: run.error_message,
            })
            .collect(),
        Err(e) => {
            tracing::warn!(persona_id, error = %e, "living-agent: episodes load failed (non-fatal)");
            Vec::new()
        }
    };
    (responsibilities, recent_episodes)
}
use super::trace::{SpanType, TraceCollector, TraceSpanEvent};
use super::types::*;

/// Run a persona execution: spawn Claude CLI, stream output, capture results.
///
/// Supports automatic provider failover: if the primary provider fails with a
/// retryable error (binary not found, rate limited, session limit), the next
/// available provider/model in the failover chain is tried automatically.
#[allow(clippy::too_many_arguments)]
pub async fn run_execution(
    emitter: Arc<dyn super::events::ExecutionEventEmitter>,
    pool: DbPool,
    execution_id: String,
    persona: Persona,
    tools: Vec<PersonaToolDefinition>,
    input_data: Option<serde_json::Value>,
    log_dir: PathBuf,
    child_pids: Arc<Mutex<HashMap<String, u32>>>,
    cancelled: Arc<AtomicBool>,
    continuation: Option<Continuation>,
    chain_trace_id: Option<String>,
    circuit_breaker: Arc<super::failover::ProviderCircuitBreaker>,
) -> ExecutionResult {
    let start_time = std::time::Instant::now();

    // Initialize trace collector for structured execution tracing
    let trace = TraceCollector::new(&execution_id, &persona.id, chain_trace_id);

    // -- Pipeline Stage: Validate -----------------------------------------
    // Covers setup, workspace resolution, model parsing, and credential resolution.
    let validate_stage = trace.start_span(
        SpanType::PipelineStage,
        RunnerStage::Validate.label(),
        None,
        Some(serde_json::json!({
            "pipeline_stage": RunnerStage::Validate.key(),
            "boundary": RunnerStage::Validate.boundary(),
        })),
    );

    // Hook emit site — `hooks::ObservationPoint::TaskStart`. Observers only:
    // nothing registered here can refuse the run or change an argument, so
    // this sits wherever it reads best rather than at a position defended by
    // an ordering invariant. The payload closure is not called when nothing is
    // registered.
    hooks::emit(hooks::ObservationPoint::TaskStart, || {
        hooks::RunEvent::starting(
            hooks::ObservationPoint::TaskStart,
            &execution_id,
            &persona.id,
        )
    });

    // Set up logger
    let mut logger = match ExecutionLogger::new(&log_dir, &execution_id) {
        Ok(l) => l,
        Err(e) => {
            return ExecutionResult {
                success: false,
                error: Some(format!("Failed to create log file: {e}")),
                duration_ms: 0,
                ..default_result()
            };
        }
    };

    let log_file_path = logger.path().to_string_lossy().to_string();

    // Resolve workspace (home-team) defaults via the centralised cascade:
    // persona-level > workspace-level > global-level.
    // `config_merge::resolve_effective_config` logs which tier supplied each
    // value so the priority order is visible in traces.
    let workspace = persona
        .home_team_id
        .as_deref()
        .and_then(|tid| team_repo::get_by_id(&pool, tid).ok());

    let effective =
        super::config_merge::resolve_effective_config(&pool, &persona, workspace.as_ref());

    // Apply the resolved effective values back onto the persona so that
    // downstream code (prompt building, budget enforcement, etc.) sees the
    // cascaded result without duplicating the fallback logic.
    let mut persona = persona;
    if let Some(ref model_json) = effective.model.value {
        // Reconstruct a ModelProfile JSON that reflects all resolved fields,
        // preserving any agent-level fields not part of the cascade.
        let mut base = persona
            .model_profile
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();

        base.insert(
            "model".into(),
            serde_json::Value::String(model_json.clone()),
        );
        if let Some(ref p) = effective.provider.value {
            base.insert("provider".into(), serde_json::Value::String(p.clone()));
        }
        if let Some(ref u) = effective.base_url.value {
            base.insert("base_url".into(), serde_json::Value::String(u.clone()));
        }
        if let Some(ref t) = effective.auth_token.value {
            base.insert("auth_token".into(), serde_json::Value::String(t.clone()));
        }
        if let Some(ref c) = effective.prompt_cache_policy.value {
            base.insert(
                "prompt_cache_policy".into(),
                serde_json::Value::String(c.clone()),
            );
        }
        persona.model_profile = Some(serde_json::to_string(&base).unwrap_or_default());
    } else if effective.provider.value.is_some() || effective.base_url.value.is_some() {
        // No model but other profile fields resolved — still build the JSON
        let mut base = serde_json::Map::new();
        if let Some(ref p) = effective.provider.value {
            base.insert("provider".into(), serde_json::Value::String(p.clone()));
        }
        if let Some(ref u) = effective.base_url.value {
            base.insert("base_url".into(), serde_json::Value::String(u.clone()));
        }
        if let Some(ref t) = effective.auth_token.value {
            base.insert("auth_token".into(), serde_json::Value::String(t.clone()));
        }
        persona.model_profile = Some(serde_json::to_string(&base).unwrap_or_default());
    }
    persona.max_budget_usd = effective.max_budget_usd.value;
    persona.max_turns = effective.max_turns.value;

    // Parse model profile
    let mut model_profile = prompt::parse_model_profile(persona.model_profile.as_deref());

    // F10: declarative model-routing cascade. Only fills the model when the persona
    // has no explicit one — an explicit model_profile.model always wins (mirroring
    // fabro's "explicit node attr beats stylesheet"). Lets operators tier models by
    // persona category/id without editing each persona.
    if model_profile
        .as_ref()
        .and_then(|p| p.model.as_ref())
        .is_none()
    {
        if let Some(resolved) = crate::engine::model_routing::resolve_for_persona(&pool, &persona) {
            let profile = model_profile.get_or_insert_with(Default::default);
            profile.model = Some(resolved.model);
            if profile.effort.is_none() {
                profile.effort = resolved.effort;
            }
        }
    }

    // Resolve global provider settings (Ollama, LiteLLM) from app settings DB
    if let Some(ref mut profile) = model_profile {
        resolve_global_provider_settings(&pool, profile);
    }

    // Workspace shared instructions -- appended to the prompt later
    let workspace_instructions = workspace
        .as_ref()
        .and_then(|ws| ws.shared_instructions.clone())
        .filter(|s| !s.trim().is_empty());

    // Apply Continuation: SessionResume uses --resume CLI args,
    // PromptHint injects a hint into the input data for the prompt.
    let mut input_data = input_data;
    let is_session_resume = matches!(continuation, Some(Continuation::SessionResume(_)));

    // Detect ops chat mode — suppresses protocol dispatch (no messages, memories, events)
    let is_ops_mode = input_data
        .as_ref()
        .and_then(|d| d.get("_ops"))
        .and_then(|f| f.as_bool())
        .unwrap_or(false);

    // Phase C3 — simulation runs preserve protocol storage but skip outbound
    // notification delivery (real Slack/email pushes). Set by `simulate_use_case`.
    let is_simulation_mode = input_data
        .as_ref()
        .and_then(|d| d.get("_simulation"))
        .and_then(|f| f.as_bool())
        .unwrap_or(false);

    // Phase C5 — capability attribution. The dispatched charter's id is
    // expanded into `input_data._responsibility` by `execute_persona` (see
    // commands/execution/executions.rs §1b; WP2 — replaces `_use_case`).
    // Resolve the charter row here (ownership-checked — the key is
    // payload-reachable) and recover the legacy use-case id it was minted
    // from: memory scoping, the dim gates and the per-UC model override all
    // still key on `use_case_id` until the WP4 cutover.
    let focused_charter: Option<PersonaResponsibility> = input_data
        .as_ref()
        .and_then(|d| d.get("_responsibility"))
        .and_then(|v| v.as_str())
        .and_then(|id| resp_repo::get_by_id(&pool, id).ok().flatten())
        .filter(|c| c.persona_id == persona.id);
    let mut execution_use_case_id: Option<String> = focused_charter
        .as_ref()
        .and_then(|c| c.spec.migrated_from_use_case_id.clone());

    // 2026-05-05 — fallback to the execution row's `use_case_id` column.
    // Trigger-fired executions (event_listener cascade, schedule wakeup,
    // webhook, polling, etc.) populate `persona_executions.use_case_id`
    // from `trigger.use_case_id` but DON'T expand `_use_case` into
    // input_data — input_data carries the event payload instead. Without
    // this fallback every cascade execution loses capability attribution
    // and lands on the permissive default policy, so memory_policy /
    // review_policy gates that should drop output get bypassed. SQL audit
    // on the rapid-validation cohort showed Service Health Monitor's
    // self-emitted `service_monitor.incident.reported` event re-fired its
    // own listener trigger six times; only the first execution (test fire
    // with explicit useCaseId) had use_case_id propagated to dispatch.
    if execution_use_case_id.is_none() {
        if let Ok(row) = crate::db::repos::execution::executions::get_by_id(&pool, &execution_id) {
            execution_use_case_id = row.use_case_id;
        }
    }

    // Phase 9 of EXEC-VERIF-PLAN — per-UC model override. When the triggering
    // capability declares `model_override`, seed the primary model before the
    // failover chain builds. Accepted shapes:
    //   "haiku"                                    — bare model name string
    //   { "model": "claude-haiku-4-5-20251001" }   — full ModelProfile-shaped object
    // Fields other than `model` on the object merge into the persona's base
    // profile (provider, temperature, etc.). If no override: untouched.
    let mut engine_mode: Option<String> = None;
    // Which fields an explicit override named - the only thing the difficulty
    // step further down yields to (see `prompt::OverrideNamed`).
    let mut override_named = prompt::OverrideNamed::default();
    if let (Some(uc_id), Some(ref dc_json)) = (&execution_use_case_id, &persona.design_context) {
        if let Ok(dc) = serde_json::from_str::<serde_json::Value>(dc_json) {
            let uc_value = crate::engine::design_context::pick_use_cases_array(&dc)
                .and_then(|arr| {
                    arr.iter()
                        .find(|uc| uc.get("id").and_then(|i| i.as_str()) == Some(uc_id.as_str()))
                })
                .cloned();
            // Mixed engine (docs/plans/mixed-engine-byom.md): this capability
            // opted into the local delegate tool. "mixed" = delegate as helper
            // for simple subtasks; "local_first" = composer mode (Claude plans
            // + validates, the delegate produces ALL middle content). Resolved
            // into sidecar env at MCP install; the prompt gains the matching
            // doctrine section.
            engine_mode = uc_value
                .as_ref()
                .and_then(|uc| uc.get("engine_mode"))
                .and_then(|v| v.as_str())
                .map(|m| m.to_ascii_lowercase())
                .filter(|m| m == "mixed" || m == "local_first");
            let uc_override = uc_value
                .as_ref()
                .and_then(|uc| uc.get("model_override"))
                .filter(|v| !v.is_null())
                .cloned();

            if let Some(override_val) = uc_override {
                override_named = prompt::OverrideNamed::of(Some(&override_val));
                let base_profile = model_profile.clone().unwrap_or_default();
                let merged = match override_val {
                    serde_json::Value::String(model_name) => ModelProfile {
                        model: Some(model_name),
                        ..base_profile
                    },
                    serde_json::Value::Object(_) => {
                        // Parse the override as a partial ModelProfile. Fields set on
                        // the override win; missing fields fall back to the persona default.
                        match serde_json::from_value::<ModelProfile>(override_val.clone()) {
                            Ok(override_profile) => ModelProfile {
                                model: override_profile.model.or(base_profile.model),
                                provider: override_profile.provider.or(base_profile.provider),
                                ..base_profile
                            },
                            Err(e) => {
                                tracing::warn!(
                                    use_case_id = %uc_id,
                                    error = %e,
                                    "Per-UC model_override unparseable as ModelProfile; using persona default",
                                );
                                base_profile
                            }
                        }
                    }
                    _ => base_profile,
                };
                tracing::info!(
                    use_case_id = %uc_id,
                    model = ?merged.model,
                    "Applied per-UC model override",
                );
                model_profile = Some(merged);
            }
        }
    }

    // Charter-direct dispatch (WP2): no design-context row to read
    // engine_mode from — fall back to the charter spec's engineMode.
    if engine_mode.is_none() {
        engine_mode = focused_charter
            .as_ref()
            .and_then(|c| c.spec.engine_mode.as_deref())
            .map(|m| m.to_ascii_lowercase())
            .filter(|m| m == "mixed" || m == "local_first");
    }

    // Difficulty routing for a focused charter (spark
    // `resource-aware-orchestration`, order per operator decision Q15):
    // override > the charter's DECLARED difficulty > the persona's own profile
    // > the `model_routing` cascade rule > the sonnet floor below. The persona
    // profile and the cascade rule were resolved above; the difficulty
    // outranks both, so it REPLACES the model and the effort - except a field
    // the override named. Only a profile the charter DECLARED routes: an
    // untagged charter keeps the persona's model and falls through to the
    // floor exactly as before. `execute_persona_inner` applies the same step
    // for a capability dispatch (idempotent here); this covers a charter
    // focused by payload alone. A charter dispatched directly has no
    // design-context row, so its override is read off `spec.modelOverride`,
    // the same fallback `execute_persona_inner` takes.
    if let Some(ch) = focused_charter.as_ref() {
        if override_named == prompt::OverrideNamed::default() {
            override_named = prompt::OverrideNamed::of(
                ch.spec
                    .model_override
                    .clone()
                    .map(serde_json::Value::String)
                    .as_ref(),
            );
        }
        model_profile = prompt::fill_profile_from_routing(
            model_profile.take(),
            override_named,
            None,
            ch.spec
                .resource_profile
                .as_ref()
                .and_then(|p| p.declared_difficulty()),
        );
    }

    // Capability-tier floor — the single authoritative chokepoint for EVERY
    // execution entry path (command, team-step, chain/event cascade, schedule).
    // When neither the capability's `model_override` nor the persona's
    // `model_profile` names a model, a persona execution must NOT silently
    // inherit the CLI ACCOUNT DEFAULT — observed live as `claude-opus-4-8[1m]`,
    // the dominant fleet cost leak. Chain/event-fired executions (NULL trigger
    // `use_case_id`, no `model_profile`) were slipping past the per-path floors
    // in `execute_persona_inner` and the team orchestrator and landing on the
    // account default. Pin sonnet here per the recipe-bake doctrine ("no
    // override = sonnet default"). Only applies to the Anthropic provider with
    // no model set; a non-Anthropic/BYOM profile or any explicit model is left
    // untouched, and an explicit per-UC override already won above.
    {
        let provider_is_anthropic = model_profile
            .as_ref()
            .and_then(|p| p.provider.as_deref())
            .map(|pr| pr.trim().is_empty() || pr.eq_ignore_ascii_case("anthropic"))
            .unwrap_or(true);
        let model_missing = model_profile
            .as_ref()
            .and_then(|p| p.model.as_deref())
            .map(|m| m.trim().is_empty())
            .unwrap_or(true);
        if provider_is_anthropic && model_missing {
            let mut p = model_profile.take().unwrap_or_default();
            p.model = Some(prompt::DEFAULT_CAPABILITY_MODEL.to_string());
            model_profile = Some(p);
            tracing::debug!(
                execution_id = %execution_id,
                "model-tier floor applied — no capability/persona model resolved, pinned sonnet default",
            );
        }
    }

    if let Some(Continuation::PromptHint(ref hint)) = continuation {
        let mut obj = input_data
            .as_ref()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        obj.insert(
            "_resume_hint".to_string(),
            serde_json::Value::String(hint.clone()),
        );
        input_data = Some(serde_json::Value::Object(obj));
    }

    // -- Capability contract pre-check ------------------------------------
    // Surface unmet dependency contracts (missing credentials, personas, etc.)
    // as a trace warning *before* the hard credential resolution gate.
    // This gives the UI and healing system richer diagnostics.
    {
        let contract_report =
            super::capability_contract::validate_persona_contracts(&pool, &persona.id);
        if let Ok(ref report) = contract_report {
            if !report.all_satisfied {
                let issues: Vec<String> = report.unmet.iter().map(|u| u.reason.clone()).collect();
                let msg = format!(
                    "Capability contract pre-check: {} unmet requirement(s): {}",
                    issues.len(),
                    issues.join("; ")
                );
                tracing::warn!(persona_id = %persona.id, "{}", msg);
                logger.log(&format!("[WARN] {msg}"));
            }
        }
    }

    // Inject decrypted service credentials as env vars (with OAuth token refresh)
    let cred_span = trace.start_span(
        SpanType::CredentialResolution,
        "Credential Resolution",
        None,
        Some(serde_json::json!({ "tool_count": tools.len() })),
    );
    let (mut cred_env, mut cred_hints, cred_failures, mut injected_connectors, _cred_ids) =
        resolve_credential_env_vars(&pool, &tools, &persona.id, &persona.name).await;

    // Second pass: inject credentials for ALL connectors referenced in the persona's
    // design_context, not just those matched by tool name. This ensures that generic
    // tools like http_request can access connector credentials (e.g. alpha_vantage API key)
    // even if the tool name doesn't match the connector name.
    inject_design_context_credentials(
        &pool,
        &persona,
        &mut cred_env,
        &mut cred_hints,
        &mut injected_connectors,
        &persona.id,
        &persona.name,
    )
    .await;

    // Resolve connector usage hints (metadata.llm_usage_hint) for every
    // connector whose credentials were actually injected. Passed into
    // assemble_prompt below so the system prompt includes a Connector Usage
    // Reference section -- saves the agent from exploratory API calls.
    let connector_usage_hints: Vec<prompt::ResolvedConnectorHint> = {
        let mut resolved: Vec<prompt::ResolvedConnectorHint> = Vec::new();
        if !injected_connectors.is_empty() {
            if let Ok(all_conns) = connector_repo::get_all(&pool) {
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                for name in &injected_connectors {
                    if !seen.insert(name.clone()) {
                        continue;
                    }
                    let Some(conn) = all_conns.iter().find(|c| &c.name == name) else {
                        continue;
                    };
                    let Some(meta_str) = conn.metadata.as_deref() else {
                        continue;
                    };
                    let parsed: Option<crate::db::models::ConnectorMetadataPartial> =
                        serde_json::from_str(meta_str).ok();
                    if let Some(partial) = parsed {
                        if let Some(hint) = partial.llm_usage_hint {
                            resolved.push(prompt::ResolvedConnectorHint {
                                name: conn.name.clone(),
                                label: conn.label.clone(),
                                hint,
                            });
                        }
                    }
                }
            }
        }
        resolved
    };

    trace.end_span(&cred_span, None, None, None, None);

    if !cred_failures.is_empty() {
        let msg = format!(
            "Credential decryption failed for: {}. Re-enter or rotate these credentials before retrying.",
            cred_failures.join(", ")
        );
        trace.end_span_error(&validate_stage, &msg);
        logger.log(&format!("[ABORT] {}", msg));
        logger.close();
        let duration_ms = start_time.elapsed().as_millis() as u64;
        let final_trace = trace.finalize(None, None, None, Some(msg.clone()));
        let _ = crate::db::repos::execution::traces::save(&pool, &final_trace);

        emit_to(
            &*emitter,
            event_name::EXECUTION_OUTPUT,
            &ExecutionOutputEvent {
                execution_id: execution_id.clone(),
                line: format!("[ERROR] {msg}"),
            },
        );
        emit_to(
            &*emitter,
            event_name::EXECUTION_STATUS,
            &ExecutionStatusEvent {
                execution_id: execution_id.clone(),
                status: ExecutionState::Failed,
                error: Some(msg.clone()),
                duration_ms: Some(duration_ms),
                cost_usd: None,
            },
        );

        let _ = exec_repo::update_status(
            &pool,
            &execution_id,
            crate::db::models::UpdateExecutionStatus {
                status: ExecutionState::Failed,
                error_message: Some(msg.clone()),
                duration_ms: Some(duration_ms as i64),
                ..Default::default()
            },
        );

        return ExecutionResult {
            success: false,
            error: Some(msg),
            log_file_path: Some(log_file_path),
            duration_ms,
            trace_id: Some(final_trace.trace_id.clone()),
            ..default_result()
        };
    }

    let cred_env_clone = cred_env.clone();

    // Load engine kind once and reuse for both config snapshot and provider selection
    let engine_kind = {
        let raw =
            crate::db::repos::core::settings::get(&pool, crate::db::settings_keys::CLI_ENGINE)
                .ok()
                .flatten();
        match raw {
            Some(ref s) if s.parse::<provider::EngineKind>().is_err() => {
                let kind = provider::EngineKind::from_setting(s);
                emit_to(
                    &*emitter,
                    event_name::ENGINE_FALLBACK,
                    &serde_json::json!({
                        "requested": s,
                        "actual": kind.as_setting(),
                    }),
                );
                kind
            }
            Some(ref s) => provider::EngineKind::from_setting(s),
            None => provider::EngineKind::ClaudeCode,
        }
    };

    // The persona's spawn guardrails (budget cap, turn cap, positive tool
    // roster), resolved ONCE and shared by the config snapshot, the HTTP
    // dispatch and BOTH CLI spawn shapes below (fresh and resumed), so the
    // record states exactly what the argv carries. `allowed_tools: None` =
    // undeclared, which is every persona until an operator sets the parameter.
    let guardrails = personas_engine::prompt::PersonaGuardrails::resolve(&persona);
    let declared_roster = guardrails.allowed_tools.clone();

    // Assemble immutable ExecutionConfig snapshot from all resolved sources.
    // This is the single source of truth for what config this execution used.
    let execution_config = ExecutionConfig {
        model_profile: model_profile
            .as_ref()
            .map(RedactedModelProfile::from_profile),
        engine: engine_kind.as_setting().to_string(),
        // The caps actually emitted as flags (a non-positive value emits none,
        // so it is recorded as none).
        max_budget_usd: guardrails.max_budget_usd,
        max_turns: guardrails.max_turns,
        timeout_ms: {
            let ceiling = super::ENGINE_MAX_EXECUTION_MS;
            if persona.timeout_ms > ceiling {
                tracing::warn!(
                    persona_id = %persona.id,
                    configured_ms = persona.timeout_ms,
                    ceiling_ms = ceiling,
                    "Persona timeout_ms exceeds engine ceiling — clamped to {}ms ({}min)",
                    ceiling,
                    ceiling / 60_000,
                );
                ceiling
            } else {
                persona.timeout_ms
            }
        },
        has_workspace_instructions: workspace_instructions.is_some(),
        workspace_id: persona.home_team_id.clone(),
        tool_names: tools.iter().map(|t| t.name.clone()).collect(),
        // Roster measurement. `None` is the honest CLI default: with no
        // `--allowedTools` the roster belongs to Claude Code and personas
        // cannot count it. A declared roster makes the size a recorded fact on
        // the same row as duration_ms/cost_usd. The HTTP branch below
        // overwrites both with the exact assembled array.
        tool_roster_size: declared_roster.as_ref().map(|r| r.len()),
        tool_roster_bytes: None,
        tool_roster_source: guardrails.tool_roster_source().to_string(),
        credential_connectors: cred_hints.to_vec(),
        routing_rule: None, // Set after BYOM policy evaluation in spawn stage
        compliance_rule: None,
        continuation_mode: match &continuation {
            None => "none".to_string(),
            Some(Continuation::PromptHint(_)) => "prompt_hint".to_string(),
            Some(Continuation::SessionResume(_)) => "session_resume".to_string(),
        },
        assembled_at: chrono::Utc::now().to_rfc3339(),
    };

    trace.end_span_ok(&validate_stage);

    // -- Pipeline Stage: SpawnEngine --------------------------------------
    // Covers prompt assembly, provider failover, and CLI process spawn.
    let spawn_engine_stage = trace.start_span(
        SpanType::PipelineStage,
        RunnerStage::SpawnEngine.label(),
        None,
        Some(serde_json::json!({
            "pipeline_stage": RunnerStage::SpawnEngine.key(),
            "boundary": RunnerStage::SpawnEngine.boundary(),
        })),
    );

    // Project-bound execution (`input_data._projectId`): an explicit,
    // per-execution binding to a registered project in the persona's own
    // workspace. The management API refused a bad binding before queueing;
    // this is the second check, because the project can be deleted, switched
    // off or moved out of the workspace between queue and run. A binding that
    // no longer holds FAILS the run — falling back to the scratch dir would
    // report success for work that never touched the project's folder.
    let bound_project: Option<crate::db::models::DevProject> =
        match crate::db::execution_project::bound_project_for_input(
            &pool,
            persona.home_team_id.as_deref(),
            input_data.as_ref(),
        ) {
            Ok(p) => p,
            Err(e) => {
                let err_msg = format!("Project binding refused ({}): {}", e.code(), e.message());
                logger.log(&format!("[PROJECT] {err_msg}"));
                let _ = exec_repo::update_status(
                    &pool,
                    &execution_id,
                    crate::db::models::UpdateExecutionStatus {
                        status: ExecutionState::Failed,
                        error_message: Some(err_msg.clone()),
                        duration_ms: Some(start_time.elapsed().as_millis() as i64),
                        ..Default::default()
                    },
                );
                return ExecutionResult {
                    success: false,
                    error: Some(err_msg),
                    log_file_path: Some(log_file_path),
                    duration_ms: start_time.elapsed().as_millis() as u64,
                    ..default_result()
                };
            }
        };
    let bound_project_dir: Option<std::path::PathBuf> = bound_project
        .as_ref()
        .map(|p| std::path::PathBuf::from(p.root_path.as_str()));

    // Per-execution git-worktree isolation (Slice C, DEFAULT-OFF). When the
    // `execution_worktree_isolation` setting is ON and this persona is pinned
    // to a dev_project whose root_path is a git work tree, give THIS execution
    // its own worktree on branch `personas/exec/<id>`. Two concurrent
    // executions against the same repo then write disjoint working dirs instead
    // of clobbering the shared per-persona scratch dir. The branch is left for
    // review on completion (no auto-merge — see finalize). Resolved here (before
    // exec_dir) so the worktree path can become both the cwd and the
    // CODEBASE_ROOT_PATH override below. Any failure falls back to the
    // non-isolated path and never fails the execution.
    let exec_worktree: Option<
        crate::commands::infrastructure::dev_tools::workspace::ExecutionWorkspace,
    > = {
        let isolation_on = crate::db::repos::core::settings::get(
            &pool,
            crate::db::settings_keys::EXECUTION_WORKTREE_ISOLATION,
        )
        .ok()
        .flatten()
        .as_deref()
            == Some("true");
        // Isolation is for `devProjectId` pins only. An explicit `_projectId`
        // binding names the folder the caller wants written, and wins.
        if isolation_on && bound_project.is_some() {
            logger.log(
                "[WORKTREE] isolation skipped: this execution is bound to a project by `_projectId`",
            );
            None
        } else if isolation_on {
            // Resolve the pinned dev_project's repo root the same robust way the
            // CODEBASE_* injection does below: read `devProjectId` from the raw
            // design_context JSON (the strict struct parse would drop it), then
            // look up dev_projects.root_path via the repo.
            let repo_root: Option<std::path::PathBuf> = persona
                .design_context
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .and_then(|v| {
                    v.get("devProjectId")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string())
                })
                .and_then(|id| crate::db::repos::dev_tools::get_project_by_id(&pool, &id).ok())
                .map(|p| std::path::PathBuf::from(p.root_path.as_str()))
                .filter(|p| p.join(".git").exists());
            match repo_root {
                Some(root) => {
                    match crate::commands::infrastructure::dev_tools::workspace::ExecutionWorkspace::new_for_execution(
                        &root,
                        &execution_id,
                    ) {
                        Ok(ws) => {
                            logger.log(&format!(
                                "[WORKTREE] isolated execution in {} on branch personas/exec/{}",
                                ws.path().display(),
                                execution_id
                            ));
                            Some(ws)
                        }
                        Err(e) => {
                            logger.log(&format!(
                                "[WORKTREE] isolation requested but worktree create failed ({e}); falling back to shared per-persona dir"
                            ));
                            None
                        }
                    }
                }
                None => {
                    logger.log(
                        "[WORKTREE] isolation requested but persona has no pinned git dev_project; falling back to shared per-persona dir",
                    );
                    None
                }
            }
        } else {
            None
        }
    };

    // The HOME project of a workspace-bound persona (the Architect): the
    // repository its documents belong in. Resolved only when the persona has NO
    // codebase pin of its own — a project-bound persona already answers this
    // question with `devProjectId` and its worktree, and this must never move
    // an App Master's run.
    //
    // Why an execution needs it: the Architect's charters produce documents, not
    // code, and until now a document run had a scratch directory under the
    // system temp dir for a working directory. The design it wrote landed there
    // and the platform project's repository stayed empty.
    let home_project_dir: Option<std::path::PathBuf> = {
        let dc = persona.design_context.as_deref();
        if bound_project.is_some() {
            // The per-execution binding wins over the persona's home.
            None
        } else if personas_engine::design_context::pinned_project_id(dc).is_some() {
            None
        } else {
            personas_engine::design_context::home_project_id(dc)
                .and_then(|id| crate::db::repos::dev_tools::get_project_by_id(&pool, &id).ok())
                .map(|p| std::path::PathBuf::from(p.root_path.as_str()))
                // A recorded root that is not on this machine any more is not a
                // working directory. Falling through to the scratch dir keeps
                // the run alive, which is the behaviour every such run had
                // before this pin existed.
                .filter(|p| p.is_dir())
        }
    };

    // A team-assignment step is PREPARED an authoring worktree by the
    // orchestrator (`isolate_step_in_worktree`), which records it in the step's
    // input under `_worktree`. That envelope was prompt-only: the runner's cwd
    // ignored it entirely, so the worker read "work in <worktree>" while
    // STANDING IN the project root, and a `git checkout -b` + commit landed in
    // the operator's only checkout (2026-09-09, execution eac14cbe — the root
    // left on a feature branch, 40 commits behind, 23 dirty paths).
    //
    // Honor it as the real cwd, with containment: the path must exist, be a
    // directory, and live under the authoring-worktrees root. An absolute path
    // arriving in an execution's INPUT does not get to point the run anywhere
    // it likes. A rejected envelope simply falls through to the lanes below —
    // exactly today's behaviour — and says why in the log.
    let step_worktree_dir: Option<std::path::PathBuf> = {
        let declared = input_data
            .as_ref()
            .and_then(|d| d.get(WORKTREE_ENVELOPE_KEY))
            .and_then(|w| w.get("path"))
            .and_then(|p| p.as_str())
            .map(std::path::PathBuf::from);
        match declared {
            None => None,
            Some(path) if bound_project.is_some() => {
                logger.log(&format!(
                    "[WORKTREE] step envelope path {} ignored: this execution is bound to a project by `_projectId`",
                    path.display()
                ));
                None
            }
            Some(path) => {
                let root = authoring_worktrees_root_for_runner();
                if !path.starts_with(&root) {
                    logger.log(&format!(
                        "[WORKTREE] step envelope path {} is outside the authoring worktrees root {} — ignored",
                        path.display(),
                        root.display()
                    ));
                    None
                } else if !path.is_dir() {
                    logger.log(&format!(
                        "[WORKTREE] step envelope path {} no longer exists — ignored",
                        path.display()
                    ));
                    None
                } else {
                    Some(path)
                }
            }
        }
    };

    // Create a stable per-persona working directory (persists across executions).
    // When isolation is active, use the per-execution worktree instead.
    let lane = pick_exec_dir_lane(
        bound_project_dir.as_deref(),
        exec_worktree.as_ref().map(|ws| ws.path()),
        step_worktree_dir.as_deref(),
        home_project_dir.as_deref(),
    );
    // The scratch lane is the only one whose directory the runner owns, and
    // so the only one the workspace GC may sweep (below).
    let is_scratch_lane = lane == ExecDirLane::Scratch;
    let exec_dir = match lane {
        ExecDirLane::BoundProject(dir) => {
            logger.log(&format!(
                "[PROJECT] bound by `_projectId`; running in the project's folder {}",
                dir.display()
            ));
            dir.to_path_buf()
        }
        ExecDirLane::ExecWorktree(dir) => dir.to_path_buf(),
        ExecDirLane::StepWorktree(step_wt) => {
            logger.log(&format!(
                "[WORKTREE] running in the step's authoring worktree {}",
                step_wt.display()
            ));
            step_wt.to_path_buf()
        }
        ExecDirLane::HomeProject(home) => {
            logger.log(&format!(
                "[HOME] no codebase pin; running in the persona's home project {}",
                home.display()
            ));
            home.to_path_buf()
        }
        ExecDirLane::Scratch => {
            let stable_dir = std::env::temp_dir()
                .join("personas-workspace")
                .join(&persona.id);
            if std::fs::create_dir_all(&stable_dir).is_ok() {
                stable_dir
            } else {
                std::env::temp_dir().join(format!("personas-exec-{}", execution_id))
            }
        }
    };
    if let Err(e) = std::fs::create_dir_all(&exec_dir) {
        let err_msg = format!("Failed to create execution directory: {e}");
        logger.log(&format!("Failed to create exec dir: {e}"));
        let _ = exec_repo::update_status(
            &pool,
            &execution_id,
            crate::db::models::UpdateExecutionStatus {
                status: ExecutionState::Failed,
                error_message: Some(err_msg.clone()),
                duration_ms: Some(start_time.elapsed().as_millis() as i64),
                ..Default::default()
            },
        );
        return ExecutionResult {
            success: false,
            error: Some(err_msg),
            log_file_path: Some(log_file_path),
            duration_ms: start_time.elapsed().as_millis() as u64,
            ..default_result()
        };
    }

    // Tripwire for the one lane that still runs INSIDE the operator's own
    // checkout: a workspace-bound persona with a home project and no codebase
    // pin gets `dev_projects.root_path` as its cwd. Nothing can stop a CLI
    // child running `git checkout -b` there, so record the checkout's state
    // before the run and compare after it (see the finalize section). Costs
    // two git reads, and only on that lane.
    let home_checkout_before: Option<(std::path::PathBuf, (String, usize))> =
        match (&exec_worktree, &step_worktree_dir, &home_project_dir) {
            (None, None, Some(home)) => git_worktree_fingerprint(home)
                .await
                .map(|fp| (home.clone(), fp)),
            _ => None,
        };
    if let Some((root, (branch, dirty))) = home_checkout_before.as_ref() {
        logger.log(&format!(
            "[HOME] tripwire armed on {} (branch {branch}, {dirty} dirty path(s))",
            root.display()
        ));
    }

    // The stable per-persona scratch workspace is kept across runs on purpose
    // (Claude Code keys its session store and memory on the cwd, so a resumed
    // retry must land in the same one) -- but keeping it is not the same as
    // never emptying it. Sweep leftovers nothing has touched for days, at most
    // once a day, off the runtime so a large tree cannot stall the executor.
    // Best-effort: a sweep failure must never affect the run.
    if is_scratch_lane {
        let sweep_dir = exec_dir.clone();
        match tokio::task::spawn_blocking(move || {
            workspace_gc::sweep_if_due(&sweep_dir, std::time::SystemTime::now())
        })
        .await
        {
            Ok(Some(report)) => {
                if !report.removed.is_empty() {
                    logger.log(&format!(
                        "[workspace-gc] removed {} stale entr(ies) from the persona workspace: {}",
                        report.removed.len(),
                        report.removed.join(", ")
                    ));
                }
                if !report.failed.is_empty() {
                    logger.log(&format!(
                        "[workspace-gc] could not remove {}: {}",
                        report.failed.len(),
                        report.failed.join(", ")
                    ));
                }
            }
            Ok(None) => {}
            Err(e) => logger.log(&format!("[workspace-gc] sweep failed (non-fatal): {e}")),
        }
    }

    // Install Claude Code hooks sidecar (Karpathy-style auto-capture).
    // No-op unless PERSONAS_HOOKS_SIDECAR=1 — see hooks_sidecar.rs for details.
    // Best-effort: never fails the execution if the sidecar can't be written.
    match super::hooks_sidecar::install_sidecar(&exec_dir) {
        Ok(true) => logger.log("[hooks] installed Claude Code hooks sidecar in exec_dir"),
        Ok(false) => {} // disabled or skipped
        Err(e) => logger.log(&format!("[hooks] sidecar install failed (non-fatal): {e}")),
    }

    // Install per-connector SKILL.md sidecar (Printing Press lazy-discovery
    // pattern). Default ON via the `skills_sidecar_enabled` setting — see
    // skills_sidecar/DESIGN.md. Runs BEFORE prompt assembly so the returned
    // set of connectors whose SKILL.md actually landed drives the per-skill
    // prompt shrink below (a connector whose write failed keeps inline usage).
    // Best-effort, never fails execution.
    let written_connector_skills: Vec<String> =
        match super::skills_sidecar::install_sidecar(&exec_dir, &connector_usage_hints) {
            Ok(written) => {
                if !written.is_empty() {
                    logger.log(&format!(
                        "[skills] wrote {} per-connector SKILL.md file(s) in exec_dir",
                        written.len()
                    ));
                }
                written
            }
            Err(e) => {
                logger.log(&format!("[skills] sidecar install failed (non-fatal): {e}"));
                Vec::new()
            }
        };

    // Assemble prompt (with credential env var hints)
    let prompt_span = trace.start_span(
        SpanType::PromptAssembly,
        "Prompt Assembly",
        None,
        Some(serde_json::json!({ "is_resume": is_session_resume })),
    );
    let hint_refs: Vec<&str> = cred_hints.iter().map(|s| s.as_str()).collect();
    let connector_hints_opt: Option<&[prompt::ResolvedConnectorHint]> =
        if connector_usage_hints.is_empty() {
            None
        } else {
            Some(&connector_usage_hints)
        };
    // Living-agent inputs (WP2): active charters + the episodic tail, loaded
    // once for BOTH assembly branches below and for the prepared-run cache
    // key. Skipped on session resume — the resume prompt carries no persona
    // sections. Best-effort: failures degrade to empty inside the loader.
    let (mut responsibilities, recent_episodes) = if is_session_resume {
        (Vec::new(), Vec::new())
    } else {
        load_living_prompt_inputs(&pool, &persona.id)
    };
    // The dispatched charter may be non-active (a simulation of a disabled
    // capability) and so absent from the active-only load above — append it
    // so `## Current Focus` still resolves; the roster renderer skips
    // non-active rows.
    if !is_session_resume {
        if let Some(ch) = focused_charter.as_ref() {
            if !responsibilities.iter().any(|r| r.id == ch.id) {
                responsibilities.push(ch.clone());
            }
        }
    }
    if !responsibilities.is_empty() || !recent_episodes.is_empty() {
        logger.log(&format!(
            "[living] {} active charter(s), {} episode excerpt(s) in prompt",
            responsibilities.len(),
            recent_episodes.len()
        ));
    }
    let responsibilities_opt: Option<&[PersonaResponsibility]> =
        (!responsibilities.is_empty()).then_some(responsibilities.as_slice());
    let recent_episodes_opt: Option<&[EpisodeExcerpt]> =
        (!recent_episodes.is_empty()).then_some(recent_episodes.as_slice());
    let prepared_run_key = if !is_session_resume
        && hint_refs.is_empty()
        && connector_hints_opt.is_none()
        && input_data.is_none()
        && workspace_instructions.is_none()
    {
        Some(super::prepared_run_cache::cache_key(
            &persona,
            &tools,
            None,
            None,
            &responsibilities,
        ))
    } else {
        None
    };
    let mut prepared_memory_ids: Option<Vec<String>> = None;
    let prompt_text = if is_session_resume {
        // For session resume, send a lighter prompt -- the session already has context
        prompt::assemble_resume_prompt(
            input_data.as_ref(),
            if hint_refs.is_empty() {
                None
            } else {
                Some(&hint_refs)
            },
            connector_hints_opt,
        )
    } else if let Some(ref key) = prepared_run_key {
        if let Some(blob) = super::prepared_run_cache::get(key) {
            logger.log("[PREPARE] Reused speculative prepared prompt");
            prepared_memory_ids = Some(blob.memory_ids);
            blob.prompt_text
        } else {
            // Cache miss on the prepared path: assemble the same base prompt
            // `prepare_persona_execution` would have cached — including the
            // living-agent sections, so a miss and a hit produce the same
            // prompt shape. (No connector hints on this path, so the
            // written-skills set is irrelevant — None mirrors the wrapper.)
            prompt::assemble_prompt_with_skills(
                &persona,
                &tools,
                None,
                None,
                None,
                None,
                #[cfg(feature = "desktop")]
                None,
                None,
                responsibilities_opt,
                recent_episodes_opt,
            )
        }
    } else {
        prompt::assemble_prompt_with_skills(
            &persona,
            &tools,
            input_data.as_ref(),
            if hint_refs.is_empty() {
                None
            } else {
                Some(&hint_refs)
            },
            workspace_instructions.as_deref(),
            connector_hints_opt,
            #[cfg(feature = "desktop")]
            None, // Ambient context is injected by the engine layer (see mod.rs)
            // Per-skill lockstep: shrink to a pointer only for connectors whose
            // SKILL.md was actually written just above.
            Some(&written_connector_skills),
            responsibilities_opt,
            recent_episodes_opt,
        )
    };

    // Inject tiered agent memories from prior runs so the agent can recall
    // what the user found valuable, recurring patterns, and learned context.
    // Core memories (stable beliefs/preferences) are always injected.
    // Active/working memories are scored by importance + recency + access
    // frequency, and (Phase C5) scoped to the execution's capability when one
    // is set — so capability-attributed learnings only surface under their
    // own capability, while persona-wide memories surface everywhere.
    //
    // 2026-05-18 — honour `persona.disabled_dims_json`: when the user has
    // toggled the Memory petal off for the active capability via the View-mode
    // SigilEditModal, skip memory injection entirely for this execution. The
    // capability still runs; it just doesn't see prior memories on this turn
    // (and the post-run write-back below is also gated). Persona-wide
    // executions (no use_case_id) ignore the gate because there's no
    // capability scope to apply.
    let memory_disabled_for_cap = execution_use_case_id
        .as_deref()
        .is_some_and(|uc_id| persona.is_dim_disabled_for_cap(uc_id, "memory"));
    if memory_disabled_for_cap {
        logger.log(&format!(
            "[MEMORY] Skipped — Memory sigil is disabled for capability {}",
            execution_use_case_id.as_deref().unwrap_or("?")
        ));
    }
    let prompt_text = if !is_session_resume && !memory_disabled_for_cap {
        if let Some(memory_ids) = prepared_memory_ids {
            if !memory_ids.is_empty() {
                logger.log(&format!(
                    "[MEMORY] Reused {} prepared memories",
                    memory_ids.len()
                ));
                if let Err(e) = mem_repo::increment_access_batch(&pool, &memory_ids) {
                    logger.log(&format!("[MEMORY] Failed to update access counts: {e}"));
                }
                if let Err(e) = mem_repo::run_lifecycle(&pool, &persona.id) {
                    logger.log(&format!("[MEMORY] Lifecycle transition failed: {e}"));
                }
            }
            prompt_text
        } else {
            // Fetch a WIDE active-tier candidate pool (120, vs the 40 that used
            // to double as the injection cap) — the actual selection is the
            // decay-scored budget pack below, so the SQL limit only needs to be
            // generous enough that a valuable-but-SQL-unfavoured row makes the
            // candidate set.
            match mem_repo::get_for_injection_v2(
                &pool,
                mem_repo::InjectionScope::for_persona(&persona.id)
                    .with_use_case(execution_use_case_id.as_deref())
                    .with_home_team(persona.home_team_id.as_deref()),
                10,
                120,
            ) {
                Ok(mut tiered) if !tiered.core.is_empty() || !tiered.active.is_empty() => {
                    let mut mem_section = String::new();

                    // Core beliefs — always present, define agent identity
                    if !tiered.core.is_empty() {
                        mem_section.push_str("\n\n## Agent Memory — Core Beliefs\n\n");
                        mem_section.push_str("These are your established principles and preferences learned over many interactions. Treat them as strong defaults.\n\n");
                        for m in &tiered.core {
                            mem_section.push_str(&format!(
                                "- **{}** [{}]: {}\n",
                                m.title, m.category, m.content
                            ));
                        }
                    }

                    // Active knowledge — recent learnings, contextual facts.
                    // Memory Engine v2: decay-scored budget pack. The same char
                    // budget as the old truncation, but WHICH memories survive
                    // the cut is now decided by decayed value (importance ×
                    // category half-life × access boost) instead of raw sort
                    // order, and entries are packed whole — never mid-truncated.
                    //
                    // ml builds additionally blend TASK RELEVANCE (MEMORY
                    // CONTRACT (7)): the run's input payload is flattened to
                    // task text, embedded, KNN'd over persona_memory_embedding,
                    // floored by the shared retrieval lane, and the resulting
                    // similarity reorders memories WITHIN comparable value
                    // bands. Core pinning, the budget, and packing semantics
                    // are unchanged; with no registered embedder, no task
                    // text, or any embedding failure this is exactly the
                    // value-only pack below.
                    // Shared with `claude_md_projection` so the compaction-
                    // survival copy shows exactly what this section shows.
                    use crate::engine::memory_recall::ACTIVE_MEM_BUDGET_CHARS;
                    #[cfg(feature = "ml")]
                    let packed = {
                        let task_context = crate::engine::memory_recall::task_context_from_input(
                            input_data.as_ref(),
                        );
                        match crate::engine::memory_recall::task_recall_runtime() {
                            Some((vec_pool, embedder)) if !task_context.is_empty() => {
                                crate::engine::memory_recall::pack_by_budget_task_aware(
                                    std::mem::take(&mut tiered.active),
                                    ACTIVE_MEM_BUDGET_CHARS,
                                    chrono::Utc::now(),
                                    &task_context,
                                    &vec_pool,
                                    &embedder,
                                )
                                .await
                            }
                            _ => crate::engine::memory_recall::pack_by_budget(
                                std::mem::take(&mut tiered.active),
                                ACTIVE_MEM_BUDGET_CHARS,
                                chrono::Utc::now(),
                            ),
                        }
                    };
                    #[cfg(not(feature = "ml"))]
                    let packed = crate::engine::memory_recall::pack_by_budget(
                        std::mem::take(&mut tiered.active),
                        ACTIVE_MEM_BUDGET_CHARS,
                        chrono::Utc::now(),
                    );
                    if !packed.selected.is_empty() {
                        mem_section.push_str("\n\n## Agent Memory — Recent Learnings\n\n");
                        mem_section.push_str("Context from recent work. Use to inform your analysis and avoid repeating past mistakes.\n\n");
                        for m in &packed.selected {
                            mem_section.push_str(&format!(
                                "- **{}** [{}] (importance: {}): {}\n",
                                m.title, m.category, m.importance, m.content
                            ));
                        }
                        if packed.omitted > 0 {
                            mem_section.push_str(&format!(
                                "- …(+{} more lower-value memories omitted to bound prompt size)\n",
                                packed.omitted
                            ));
                        }
                    }

                    mem_section.push('\n');
                    logger.log(&format!(
                        "[MEMORY] Injected {} memories ({} core, {} active packed by value, {} omitted)",
                        tiered.core.len() + packed.selected.len(),
                        tiered.core.len(),
                        packed.selected.len(),
                        packed.omitted
                    ));

                    // Track access: increment counters for INJECTED memories only —
                    // omitted candidates were never seen by the model, so counting
                    // them would corrupt the access signal decay scoring relies on.
                    let all_ids: Vec<String> = tiered
                        .core
                        .iter()
                        .chain(packed.selected.iter())
                        .map(|m| m.id.clone())
                        .collect();
                    if let Err(e) = mem_repo::increment_access_batch(&pool, &all_ids) {
                        logger.log(&format!("[MEMORY] Failed to update access counts: {e}"));
                    }

                    // Run lifecycle transitions (promote/archive) after access update
                    if let Err(e) = mem_repo::run_lifecycle(&pool, &persona.id) {
                        logger.log(&format!("[MEMORY] Lifecycle transition failed: {e}"));
                    }
                    // Decay-based forgetting: archive active memories whose value
                    // fell below the floor (category half-lives; reversible).
                    match crate::engine::memory_recall::run_decay_forgetting(&pool, &persona.id) {
                        Ok(n) if n > 0 => {
                            logger.log(&format!(
                                "[MEMORY] Decay-forgetting archived {n} stale memories"
                            ));
                        }
                        Ok(_) => {}
                        Err(e) => logger.log(&format!("[MEMORY] Decay-forgetting failed: {e}")),
                    }

                    format!("{prompt_text}{mem_section}")
                }
                Ok(_) => prompt_text, // no memories yet
                Err(e) => {
                    logger.log(&format!("[MEMORY] Failed to load memories: {e}"));
                    prompt_text
                }
            }
        }
    } else {
        prompt_text // skip for session resumes -- context already loaded
    };

    // ── Organizational knowledge — the consult lane (P6) ────────────────────
    // Memory above is what THIS agent learned; this is what the organization
    // knows. It sits after memory deliberately: the agent's own experience
    // outranks generic doctrine when the two disagree.
    //
    // Entirely absent unless a registry is wired. No setting, no clone, a stale
    // path, an unbuilt index — every one of them leaves the prompt byte-for-byte
    // what it was before this block existed. See knowledge_consult's module doc
    // for why the failure posture is silence rather than an error.
    let prompt_text = if is_session_resume {
        prompt_text // the resumed session already carries it
    } else {
        use crate::engine::knowledge_consult as kc;
        let root = settings_repo::get(&pool, kc::KNOWLEDGE_ROOT_KEY)
            .ok()
            .flatten()
            .and_then(|v| kc::wired_root(Some(v)));
        match root {
            None => prompt_text,
            Some(root) => {
                // Focused-charter signals (WP2): `_responsibility` carries the
                // charter id; the charter travels in `responsibilities` above.
                // Title + first outcome statement are the matching text (the
                // procedure can be pages — the outcome names the job).
                let focused = input_data
                    .as_ref()
                    .and_then(|d| d.get("_responsibility"))
                    .and_then(|v| v.as_str())
                    .and_then(|id| responsibilities.iter().find(|r| r.id == id));
                let signals = kc::Signals {
                    persona_name: persona.name.clone(),
                    persona_description: persona.description.clone().unwrap_or_default(),
                    template_category: persona.template_category.clone().unwrap_or_default(),
                    use_case_title: focused.map(|r| r.title.clone()).unwrap_or_default(),
                    use_case_description: focused
                        .and_then(|r| {
                            r.outcomes
                                .first()
                                .map(|o| o.statement.clone())
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| {
                                    Some(r.procedure.clone()).filter(|p| !p.trim().is_empty())
                                })
                        })
                        .unwrap_or_default(),
                };
                match kc::consult(&root, &signals) {
                    Some((section, log)) => {
                        logger.log(&log);
                        format!("{prompt_text}{section}")
                    }
                    None => {
                        logger.log(
                            "[KNOWLEDGE] No technique matched this execution — no section injected",
                        );
                        prompt_text
                    }
                }
            }
        }
    };

    // Inject recent human-review decisions so the agent learns from past
    // feedback (the human-feedback channel of the learning loop). Previously
    // `get_recent_resolved` had no call site — reviews were resolved but never
    // fed back into subsequent runs. Skip on session resume (context loaded).
    let prompt_text = if !is_session_resume {
        // Over-read: rows the review GC closed unanswered are rendered apart
        // and must not crowd the real decisions out of their cap.
        match manual_review_repo::get_recent_resolved(
            &pool,
            &persona.id,
            14,
            (PRIOR_FEEDBACK_CAP * 2) as i64,
        ) {
            Ok(reviews) if !reviews.is_empty() => {
                let fb = render_prior_feedback(&reviews);
                logger.log(&format!(
                    "[LEARNING] Injected {} prior human-review decision(s), {} expired unanswered",
                    fb.decisions, fb.expired
                ));
                format!("{prompt_text}{}", fb.text)
            }
            Ok(_) => prompt_text,
            Err(e) => {
                logger.log(&format!("[LEARNING] Failed to load prior reviews: {e}"));
                prompt_text
            }
        }
    } else {
        prompt_text
    };

    // Structured shared-team knowledge (L2 — docs/tests/autonomy-eval/structured-shared-memory-design.md):
    // inject a COMPACT digest of the team's shared, bounded ledger (decisions /
    // constraints / glossary in `team_memories`) so every member shares one source
    // of truth instead of N per-persona dupes. Bounded by team-memory eviction +
    // the top-N cap here, so it does NOT bloat the prompt as knowledge compounds.
    // (Previously team_memories were injected only on the pipeline path, never the
    // event-cascade path the SDLC team runs on.) Skip on session resume.
    let prompt_text = if !is_session_resume {
        match persona.home_team_id.as_deref() {
            Some(team_id) if !team_id.is_empty() => {
                match team_memory_repo::get_for_injection(&pool, team_id, 15) {
                    Ok(tm) if !tm.is_empty() => {
                        let mut sec = String::from("\n\n## Team Shared Knowledge — Decisions & Constraints\n\nThe team's shared ledger from prior work. Treat decisions as settled (don't re-litigate) and constraints as hard rules. Build on these.\n\n");
                        for m in &tm {
                            sec.push_str(&format!(
                                "- [{}] **{}**: {}\n",
                                m.category, m.title, m.content
                            ));
                        }
                        logger.log(&format!(
                            "[TEAM-MEM] Injected {} shared team decisions/constraints",
                            tm.len()
                        ));
                        format!("{prompt_text}{sec}")
                    }
                    Ok(_) => prompt_text,
                    Err(e) => {
                        logger.log(&format!("[TEAM-MEM] Failed to load team memory: {e}"));
                        prompt_text
                    }
                }
            }
            _ => prompt_text,
        }
    } else {
        prompt_text
    };

    // Mixed engine: tell the orchestrator HOW to use the delegate. "mixed"
    // keeps Claude as the worker with an offload hatch; "local_first" inverts
    // the hierarchy \u{2014} Claude composes work orders and validates, the local
    // model produces every piece of deliverable content (the composer/validator
    // pattern; docs/plans/mixed-engine-byom.md \u{00a7}7).
    let prompt_text = match engine_mode.as_deref() {
        Some("mixed") => format!(
            "{prompt_text}\n\n## Local Delegate Available\n\nThis run has the `llm_delegate` tool: a fast LOCAL model for simple, self-contained subtasks \u{2014} bulk summarization, field extraction, classification, reformatting of content you already have in hand. Delegating these saves premium-model capacity. Pass everything it needs in `input` (it has no context, no tools, no files) and review its output before using it. Do NOT delegate reasoning, planning, code changes, or anything needing judgment. If the tool errors, just do the subtask yourself.\n"
        ),
        Some("local_first") => format!(
            "{prompt_text}\n\n## Local-First Execution Contract\n\nThis run uses the `llm_delegate` tool (a LOCAL model) as the PRIMARY content producer. Your role is narrowed to three phases:\n\n1. COMPOSE \u{2014} analyze the input and break the deliverable into sections. For each section, issue one `llm_delegate` call whose `task` is a complete, self-contained work order (exact format, length, constraints) and whose `input` carries ALL the source material that section needs. The delegate has no memory, context, tools, or files \u{2014} everything must be in the call.\n2. PRODUCE LOCALLY \u{2014} ALL substantive content (prose, summaries, extractions, tables, lists) MUST come from the delegate. Do NOT write deliverable content yourself. If a section comes back wrong, send ONE revised work order with a sharper instruction; do not silently rewrite it.\n3. VALIDATE & ASSEMBLE \u{2014} check every delegate output against the source for faithfulness (discard or re-order invented items), then assemble the final deliverable by joining the validated sections with minimal connective text (headings, a one-line intro). Protocol envelopes (user_message, memories, events) remain yours and are exempt from the contract.\n\nFallback: if the delegate errors twice in a row, abandon the contract and complete the task yourself \u{2014} a finished deliverable always beats a pure process.\n"
        ),
        _ => prompt_text,
    };

    // Team-alignment "pre-ritual" — wrap every member execution with awareness
    // of its team: who its teammates are (roster + capabilities), and the team's
    // active goals. The persona then self-decides — from its own capabilities —
    // whether and how the work aligns (LLM-driven relevance, no per-execution
    // match). This is what makes goals actually steer team behavior at runtime,
    // rather than living only in the Goals UI. Bounded + DB-free rendering — see
    // `team_context.rs`. Skip on session resume (already in the persona's context).
    let prompt_text = if !is_session_resume {
        match persona.home_team_id.as_deref() {
            Some(team_id) if !team_id.is_empty() => {
                let team_name = workspace
                    .as_ref()
                    .map(|w| w.name.as_str())
                    .unwrap_or("your team");
                match team_context::build_team_alignment_block(&pool, &persona, team_name, team_id)
                {
                    Some(block) => {
                        logger
                            .log("[TEAM-ALIGN] Injected team roster + active-goal alignment block");
                        format!("{prompt_text}{block}")
                    }
                    None => prompt_text,
                }
            }
            _ => prompt_text,
        }
    } else {
        prompt_text
    };

    // ## Run budget — the envelope this run actually gets. Until this block
    // existed the run's wall clock reached the CLI only as `API_TIMEOUT_MS` (a
    // per-request HTTP timeout the model never sees), so a persona planned as
    // if it had forever and the kill landed mid-edit with nothing committed
    // and no protocol block.
    //
    // The figure is the SAME clamp the stream timer takes at spawn
    // (`stream_timeout_ms`), computed here with less elapsed time — which can
    // only make the stated deadline land at or BEFORE the real one, never
    // after. Applies on resume too: a resumed session is killed on the same
    // clock.
    let prompt_text = {
        let budget_ms = personas_core::limits::stream_timeout_ms(
            persona.timeout_ms,
            DEFAULT_EXECUTION_TIMEOUT_MS,
            start_time.elapsed().as_millis() as u64,
        );
        logger.log(&format!(
            "[BUDGET] Run budget stated to the model: {}s wall clock",
            budget_ms / 1000
        ));
        prompt::append_spawn_time_section(
            prompt_text,
            &prompt::run_budget_section(budget_ms, chrono::Utc::now()),
        )
    };

    trace.end_span(&prompt_span, None, None, None, None);

    logger.log("=== Persona Execution Started ===");
    logger.log(&format!("Persona: {}", persona.name));
    logger.log(&format!("Execution ID: {execution_id}"));
    logger.log(&format!(
        "Tools: {}",
        tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    logger.log(&format!("Prompt length: {} characters", prompt_text.len()));

    // Project tiered persona memories into exec_dir/CLAUDE.md so they survive
    // Claude Code's /compact (which re-reads CLAUDE.md from disk).
    // No-op unless PERSONAS_CLAUDE_MD_PROJECTION=1 — see claude_md_projection.rs.
    // Runs in parallel with the system-prompt injection in `assemble_prompt`;
    // the projection is the compaction-survival path.
    match super::claude_md_projection::install_projection(
        &pool,
        &exec_dir,
        &persona.id,
        execution_use_case_id.as_deref(),
    ) {
        Ok(true) => {
            logger.log("[projection] wrote tiered memories to exec_dir/.claude/persona-memory.md")
        }
        Ok(false) => {} // disabled, no memories, or skipped
        Err(e) => logger.log(&format!(
            "[projection] CLAUDE.md projection failed (non-fatal): {e}"
        )),
    }

    // Snapshot the managed drive before the CLI runs so we can diff post-run
    // and fire `drive.document.*` events for files the persona produced.
    // The drive root is only available after at least one `drive_*` command
    // has initialised it in this process; snapshot is `None` otherwise.
    let drive_root_for_sync = crate::commands::drive::managed_root_cache();
    let pre_drive_snapshot = drive_root_for_sync
        .as_deref()
        .map(crate::commands::drive::snapshot_drive);

    // Register the personas-mcp stdio server with the Claude CLI so the
    // persona can call `drive_write_text` / `drive_read_text` / `drive_list`
    // (plus the existing `personas_*` tools) as first-class MCP tools during
    // its run. Best-effort — a missing binary or unwritable settings.json
    // leaves the execution otherwise untouched.
    // `project_root: None` — the runner's exec_dir is a per-persona scratch
    // directory under temp_dir(), not the user's project root, so there are
    // no project-local MCP servers to merge here. Future callers that DO run
    // an agent inside a user project (e.g. dev-tools task executions) should
    // pass `Some(project_root)` so tools the user already registered in
    // `<project>/.claude/settings.json` (e.g. via `npx gitnexus setup`)
    // surface to the agent automatically. See `cli_mcp_config.rs` for merge
    // semantics.
    // System API key for the connector bridge: lets the sidecar's vault-connector
    // tools (gmail_*) reach the desktop credential proxy on :9420. Best-effort —
    // if minting fails, the bridge env is simply omitted and those tools report
    // "bridge unavailable" rather than failing the whole run.
    let bridge_api_key = crate::engine::management_api::get_or_create_system_api_key(&pool).ok();
    // Codebase pin: surface this persona's `design_context.dev_project_id` to the
    // sidecar so its codebase/context MCP tools resolve THIS repo (not the global
    // first-project default). Set once by the team adoption questionnaire and
    // carried on each member persona. Mirrors the twin connector's pin.
    // Extract the pin from the raw JSON, NOT via `from_str::<DesignContextData>`:
    // a persona's design_context carries extra/loosely-typed fields (mapped
    // useCases, builderMeta, …) that fail the strict struct parse, which would
    // silently drop the pin. Reading the `devProjectId` key directly is robust.
    //
    // A project-bound execution (`_projectId`) pins THAT project instead, for
    // this run only — the sidecar and the CODEBASE_* env below then describe
    // the folder the run is actually standing in.
    let pinned_dev_project: Option<String> = match &bound_project {
        Some(p) => Some(p.id.clone()),
        None => persona
            .design_context
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|v| {
                v.get("devProjectId")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string())
            }),
    };
    // Build CODEBASE_* env overrides from the pinned dev_project. The codebase
    // connector otherwise resolves a dev_project GLOBALLY and injects
    // CODEBASE_ROOT_PATH/PROJECT_NAME/TECH_STACK/PROJECT_ID — which a pinned
    // persona must NOT inherit (it would read the wrong repo). These are pushed
    // to env_overrides AFTER the resolved credential env so they win, ensuring a
    // team adopted for repo X reads repo X. Empty when unpinned (global default
    // stands). Mirrors the per-persona pin the sidecar gets above.
    let pinned_codebase_env: Vec<(String, String)> = pinned_dev_project
        .as_deref()
        .and_then(|id| {
            let conn = pool.get().ok()?;
            conn.query_row(
                "SELECT id, name, root_path, COALESCE(tech_stack,'') FROM dev_projects WHERE id = ?1",
                rusqlite::params![id],
                |r| Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                )),
            )
            .ok()
        })
        .map(|(id, name, root, stack)| {
            vec![
                ("CODEBASE_ROOT_PATH".to_string(), root),
                ("CODEBASE_PROJECT_NAME".to_string(), name),
                ("CODEBASE_TECH_STACK".to_string(), stack),
                ("CODEBASE_PROJECT_ID".to_string(), id),
            ]
        })
        .unwrap_or_default();
    // Worktree-isolation crux: when this execution runs in its own worktree,
    // redirect ONLY the repo-handle env var (CODEBASE_ROOT_PATH) to the
    // worktree so the persona reads + writes the worktree, not the real repo.
    // PROJECT_NAME / TECH_STACK / PROJECT_ID are metadata that stay pointed at
    // the real project. No-op when isolation is off (exec_worktree is None) or
    // unpinned (pinned_codebase_env is empty — which can't happen alongside an
    // active worktree, since worktree creation required the same pin).
    //
    // The step-envelope worktree gets the same redirect for the same reason:
    // pointing the cwd at the worktree while the repo HANDLE still named the
    // real root is how a worker ends up writing to both.
    let mut pinned_codebase_env = pinned_codebase_env;
    let repo_handle_redirect = exec_worktree
        .as_ref()
        .map(|ws| ws.path().to_path_buf())
        .or_else(|| step_worktree_dir.clone());
    if let Some(ref worktree) = repo_handle_redirect {
        let worktree_path = worktree.display().to_string();
        for entry in pinned_codebase_env.iter_mut() {
            if entry.0 == "CODEBASE_ROOT_PATH" {
                entry.1 = worktree_path.clone();
            }
        }
    }
    // Mixed engine: resolve the delegate endpoint from settings (device-level
    // — the local model is a property of the machine, not the capability).
    // "auto" defers model choice to the sidecar (first installed model).
    let delegate_cfg: Option<(String, String, Option<String>)> = if engine_mode.is_some() {
        let base = crate::db::repos::core::settings::get(
            &pool,
            crate::db::settings_keys::DELEGATE_BASE_URL,
        )
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://localhost:11434".to_string());
        let model =
            crate::db::repos::core::settings::get(&pool, crate::db::settings_keys::DELEGATE_MODEL)
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "auto".to_string());
        // Hosted delegate backends (Ollama Cloud) authenticate with the Ollama
        // key, which lives in the OS keyring since 8678ae717c (the plain
        // `ollama_api_key` settings row is retired and always empty). Unset
        // for local Ollama.
        let api_key = crate::engine::provider_secrets::load(
            crate::engine::provider_secrets::ProviderSecret::OllamaApiKey,
        )
        .filter(|s| !s.trim().is_empty());
        logger.log(&format!(
            "[mixed-engine] llm_delegate armed (mode: {}, model: {model}, base: {base}, auth: {})",
            engine_mode.as_deref().unwrap_or("?"),
            if api_key.is_some() { "yes" } else { "no" }
        ));
        Some((base, model, api_key))
    } else {
        None
    };
    let mcp_installed = match super::cli_mcp_config::install_mcp_sidecar(
        &exec_dir,
        drive_root_for_sync.as_deref(),
        None,
        bridge_api_key.as_deref(),
        pinned_dev_project.as_deref(),
        delegate_cfg
            .as_ref()
            .map(|(b, m, k)| (b.as_str(), m.as_str(), k.as_deref())),
    ) {
        Ok(true) => {
            logger.log("[mcp] wrote personas-mcp --mcp-config (drive_*, personas_*, obsidian_vault_* tools)");
            true
        }
        Ok(false) => {
            // install_mcp_sidecar returns Ok(false) for several reasons; only a
            // MISSING BINARY means a broken install where the persona silently
            // ran without its toolbelt. Distinguish it so the marker is honest
            // and only the persistent condition escalates to an incident.
            if super::cli_mcp_config::mcp_binary_available() {
                logger.log("[mcp] personas-mcp sidecar skipped (db/config not ready) — personas-mcp tools unavailable for this run");
            } else {
                // Visible marker in the execution log/trace with the reason.
                logger.log("[mcp] personas-mcp binary not found — sidecar skipped; drive_*, personas_*, obsidian_vault_* tools are UNAVAILABLE for this run");
                // Repeat occurrences (same persona, N in window) → one deduped,
                // provenance-tagged incident via the existing spine. source_table
                // "mcp_sidecar" + source_id = persona.id makes dedup_key
                // "mcp_sidecar:<persona_id>", collapsing repeats into a single
                // open incident while the pattern persists.
                let occurrences = super::cli_mcp_config::note_sidecar_missing(&persona.id);
                if occurrences >= super::cli_mcp_config::SIDECAR_MISSING_INCIDENT_THRESHOLD {
                    let detail = format!(
                        "The bundled personas-mcp binary was not found on {occurrences} recent runs of this persona. \
                         drive_*, personas_*, and obsidian_vault_* tools were unavailable — the run looked healthy but ran without its toolbelt. \
                         Reinstall or repair the app so the bundled personas-mcp binary ships alongside the desktop executable."
                    );
                    match crate::db::repos::execution::audit_incidents::promote(
                        &pool,
                        crate::db::models::CreateAuditIncidentInput {
                            source_table: "mcp_sidecar".to_string(),
                            source_id: persona.id.clone(),
                            persona_id: Some(persona.id.clone()),
                            persona_name: Some(persona.name.clone()),
                            execution_id: Some(execution_id.clone()),
                            severity: "medium".to_string(),
                            kind: "mcp_sidecar_missing".to_string(),
                            title: "MCP toolbelt unavailable — persona ran without its personas-mcp tools".to_string(),
                            detail: Some(detail),
                        },
                    ) {
                        Ok(Some(id)) => logger.log(&format!(
                            "[mcp] raised incident {id} for repeated personas-mcp binary-missing skips"
                        )),
                        Ok(None) => {} // already an open incident for this persona — deduped
                        Err(e) => tracing::warn!(persona_id = %persona.id, error = %e, "failed to promote mcp_sidecar_missing incident"),
                    }
                }
            }
            false
        }
        Err(e) => {
            logger.log(&format!("[mcp] sidecar install failed (non-fatal): {e}"));
            false
        }
    };

    // Say it in the PROMPT when the toolbelt did not make it. The log line
    // above is for the operator; the model never sees it, so a persona whose
    // charter says "file this through `personas_file_idea`" spends a pass
    // discovering the tool is not there, and often invents a substitute. One
    // sentence turns a wasted pass into an informed one. Only the negative
    // case is stated — when the tools ARE present the roster already says so.
    let prompt_text = if mcp_installed {
        prompt_text
    } else {
        prompt::append_spawn_time_section(prompt_text, prompt::MCP_TOOLS_UNAVAILABLE_SECTION)
    };

    // Secret hygiene: the sidecar config file embeds the run's plaintext bridge
    // and delegate keys, and the default exec_dir is a stable, reused temp dir the
    // runner never deletes. This guard scrubs the config on EVERY exit path from
    // here on (normal, error, cancel, timeout, panic-unwind) via Drop. The
    // worktree-isolation case additionally scrubs explicitly before the finalize
    // commit below, so secrets never land on the review branch.
    let _sidecar_scrub_guard = super::cli_mcp_config::SidecarScrubGuard::new(exec_dir.clone());

    // The `browser` connector (spark browser-control, WP3). A persona that
    // binds it gets THIS app's browser bridge as a second MCP server, under a
    // session scoped to its own execution — so its reach is the operator's
    // Browser > Whitelist, its writes go to the orb for approval, and its
    // access is visible on the persona's Connectors tab with an off switch.
    // Nothing is handed to a persona that did not bind it.
    let browser_session = BrowserConnectorSession::open(&pool, &tools, &execution_id, &exec_dir);
    if browser_session.is_some() {
        logger.log(
            "[mcp] browser connector bound — wrote the bridge --mcp-config (browser_* tools, \
             Whitelist-scoped, writes go to the orb)",
        );
    }

    // =========================================================================
    // Provider failover: build candidate chain and try each until one succeeds
    // =========================================================================
    let primary_engine = engine_kind;

    // Evaluate BYOM policy if configured.
    // IMPORTANT: If the stored policy JSON is corrupt we must NOT silently
    // fall back to open-access — that would disable compliance restrictions.
    // Instead, abort the execution so the user is forced to fix the policy.
    let byom_policy = match super::byom::ByomPolicy::load(&pool) {
        Ok(p) => p,
        Err(e) => {
            // `tags.*`-prefixed fields are lifted into real Sentry event tags by
            // sentry_tracing's `tags_from_event` (src-tauri/src/logging.rs wires
            // the layer) -- see ADR 2026-05-10-sentry-execution-scope-tags for
            // why this per-event mechanism was chosen over `configure_scope`.
            tracing::error!(
                tags.execution_id = %execution_id,
                tags.persona_id = %persona.id,
                error = %e,
                "BYOM policy is corrupt — blocking execution"
            );
            logger.log(&format!("BYOM policy is corrupt — execution blocked: {e}"));
            let err_msg = "BYOM policy is corrupt and cannot be loaded. \
                     Please reset or fix the policy in Settings → BYOM before running executions."
                .to_string();
            let _ = exec_repo::update_status(
                &pool,
                &execution_id,
                crate::db::models::UpdateExecutionStatus {
                    status: ExecutionState::Failed,
                    error_message: Some(err_msg.clone()),
                    duration_ms: Some(start_time.elapsed().as_millis() as i64),
                    ..Default::default()
                },
            );
            return ExecutionResult {
                success: false,
                error: Some(err_msg),
                log_file_path: Some(log_file_path),
                duration_ms: start_time.elapsed().as_millis() as u64,
                ..default_result()
            };
        }
    };
    // BYOM policy inputs (wired 2026-07-15 — Direction 3):
    //   - persona_tags: the persona's `template_category` (a single lowercase
    //     category such as "development"/"finance"/"healthcare"), when present.
    //     This is the real, durable persona-categorization field; compliance
    //     rules match their `workflow_tags` against it. Coverage is partial:
    //     personas without a category pass `&[]` (equivalent to the old
    //     behavior), so their compliance rules still fail open — surfaced as a
    //     Warning in `ByomPolicy::validate`.
    //   - complexity: `TaskComplexity::infer` — a conservative, deterministic
    //     heuristic over the fully-composed prompt size and tool count. Biased
    //     toward `Standard` so unclassified tasks never silently jump cost
    //     tiers. This is heuristic layer 3 of the precedence documented on
    //     `engine::byom::TaskComplexity`; explicit / persona-default sources
    //     slot in above it when they land.
    //
    // Both inputs only change behavior when a policy actually has matching
    // rules configured; with no BYOM rules the returned decision is identical
    // to the old `evaluate(&[], None)` fast path.
    let persona_tags: Vec<String> = persona
        .template_category
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| vec![c.to_string()])
        .unwrap_or_default();
    let task_complexity = super::byom::TaskComplexity::infer(prompt_text.len(), tools.len());
    let policy_decision = byom_policy
        .as_ref()
        .map(|p| p.evaluate(&persona_tags, Some(task_complexity)))
        .unwrap_or_else(|| super::byom::PolicyDecision {
            preferred_provider: None,
            preferred_model: None,
            blocked_providers: Vec::new(),
            routing_rule_name: None,
            compliance_rule_name: None,
        });

    // Enrich execution config with BYOM policy results
    let mut execution_config = execution_config;
    execution_config.routing_rule = policy_decision.routing_rule_name.clone();
    execution_config.compliance_rule = policy_decision.compliance_rule_name.clone();
    // Freeze: no further mutations after this point
    let execution_config = execution_config;
    let execution_config_json = serde_json::to_string(&execution_config).ok();

    let failover_chain = failover::build_failover_chain_with_policy(
        primary_engine,
        model_profile.as_ref(),
        &policy_decision,
    );

    // Generate a W3C traceparent for this execution. Injected into each
    // failover candidate's env so the spawned Claude CLI ≥ 2.1.110 participates
    // in the same distributed trace as personas' own span tree. Persisted once
    // up-front; failover re-attempts within the same execution share the ID.
    let w3c_trace = super::trace::W3cTraceContext::new_root();
    let traceparent_header = w3c_trace.traceparent_header();
    if let Err(e) = exec_repo::set_traceparent(&pool, &execution_id, &traceparent_header) {
        tracing::warn!(
            execution_id = %execution_id,
            error = ?e,
            "Failed to persist traceparent — continuing without DB-side correlation"
        );
    }

    // ── Split engine (Phase 1): route per-capability to a remote HTTP provider
    // (Qwen/DashScope) instead of spawning the local Claude CLI. Text-only —
    // tool-using capabilities are rejected inside run_http_execution (they must
    // use the Claude engine). The HTTP path emits the same EXECUTION_OUTPUT/
    // EXECUTION_STATUS events and returns an ExecutionResult; the caller
    // (handle_execution_result) persists the terminal DB row.
    if let Some(p) = model_profile.as_ref().and_then(|m| m.provider.as_deref()) {
        if super::http_engine::is_remote_http_provider(p) {
            // A connector-only persona (no persona_tools rows) still needs the
            // tool loop when the connector opt-in is on, so it can call gmail_*
            // etc. So: tool loop if the persona has tools OR connectors are enabled.
            let connectors_on = crate::db::repos::core::settings::get(
                &pool,
                crate::db::settings_keys::QWEN_CONNECTOR_TOOLS,
            )
            .ok()
            .flatten()
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

            // BYOM policy governs the remote provider too. This branch used to
            // return before the policy decision was applied and before the
            // audit row below was written, so a policy could not restrict the
            // one provider that sends prompts to a third-party cloud, and the
            // compliance trail had no row for any remote run.
            let remote_id = super::byom::remote_policy_provider(p).unwrap_or("qwen");
            if let Some(reason) = byom_policy
                .as_ref()
                .and_then(|pol| pol.remote_provider_block(remote_id, &persona_tags))
            {
                let err_msg = remote_policy_blocked_message(&reason);
                tracing::warn!(
                    tags.execution_id = %execution_id,
                    tags.persona_id = %persona.id,
                    provider = remote_id,
                    reason = %reason,
                    "BYOM policy blocked a remote-HTTP execution"
                );
                logger.log(&format!("[BYOM] {err_msg}"));
                let _ = exec_repo::update_status(
                    &pool,
                    &execution_id,
                    crate::db::models::UpdateExecutionStatus {
                        status: ExecutionState::Failed,
                        error_message: Some(err_msg.clone()),
                        duration_ms: Some(start_time.elapsed().as_millis() as i64),
                        ..Default::default()
                    },
                );
                return ExecutionResult {
                    success: false,
                    error: Some(err_msg),
                    log_file_path: Some(log_file_path),
                    duration_ms: start_time.elapsed().as_millis() as u64,
                    execution_config: execution_config_json.clone(),
                    ..default_result()
                };
            }

            // The HTTP path assembles the tool array itself, so unlike the CLI
            // path it knows the roster exactly — count AND serialized bytes.
            // `execution_config` is handed in so those two numbers land on the
            // run row: before this, the HTTP branch returned above the only
            // site that persisted a config snapshot, so a remote run stored
            // NO config at all (`execution_config` was NULL for every one).
            let result = super::http_engine::run_http_execution(
                &*emitter,
                &execution_id,
                &persona.name,
                model_profile.as_ref().unwrap(),
                &prompt_text,
                !tools.is_empty() || connectors_on,
                declared_roster.clone(),
                execution_config.clone(),
                &cancelled,
                start_time,
            )
            .await;
            let audit_entry = remote_http_audit_entry(
                &execution_id,
                &persona,
                remote_id,
                model_profile.as_ref().and_then(|m| m.model.as_deref()),
                &policy_decision,
                &result,
                cancelled.load(std::sync::atomic::Ordering::Relaxed),
            );
            if let Err(e) = crate::db::repos::execution::provider_audit::insert(&pool, &audit_entry)
            {
                tracing::warn!(execution_id = %execution_id, "Failed to record provider audit log: {}", e);
            }
            return result;
        }
    }

    // Resolve provider + build CLI args + spawn, trying each failover candidate
    let mut last_spawn_error: Option<String> = None;
    #[allow(unused_assignments)]
    let mut active_engine_kind = primary_engine; // overwritten per-candidate in failover loop

    // Which rung of the failover chain actually served. `active_engine_kind`
    // cannot answer this: `EngineKind` has one variant today, so comparing it
    // to `primary_engine` is a constant `false`, and the within-provider model
    // ladder (`CLAUDE_MODEL_CHAIN`, opus -> sonnet -> haiku) is invisible to it.
    // The audit trail's `was_failover` must observe the substitution it reports.
    // Both of these are set again for every candidate the failover ladder
    // tries; the initial values exist so the bindings are in scope, and
    // neither is read before the first candidate assigns it.
    #[allow(unused_assignments)]
    let mut active_candidate_idx: usize = 0;
    #[allow(unused_assignments)]
    let mut cli_provider: Box<dyn provider::CliProvider> =
        provider::resolve_provider(primary_engine); // overwritten per-candidate
    let mut cli_args;

    let mut driver = 'failover: {
        for (candidate_idx, candidate) in failover_chain.iter().enumerate() {
            // Atomically check circuit breaker and reserve a slot.
            // try_acquire prevents the TOCTOU race where another thread could
            // open the circuit between check and use.
            if !circuit_breaker.try_acquire_and_probe(candidate.engine_kind) {
                let reason = if circuit_breaker.is_globally_paused() {
                    "global circuit breaker paused"
                } else {
                    "circuit breaker open"
                };
                logger.log(&format!(
                    "[FAILOVER] Skipping {} ({})",
                    candidate.label, reason,
                ));
                continue;
            }

            active_engine_kind = candidate.engine_kind;
            active_candidate_idx = candidate_idx;
            cli_provider = provider::resolve_provider(candidate.engine_kind);

            // Build model profile override for this candidate
            let candidate_profile = if let Some(ref model_override) = candidate.model {
                Some(ModelProfile {
                    model: Some(model_override.clone()),
                    ..model_profile.clone().unwrap_or_default()
                })
            } else {
                model_profile.clone()
            };

            // Build CLI args
            cli_args = if let Some(Continuation::SessionResume(ref session_id)) = continuation {
                persona_resume_cli_args(
                    &*cli_provider,
                    session_id,
                    candidate_profile.as_ref(),
                    &guardrails,
                    None,
                )
            } else {
                cli_provider.build_execution_args(Some(&persona), candidate_profile.as_ref())
            };

            // Inject credential env vars
            for (key, val) in &cred_env_clone {
                cli_args.env_overrides.push((key.clone(), val.clone()));
            }

            // Expose the managed drive root so personas that write outputs can
            // land them in the sandbox directly. Post-execution drive sync
            // then emits `drive.document.*` events for every produced file.
            if let Some(ref drive_root) = drive_root_for_sync {
                cli_args.env_overrides.push((
                    "PERSONAS_DRIVE_ROOT".to_string(),
                    drive_root.display().to_string(),
                ));
            }

            // For non-Stdin providers, rebuild args with the prompt embedded
            match cli_provider.prompt_delivery() {
                PromptDelivery::PositionalArg | PromptDelivery::Flag(_) => {
                    cli_args =
                        if let Some(Continuation::SessionResume(ref session_id)) = continuation {
                            let mut args = persona_resume_cli_args(
                                &*cli_provider,
                                session_id,
                                candidate_profile.as_ref(),
                                &guardrails,
                                Some(&prompt_text),
                            );
                            for (key, val) in &cred_env_clone {
                                args.env_overrides.push((key.clone(), val.clone()));
                            }
                            args
                        } else {
                            let mut args = cli_provider.build_execution_args_with_prompt(
                                Some(&persona),
                                candidate_profile.as_ref(),
                                &prompt_text,
                            );
                            for (key, val) in &cred_env_clone {
                                args.env_overrides.push((key.clone(), val.clone()));
                            }
                            args
                        };
                }
                PromptDelivery::Stdin => {}
            }

            // Codebase pin override: re-assert CODEBASE_* from the pinned
            // dev_project AFTER the credential env (which may have injected the
            // globally-resolved codebase). Pushed last → wins, so a pinned
            // persona reads ITS repo. No-op when unpinned.
            for (key, val) in &pinned_codebase_env {
                cli_args.env_overrides.push((key.clone(), val.clone()));
            }
            if !pinned_codebase_env.is_empty() {
                tracing::info!(
                    persona_id = %persona.id,
                    dev_project = ?pinned_dev_project,
                    codebase_root = pinned_codebase_env.iter().find(|(k,_)| k=="CODEBASE_ROOT_PATH").map(|(_,v)| v.as_str()).unwrap_or("<none>"),
                    "codebase pin: persona reads its pinned repo (CODEBASE_* overridden)"
                );
            }

            // Inject the W3C traceparent generated above into the child CLI's
            // env. Claude CLI ≥ 2.1.110 picks this up and includes it on the
            // spans it emits for its internal API / tool calls. Harmless no-op
            // for providers that don't read it (e.g. Codex) — OTEL collectors
            // simply ignore unrelated env vars.
            cli_args
                .env_overrides
                .push(("TRACEPARENT".to_string(), traceparent_header.clone()));
            if let Some(state) = w3c_trace.tracestate_header() {
                cli_args
                    .env_overrides
                    .push(("TRACESTATE".to_string(), state));
            }

            // Pass personas-mcp to the headless run. Claude Code loads MCP servers
            // ONLY from `--mcp-config` (or an approved `.mcp.json`), NOT from
            // `.claude/settings.json` — so without this flag the persona has no MCP
            // tools (drive_*, personas_*, obsidian_vault_*). `--strict-mcp-config`
            // makes this the sole MCP source for deterministic, sandboxed tooling.
            if mcp_installed {
                let cfg = super::cli_mcp_config::mcp_config_path(&exec_dir);
                cli_args.args.push("--mcp-config".to_string());
                cli_args.args.push(cfg.display().to_string());
                cli_args.args.push("--strict-mcp-config".to_string());
            }

            // A SECOND `--mcp-config` rather than a merged file: the sidecar's
            // is written by `personas-engine`, which cannot reach
            // `browser_bridge` (crate layering — the bridge holds `AppHandle`
            // and lives in `app_lib`). Claude Code merges repeated
            // `--mcp-config` flags, and `--strict-mcp-config` above still
            // means these two files are the ONLY MCP sources.
            if let Some(session) = browser_session.as_ref() {
                cli_args.args.push("--mcp-config".to_string());
                cli_args
                    .args
                    .push(session.config_path.display().to_string());
                if !mcp_installed {
                    // The strict flag rides the sidecar's block above; if that
                    // never ran, this lane has to carry it or the turn would
                    // also load whatever `.mcp.json` sits in the cwd.
                    cli_args.args.push("--strict-mcp-config".to_string());
                }
            }

            if candidate_idx > 0 {
                logger.log(&format!(
                    "[FAILOVER] Trying {} after previous provider failed",
                    candidate.label,
                ));
                emit_to(
                    &*emitter,
                    event_name::EXECUTION_OUTPUT,
                    &ExecutionOutputEvent {
                        execution_id: execution_id.clone(),
                        line: format!("[FAILOVER] Trying {}...", candidate.label),
                    },
                );
            }

            // Early cancellation check: if the user cancelled during arg
            // building or failover iteration, skip spawning entirely to avoid
            // starting a process that will be immediately killed.
            if CliProcessDriver::is_cancelled(&cancelled) {
                logger.log("[CANCELLED] Execution cancelled before CLI spawn");
                trace.end_span_error(&spawn_engine_stage, "Cancelled before spawn");
                logger.close();

                emit_to(
                    &*emitter,
                    event_name::PROCESS_ACTIVITY,
                    &super::process_activity::ProcessActivityEvent::new(
                        "execution",
                        "cancelled",
                        Some(&execution_id),
                        Some(&persona.name),
                    )
                    .with_persona(&persona.id),
                );

                let duration_ms = start_time.elapsed().as_millis() as u64;
                emit_to(
                    &*emitter,
                    event_name::EXECUTION_OUTPUT,
                    &ExecutionOutputEvent {
                        execution_id: execution_id.clone(),
                        line: "[CANCELLED] Execution cancelled before CLI spawn".into(),
                    },
                );

                return ExecutionResult {
                    success: false,
                    error: Some("Cancelled before spawn".into()),
                    log_file_path: Some(log_file_path),
                    duration_ms,
                    ..default_result()
                };
            }

            // Spawn CLI process via CliProcessDriver
            match CliProcessDriver::spawn(&cli_args, exec_dir.clone()) {
                Ok(driver) => {
                    // Spawn succeeded -- use this provider
                    break 'failover driver;
                }
                Err(e) => {
                    let error_msg = if e.kind() == std::io::ErrorKind::NotFound {
                        format!(
                            "{} not found. Please install it or select a different engine in Settings.",
                            cli_provider.engine_name()
                        )
                    } else {
                        format!("Failed to spawn {}: {}", cli_provider.engine_name(), e)
                    };

                    // Record failure in circuit breaker and emit transition events
                    let transitions = circuit_breaker.record_failure(candidate.engine_kind);
                    for transition in &transitions {
                        emit_to(
                            &*emitter,
                            event_name::CIRCUIT_BREAKER_TRANSITION,
                            transition,
                        );
                    }
                    if transitions.iter().any(|t| t.provider == "global") {
                        emit_to(
                            &*emitter,
                            event_name::CIRCUIT_BREAKER_GLOBAL_TRIPPED,
                            &circuit_breaker.get_status(),
                        );
                    }
                    logger.log(&format!(
                        "[FAILOVER] {} failed: {}",
                        candidate.label, error_msg
                    ));
                    last_spawn_error = Some(error_msg);
                    // Continue to next candidate
                }
            }
        }

        // All candidates exhausted
        let error_msg = last_spawn_error
            .unwrap_or_else(|| "All providers failed or have open circuit breakers".to_string());
        trace.end_span_error(&spawn_engine_stage, &error_msg);
        let final_trace = trace.finalize(None, None, None, Some(error_msg.clone()));
        let _ = crate::db::repos::execution::traces::save(&pool, &final_trace);

        // tracing::error! goes to the sentry_tracing layer (src/logging.rs) as
        // a full Sentry event; logger.log() writes to the per-execution disk
        // log. Both wanted: Sentry for production diagnostics, disk log for
        // local trace browsing. Architect ADR:
        // 2026-05-10-resolveerror-breadcrumb-spawn-tracing.
        // `tags.*` fields become queryable Sentry event tags (see the ADR at
        // 2026-05-10-sentry-execution-scope-tags) rather than plain `extra`
        // data -- Discover can filter directly by execution_id/persona_id.
        tracing::error!(
            tags.execution_id = %execution_id,
            tags.persona_id = %persona.id,
            "All CLI providers failed to spawn: {}",
            error_msg
        );
        logger.log(&format!("[ERROR] {error_msg}"));
        logger.close();

        emit_to(
            &*emitter,
            event_name::PROCESS_ACTIVITY,
            &super::process_activity::ProcessActivityEvent::new(
                "execution",
                "failed",
                Some(&execution_id),
                Some(&persona.name),
            )
            .with_persona(&persona.id),
        );

        emit_to(
            &*emitter,
            event_name::EXECUTION_OUTPUT,
            &ExecutionOutputEvent {
                execution_id: execution_id.clone(),
                line: format!("[ERROR] {error_msg}"),
            },
        );
        emit_to(
            &*emitter,
            event_name::EXECUTION_STATUS,
            &ExecutionStatusEvent {
                execution_id: execution_id.clone(),
                status: ExecutionState::Failed,
                error: Some(error_msg.clone()),
                duration_ms: Some(start_time.elapsed().as_millis() as u64),
                cost_usd: None,
            },
        );

        let _ = exec_repo::update_status(
            &pool,
            &execution_id,
            crate::db::models::UpdateExecutionStatus {
                status: ExecutionState::Failed,
                error_message: Some(error_msg.clone()),
                duration_ms: Some(start_time.elapsed().as_millis() as i64),
                ..Default::default()
            },
        );

        return ExecutionResult {
            success: false,
            error: Some(error_msg),
            log_file_path: Some(log_file_path),
            duration_ms: start_time.elapsed().as_millis() as u64,
            trace_id: Some(final_trace.trace_id.clone()),
            ..default_result()
        };
    };

    // Register child PID immediately after spawn to minimise the window where
    // cancel_execution cannot kill the process (no PID in the map yet).
    driver.register_pid(&child_pids, &execution_id).await;
    // Measured resources: the sampler learns this run's root pid, persona and
    // focused charter here, beside the cancel map (spark device-mesh WP1).
    crate::engine::resources::track_run(
        crate::db::models::RunKind::Execution,
        &execution_id,
        driver.pid(),
        Some(&persona.id),
        focused_charter.as_ref().map(|c| c.id.as_str()),
    );

    // Cost observability: stamp the model/effort this run was ACTUALLY
    // spawned with (extracted from the final argv, so failover/resume paths
    // are covered). Column-scoped + status-guarded; the stream's system-init
    // event later overwrites model_used with the CLI-reported actual model —
    // which also covers runs spawned WITHOUT --model (account default).
    {
        let flag_value = |flag: &str| -> Option<String> {
            cli_args
                .args
                .iter()
                .position(|a| a == flag)
                .and_then(|i| cli_args.args.get(i + 1))
                .cloned()
        };
        let launch_model = flag_value("--model");
        let effort = flag_value("--effort")
            .unwrap_or_else(|| crate::engine::prompt::DEFAULT_EFFORT.to_string());
        if let Err(e) =
            exec_repo::set_launch_model_info(&pool, &execution_id, launch_model.as_deref(), &effort)
        {
            tracing::warn!(execution_id = %execution_id, "launch model/effort persist failed: {e}");
        }
    }

    // Check cancellation right after PID registration. This closes the race
    // window between task start and PID registration: if the user cancelled
    // during spawn, the flag is set but the process couldn't be killed (PID
    // wasn't registered). Now that the PID is registered, catch it early —
    // before trace recording and prompt delivery — to prevent wasting API
    // credits on an execution the user already cancelled.
    if CliProcessDriver::is_cancelled(&cancelled) {
        trace.end_span_error(&spawn_engine_stage, "Cancelled during spawn");
        logger.log("[CANCELLED] Execution cancelled during spawn, killing process");
        driver.kill().await;
        driver.unregister_pid(&child_pids, &execution_id).await;
        crate::engine::resources::end_run(crate::db::models::RunKind::Execution, &execution_id);
        logger.close();

        emit_to(
            &*emitter,
            event_name::PROCESS_ACTIVITY,
            &super::process_activity::ProcessActivityEvent::new(
                "execution",
                "cancelled",
                Some(&execution_id),
                Some(&persona.name),
            )
            .with_persona(&persona.id),
        );

        let duration_ms = start_time.elapsed().as_millis() as u64;
        emit_to(
            &*emitter,
            event_name::EXECUTION_OUTPUT,
            &ExecutionOutputEvent {
                execution_id: execution_id.clone(),
                line: "[CANCELLED] Execution cancelled during spawn".into(),
            },
        );

        let _ = exec_repo::update_status(
            &pool,
            &execution_id,
            crate::db::models::UpdateExecutionStatus {
                status: ExecutionState::Cancelled,
                error_message: Some("Cancelled during spawn".into()),
                duration_ms: Some(duration_ms as i64),
                ..Default::default()
            },
        );

        return ExecutionResult {
            success: false,
            error: Some("Cancelled during spawn".into()),
            log_file_path: Some(log_file_path),
            duration_ms,
            ..default_result()
        };
    }

    // Emit process activity: execution started
    emit_to(
        &*emitter,
        event_name::PROCESS_ACTIVITY,
        &super::process_activity::ProcessActivityEvent::new(
            "execution",
            "started",
            Some(&execution_id),
            Some(&persona.name),
        )
        .with_persona(&persona.id),
    );

    // Provider spawn succeeded -- record in trace
    let spawn_span = trace.start_span(
        SpanType::CliSpawn,
        &format!("CLI Spawn: {}", cli_provider.engine_name()),
        None,
        Some(serde_json::json!({
            "engine": cli_provider.engine_name(),
            "prompt_length": prompt_text.len(),
        })),
    );

    trace.end_span_ok(&spawn_span);
    trace.end_span_ok(&spawn_engine_stage);

    // -- Pipeline Stage: StreamOutput -------------------------------------
    // Covers stdin delivery and the main stream processing loop.
    // (PID registration was done immediately after spawn above.)
    let stream_output_stage = trace.start_span(
        SpanType::PipelineStage,
        RunnerStage::StreamOutput.label(),
        None,
        Some(serde_json::json!({
            "pipeline_stage": RunnerStage::StreamOutput.key(),
            "boundary": RunnerStage::StreamOutput.boundary(),
        })),
    );

    // Final cancellation gate before prompt delivery. The earlier check (right
    // after spawn) catches the fast path; this one catches cancellations that
    // arrived during trace recording. Critically, this runs BEFORE stdin/prompt
    // delivery to prevent wasting API credits.
    if CliProcessDriver::is_cancelled(&cancelled) {
        trace.end_span_error(&stream_output_stage, "Cancelled before prompt delivery");
        logger.log("[CANCELLED] Execution cancelled before prompt delivery, killing process");
        driver.kill().await;
        driver.unregister_pid(&child_pids, &execution_id).await;
        crate::engine::resources::end_run(crate::db::models::RunKind::Execution, &execution_id);
        logger.close();

        emit_to(
            &*emitter,
            event_name::PROCESS_ACTIVITY,
            &super::process_activity::ProcessActivityEvent::new(
                "execution",
                "cancelled",
                Some(&execution_id),
                Some(&persona.name),
            )
            .with_persona(&persona.id),
        );

        let duration_ms = start_time.elapsed().as_millis() as u64;
        emit_to(
            &*emitter,
            event_name::EXECUTION_OUTPUT,
            &ExecutionOutputEvent {
                execution_id: execution_id.clone(),
                line: "[CANCELLED] Execution cancelled before prompt delivery".into(),
            },
        );

        return ExecutionResult {
            success: false,
            error: Some("Cancelled before prompt delivery".into()),
            log_file_path: Some(log_file_path),
            duration_ms,
            ..default_result()
        };
    }

    // Deliver prompt based on provider strategy
    match cli_provider.prompt_delivery() {
        PromptDelivery::Stdin => {
            // Claude: write prompt to stdin, then close
            driver.write_stdin(prompt_text.as_bytes()).await;
        }
        PromptDelivery::PositionalArg | PromptDelivery::Flag(_) => {
            // Codex/Gemini: prompt already embedded in args, just close stdin
            driver.close_stdin().await;
        }
    }

    // Read stdout line by line (per-line cap RUNNER_STDOUT_MAX_LINE_BYTES, 300s silence watchdog)
    let Some(mut stdout_reader) = driver.take_stdout_reader() else {
        let error_msg = "Failed to capture stdout pipe from child process".to_string();
        trace.end_span_error(&stream_output_stage, &error_msg);
        logger.log(&format!("[ERROR] {error_msg}"));
        logger.close();
        driver.kill().await;
        driver.unregister_pid(&child_pids, &execution_id).await;
        crate::engine::resources::end_run(crate::db::models::RunKind::Execution, &execution_id);
        let duration_ms = start_time.elapsed().as_millis() as u64;
        let final_trace = trace.finalize(None, None, None, Some(error_msg.clone()));
        let _ = crate::db::repos::execution::traces::save(&pool, &final_trace);
        emit_to(
            &*emitter,
            event_name::EXECUTION_STATUS,
            &ExecutionStatusEvent {
                execution_id: execution_id.clone(),
                status: ExecutionState::Failed,
                error: Some(error_msg.clone()),
                duration_ms: Some(duration_ms),
                cost_usd: None,
            },
        );
        return ExecutionResult {
            success: false,
            error: Some(error_msg),
            log_file_path: Some(log_file_path),
            duration_ms,
            trace_id: Some(final_trace.trace_id.clone()),
            ..default_result()
        };
    };
    // Stderr may be null if piped to /dev/null (Windows deadlock prevention).
    // Gracefully handle by spawning an empty background collector.
    let stderr_opt = driver.take_stderr();

    let mut metrics = ExecutionMetrics::default();
    // What the stream spent before its `result` line, so a run killed before
    // that line still records its tokens, an estimated cost and its turns.
    let mut usage_tally = parser::StreamUsageTally::default();
    let mut assistant_text = String::new();
    let mut tool_use_lines: Vec<StreamLineType> = Vec::new();
    let mut tool_steps: Vec<ToolCallStep> = Vec::new();
    // `tool_use_id` of each entry in `tool_steps`, index-aligned, so a result
    // closes the step it answers rather than the newest open one.
    let mut tool_step_ids: Vec<Option<String>> = Vec::new();
    // `tool_use_id` -> the ToolCall trace span opened for that call.
    let mut tool_span_by_use_id: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut step_counter: u32 = 0;

    /// Maximum total stdout bytes captured before truncation (10 MB).
    const MAX_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
    let mut total_stdout_bytes: usize = 0;
    let mut output_truncated = false;

    // Read stderr in background (capped at 100KB to prevent OOM)
    let stderr_handle = if let Some(mut stderr_reader) = stderr_opt {
        tokio::spawn(async move {
            const MAX_STDERR_BYTES: usize = 100 * 1024;
            let mut buf = vec![0u8; MAX_STDERR_BYTES];
            let mut total = 0;
            loop {
                match tokio::io::AsyncReadExt::read(&mut stderr_reader, &mut buf[total..]).await {
                    Ok(0) => break,
                    Ok(n) => {
                        total += n;
                        if total >= MAX_STDERR_BYTES {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let mut s = String::from_utf8_lossy(&buf[..total]).into_owned();
            if total >= MAX_STDERR_BYTES {
                s.push_str("\n... [stderr truncated at 100KB]");
            }
            s
        })
    } else {
        // stderr was piped to null (Windows deadlock prevention) — return empty string
        tokio::spawn(async { String::new() })
    };

    // Set up timeout. Buffer above the CLI's 10-min subagent-stall cutoff so the
    // upstream error can surface before personas' generic timeout fires.
    //
    // Clamped below the engine ceiling (`run_execution_with_ceiling`), which is
    // armed before prompt assembly and drops this whole future when it fires.
    // Unclamped, a persona configured at the ceiling always lost that race and
    // its record kept no partial output, tokens, cost or turn count. Clamped,
    // THIS path fires first: it kills the process, keeps the partial output and
    // mints the class, and the ceiling is a last resort again.
    let timeout_ms = personas_core::limits::stream_timeout_ms(
        persona.timeout_ms,
        DEFAULT_EXECUTION_TIMEOUT_MS,
        start_time.elapsed().as_millis() as u64,
    );
    let timeout_duration = std::time::Duration::from_millis(timeout_ms);

    // Clone values needed in the closure
    let exec_id_for_stream = execution_id.clone();
    let persona_id_for_stream = persona.id.clone();
    let use_case_id_for_stream: Option<String> = execution_use_case_id.clone();
    let project_id_for_stream = persona.project_id.clone();
    let pool_for_stream = pool.clone();
    let persona_name_for_stream = persona.name.clone();
    let notif_channels_for_stream = persona.notification_channels.clone();
    let is_ops_for_stream = is_ops_mode;
    let is_simulation_for_stream = is_simulation_mode;

    // Track mid-stream protocol dispatches for execution-scoped dedup in post-mortem
    let stream_events_dispatched = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let stream_memories_dispatched = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let stream_messages_dispatched = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let events_counter = stream_events_dispatched.clone();
    let memories_counter = stream_memories_dispatched.clone();
    let messages_counter = stream_messages_dispatched.clone();

    // Pre-load quality gate config once per execution (avoids O(messages) DB reads).
    let gate_config = super::quality_gate::load(&pool_for_stream);

    // Start stream processing span
    let stream_span = trace.start_span(SpanType::StreamProcessing, "Stream Processing", None, None);

    // Process stdout lines with timeout
    let mut last_activity = std::time::Instant::now();
    // The startup watchdog's two facts: whether the CLI has ever spoken, and
    // whether the watchdog is the reason the loop ended. A run that never
    // emits a single stdout line -- not even the CLI's own system/init --
    // otherwise held its concurrency slot for the whole 10-20 minute timeout
    // and then read like any other timeout.
    let mut stdout_line_seen = false;
    let mut startup_stalled = false;
    let stream_result = tokio::time::timeout(timeout_duration, async {
        const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
        let mut heartbeat_interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        // If the tick branch is starved while output streams continuously, a burst
        // of catch-up ticks would otherwise fire the moment the stream goes idle;
        // Skip collapses them to a single tick on the normal cadence.
        heartbeat_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        heartbeat_interval.tick().await; // consume immediate first tick

        // Tracks when the last liveness heartbeat was emitted. The `biased` select
        // below prefers the line-read branch, so during a continuously-streaming run
        // (output arriving faster than each line is processed) the read branch is
        // always ready and `heartbeat_interval.tick()` is never scheduled. We emit
        // the heartbeat from the read path too, gated on this — otherwise a healthy,
        // output-heavy run looks silent: the UI silence indicator freezes and the
        // supervisor watchdog (keyed on last_heartbeat_at) can misclassify it as
        // stalled. See idea-974b2931.
        let mut last_heartbeat = std::time::Instant::now();

        // Emits the liveness heartbeat (frontend event + structured event) and
        // stamps last_heartbeat_at for the watchdog scan. Best-effort; a failed DB
        // stamp must not interrupt the stream loop. Called from both select branches.
        let emit_heartbeat = |elapsed_ms: u64, silence_ms: u64| {
            emit_to(
                &*emitter,
                event_name::EXECUTION_HEARTBEAT,
                &HeartbeatEvent {
                    execution_id: exec_id_for_stream.clone(),
                    elapsed_ms,
                    silence_ms,
                },
            );
            // Also emit on structured channel
            emit_to(
                &*emitter,
                event_name::EXECUTION_EVENT,
                &StructuredExecutionEvent::Heartbeat {
                    execution_id: exec_id_for_stream.clone(),
                    elapsed_ms,
                    silence_ms,
                },
            );
            let _ = crate::db::repos::execution::executions::touch_last_heartbeat(
                &pool_for_stream,
                &exec_id_for_stream,
            );
        };

        loop {
            tokio::select! {
                biased;  // prefer line reads over heartbeat

                line_result = read_stdout_line(&mut stdout_reader) => {
                    match line_result {
                        Ok(Some((raw_line, line_clip))) => {
                            last_activity = std::time::Instant::now();
                            stdout_line_seen = true;

                            // Heartbeat off the biased read path. The tick branch
                            // below is starved while output streams continuously, so
                            // emit here once the interval has elapsed. Checked before
                            // the empty-line `continue` so it runs on every line read.
                            // silence_ms is ~0 here — we just observed a line.
                            if last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL {
                                let elapsed_ms = start_time.elapsed().as_millis() as u64;
                                emit_heartbeat(elapsed_ms, 0);
                                last_heartbeat = std::time::Instant::now();
                            }

                            if raw_line.trim().is_empty() {
                                continue;
                            }

                            // Enforce total output byte cap
                            total_stdout_bytes += raw_line.len();
                            if total_stdout_bytes > MAX_OUTPUT_BYTES {
                                if !output_truncated {
                                    output_truncated = true;
                                    logger.log("[RUNNER] stdout truncated -- MAX_OUTPUT_BYTES (10MB) exceeded");
                                    emit_to(
                                        &*emitter,
                                        event_name::EXECUTION_OUTPUT,
                                        &ExecutionOutputEvent {
                                            execution_id: exec_id_for_stream.clone(),
                                            line: "[output truncated -- 10MB limit exceeded]".to_string(),
                                        },
                                    );
                                }
                                continue;
                            }

                            // The reader reports a clip beside the bytes (see
                            // `read_stdout_line`); a clipped prefix is never parsed.
                            let line = raw_line;

                            if let Some(clip) = line_clip {
                                logger.log(&format!(
                                    "[STDOUT] {}{}",
                                    line.trim(),
                                    clip.in_band_marker()
                                ));
                                let (_, display) = parser::parse_stream_line_bounded(&line, Some(clip));
                                if let Some(display_text) = display {
                                    emit_to(
                                        &*emitter,
                                        event_name::EXECUTION_OUTPUT,
                                        &ExecutionOutputEvent {
                                            execution_id: exec_id_for_stream.clone(),
                                            line: display_text,
                                        },
                                    );
                                }
                                continue;
                            }

                            logger.log(&format!("[STDOUT] {}", line.trim()));

                            // Parse stream line using the active provider
                            let (line_type, display) = cli_provider.parse_stream_line(&line);

                            // Emit user-facing output to frontend
                            if let Some(ref display_text) = display {
                                emit_to(
                                    &*emitter,
                                    event_name::EXECUTION_OUTPUT,
                                    &ExecutionOutputEvent {
                                        execution_id: exec_id_for_stream.clone(),
                                        line: display_text.clone(),
                                    },
                                );
                            }

                            // Update metrics from result lines
                            parser::update_metrics_from_result(&mut metrics, &line_type);
                            usage_tally.observe_line(&line);

                            // Persist session_id to DB immediately when first captured
                            if let StreamLineType::SystemInit { ref model, session_id: Some(ref sid), .. } = line_type {
                                if metrics.session_id.is_none() {
                                    metrics.session_id = Some(sid.clone());
                                    // Actual model (authoritative over the configured
                                    // flag — covers account-default runs). Same detached
                                    // column-scoped pattern as the session_id persist.
                                    if !model.is_empty() && model != "unknown" {
                                        let pool_m = pool_for_stream.clone();
                                        let exec_m = exec_id_for_stream.clone();
                                        let model_m = model.clone();
                                        tokio::spawn(async move {
                                            if let Err(e) = exec_repo::set_model_used_actual(
                                                &pool_m, &exec_m, &model_m,
                                            ) {
                                                tracing::warn!(execution_id = %exec_m,
                                                    "actual-model persist failed: {e}");
                                            }
                                        });
                                    }
                                    let pool_ref = pool_for_stream.clone();
                                    let exec_id_ref = exec_id_for_stream.clone();
                                    let persona_id_ref = persona_id_for_stream.clone();
                                    let sid_clone = sid.clone();
                                    // Persist session_id with retry — losing this silently
                                    // breaks warm session reuse (cost optimization).
                                    tokio::spawn(async move {
                                        // Column-scoped + status-guarded: this detached, retrying
                                        // write must NEVER touch the status column. A fast run can
                                        // reach a terminal status before this fires; a status-writing
                                        // update would flip it back to `running` and orphan it as a
                                        // permanent zombie (bug-hunt execution #2).
                                        let update = || exec_repo::set_claude_session_id(
                                            &pool_ref,
                                            &exec_id_ref,
                                            &sid_clone,
                                        );
                                        if let Err(e) = update() {
                                            tracing::warn!(
                                                execution_id = %exec_id_ref,
                                                "session_id DB persist failed, retrying once: {e}"
                                            );
                                            if let Err(e2) = update() {
                                                // tags.* fields become real Sentry event tags
                                                // (see 2026-05-10-sentry-execution-scope-tags ADR).
                                                tracing::error!(
                                                    tags.execution_id = %exec_id_ref,
                                                    tags.persona_id = %persona_id_ref,
                                                    "session_id DB persist failed after retry — \
                                                     warm session reuse will be unavailable: {e2}"
                                                );
                                            }
                                        }
                                    });
                                }
                            }

                            // Emit structured event on the typed channel
                            let structured_event = match &line_type {
                                StreamLineType::AssistantText { text } => Some(StructuredExecutionEvent::Text {
                                    execution_id: exec_id_for_stream.clone(),
                                    content: text.clone(),
                                }),
                                StreamLineType::AssistantToolUse { tool_name, input_preview, .. } => Some(StructuredExecutionEvent::ToolUse {
                                    execution_id: exec_id_for_stream.clone(),
                                    tool_name: tool_name.clone(),
                                    input_preview: input_preview.clone(),
                                }),
                                StreamLineType::AssistantTodoWrite { items } => Some(StructuredExecutionEvent::TodoUpdate {
                                    execution_id: exec_id_for_stream.clone(),
                                    items: items.clone(),
                                }),
                                StreamLineType::ToolResult { content_preview, .. } => Some(StructuredExecutionEvent::ToolResult {
                                    execution_id: exec_id_for_stream.clone(),
                                    content_preview: content_preview.clone(),
                                }),
                                StreamLineType::SystemInit { model, session_id, plugin_errors } => {
                                    // CLI ≥ 2.1.111 reports demoted plugins in .claude/plugins/.
                                    // Surface them to tracing so headless runs get observability;
                                    // StructuredExecutionEvent::SystemInit does not currently carry
                                    // the vec (frontend has no surface for it), so the log is the
                                    // canonical signal.
                                    if !plugin_errors.is_empty() {
                                        tracing::warn!(
                                            execution_id = %exec_id_for_stream,
                                            count = plugin_errors.len(),
                                            errors = ?plugin_errors,
                                            "Claude CLI reported demoted plugins on session init"
                                        );
                                    }
                                    Some(StructuredExecutionEvent::SystemInit {
                                        execution_id: exec_id_for_stream.clone(),
                                        model: model.clone(),
                                        session_id: session_id.clone(),
                                    })
                                }
                                StreamLineType::Result { duration_ms, total_cost_usd, total_input_tokens, total_output_tokens, cache_read_input_tokens, cache_creation_input_tokens, model, session_id, .. } => Some(StructuredExecutionEvent::ExecutionResult {
                                    execution_id: exec_id_for_stream.clone(),
                                    duration_ms: *duration_ms,
                                    cost_usd: *total_cost_usd,
                                    input_tokens: *total_input_tokens,
                                    output_tokens: *total_output_tokens,
                                    cache_read_tokens: *cache_read_input_tokens,
                                    cache_creation_tokens: *cache_creation_input_tokens,
                                    model: model.clone(),
                                    session_id: session_id.clone(),
                                }),
                                StreamLineType::TaskStarted { task_id, tool_use_id, subagent_type, description } => Some(StructuredExecutionEvent::SubagentStarted {
                                    execution_id: exec_id_for_stream.clone(),
                                    task_id: task_id.clone(),
                                    tool_use_id: tool_use_id.clone(),
                                    subagent_type: subagent_type.clone(),
                                    description: description.clone(),
                                }),
                                StreamLineType::TaskNotification { task_id, status, total_tokens, duration_ms, .. } => Some(StructuredExecutionEvent::SubagentUpdate {
                                    execution_id: exec_id_for_stream.clone(),
                                    task_id: task_id.clone(),
                                    status: status.clone(),
                                    total_tokens: *total_tokens,
                                    duration_ms: *duration_ms,
                                }),
                                StreamLineType::SubagentMessage { parent_tool_use_id, text, tool_name } => Some(StructuredExecutionEvent::SubagentMessage {
                                    execution_id: exec_id_for_stream.clone(),
                                    parent_tool_use_id: parent_tool_use_id.clone(),
                                    text: text.clone(),
                                    tool_name: tool_name.clone(),
                                }),
                                StreamLineType::Unknown => None,
                            };
                            if let Some(event) = structured_event {
                                emit_to(&*emitter, event_name::EXECUTION_EVENT, &event);
                            }

                            // Track tool usage and build tool steps for inspector
                            if let StreamLineType::AssistantToolUse {
                                ref tool_use_id,
                                ref tool_name,
                                ref input_preview,
                                ref file_path,
                                ref protocol,
                            } = line_type
                            {
                                // Protocol tool interception: the parser decoded the
                                // virtual protocol tool (`propose_backlog`, `emit_memory`,
                                // ...) from the FULL input through the same table the
                                // JSON-line door uses (`parser::decode_protocol_tool`).
                                // Never re-parse `input_preview`: it is cut at 500 chars
                                // and invalid JSON for any real payload. A model that got
                                // "No such tool" may re-file the same item as a JSON line;
                                // `propose_backlog` dedups by dedup_key and near-duplicate
                                // in dispatch.
                                if let Some(msg) = protocol {
                                    if matches!(msg, ProtocolMessage::UserMessage { .. }) {
                                        messages_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    let notif_ref = notif_channels_for_stream.as_deref();
                                    let mut dispatch_ctx = super::dispatch::DispatchContext::new(
                                        &*emitter,
                                        &pool_for_stream,
                                        &exec_id_for_stream,
                                        &persona_id_for_stream,
                                        &project_id_for_stream,
                                        &persona_name_for_stream,
                                        notif_ref,
                                        &mut logger,
                                        Some(gate_config.clone()),
                                    );
                                    dispatch_ctx.ops_mode = is_ops_for_stream;
                                    dispatch_ctx.is_simulation = is_simulation_for_stream;
                                    dispatch_ctx.use_case_id = use_case_id_for_stream.as_deref();
                                    super::dispatch::dispatch(&mut dispatch_ctx, msg);
                                }

                                tool_use_lines.push(line_type.clone());
                                step_counter += 1;

                                // Create trace span for this tool call
                                let tool_span_id = trace.start_span(
                                    SpanType::ToolCall,
                                    &format!("ToolCall: {tool_name}"),
                                    Some(&stream_span),
                                    Some(serde_json::json!({
                                        "tool_name": tool_name,
                                        "step_index": step_counter,
                                    })),
                                );
                                // Emit live trace span event to frontend
                                if let Some(span_data) = trace.get_span(&tool_span_id) {
                                    emit_to(&*emitter, event_name::EXECUTION_TRACE_SPAN, &TraceSpanEvent {
                                        execution_id: exec_id_for_stream.clone(),
                                        span: span_data,
                                        event_type: "start".to_string(),
                                    });
                                }
                                if let Some(id) = tool_use_id {
                                    tool_span_by_use_id.insert(id.clone(), tool_span_id.clone());
                                }

                                tool_steps.push(ToolCallStep {
                                    step_index: step_counter,
                                    tool_name: tool_name.clone(),
                                    input_preview: input_preview.clone(),
                                    output_preview: String::new(),
                                    started_at_ms: start_time.elapsed().as_millis() as u64,
                                    ended_at_ms: None,
                                    duration_ms: None,
                                });
                                tool_step_ids.push(tool_use_id.clone());

                                // Emit file change event if this is a file operation.
                                // The parser decoded `file_path` from the full input.
                                if let Some(file_change) = file_path.as_ref().and_then(|path| {
                                    parser::file_change_type(tool_name).map(|change_type| parser::FileChange {
                                        path: path.clone(),
                                        change_type,
                                    })
                                }) {
                                    emit_to(
                                        &*emitter,
                                        event_name::EXECUTION_FILE_CHANGE,
                                        &serde_json::json!({
                                            "execution_id": exec_id_for_stream,
                                            "path": file_change.path,
                                            "change_type": file_change.change_type,
                                        }),
                                    );
                                    emit_to(
                                        &*emitter,
                                        event_name::EXECUTION_EVENT,
                                        &StructuredExecutionEvent::FileChange {
                                            execution_id: exec_id_for_stream.clone(),
                                            path: file_change.path.clone(),
                                            change_type: format!("{:?}", file_change.change_type).to_lowercase(),
                                        },
                                    );
                                }
                            }

                            // Fill last tool step with result output
                            if let StreamLineType::ToolResult {
                                ref tool_use_id,
                                ref content_preview,
                                is_error,
                            } = line_type
                            {
                                let now = start_time.elapsed().as_millis() as u64;
                                close_tool_step_for_result(
                                    &mut tool_steps,
                                    &tool_step_ids,
                                    tool_use_id.as_deref(),
                                    now,
                                    content_preview,
                                );

                                // End the ToolCall span this result answers (by id). A
                                // result with no id falls back to the most recent open
                                // span; one whose id the stream never saw (TodoWrite, a
                                // second tool_use in one message) may only take a span
                                // that no id has claimed, same rule as the steps.
                                let tool_span_to_close = {
                                    let store = trace.spans.lock().unwrap_or_else(|e| e.into_inner());
                                    match tool_use_id.as_ref().and_then(|id| tool_span_by_use_id.remove(id)) {
                                        Some(span_id) => store
                                            .vec
                                            .iter()
                                            .any(|s| s.span_id == span_id && s.end_ms.is_none())
                                            .then_some(span_id),
                                        None => {
                                            let unmatched_id = tool_use_id.is_some();
                                            store.vec.iter().rev()
                                                .find(|s| {
                                                    s.span_type == SpanType::ToolCall
                                                        && s.end_ms.is_none()
                                                        && !(unmatched_id
                                                            && tool_span_by_use_id.values().any(|v| *v == s.span_id))
                                                })
                                                .map(|s| s.span_id.clone())
                                        }
                                    }
                                };
                                if let Some(span_id) = tool_span_to_close {
                                    end_tool_call_span(&trace, &span_id, is_error);
                                    // Emit live trace span end event
                                    if let Some(span_data) = trace.get_span(&span_id) {
                                        emit_to(&*emitter, event_name::EXECUTION_TRACE_SPAN, &TraceSpanEvent {
                                            execution_id: exec_id_for_stream.clone(),
                                            span: span_data,
                                            event_type: "end".to_string(),
                                        });
                                    }
                                }
                            }

                            // For assistant text, check for protocol messages
                            if let StreamLineType::AssistantText { ref text } = line_type {
                                for text_line in text.split('\n') {
                                    if assistant_text.len() < MAX_OUTPUT_BYTES {
                                        assistant_text.push_str(text_line);
                                        assistant_text.push('\n');
                                    }

                                    // Mid-stream protocol message detection.
                                    // Fast prefix check then parse once; use from_value to avoid
                                    // re-deserializing what parse_stream_line already parsed.
                                    let protocol_msg = {
                                        let trimmed = text_line.trim();
                                        if trimmed.starts_with('{') {
                                            serde_json::from_str::<serde_json::Value>(trimmed)
                                                .ok()
                                                .and_then(|v| parser::extract_protocol_message_from_value(&v))
                                        } else {
                                            None
                                        }
                                    };
                                    if let Some(protocol_msg) = protocol_msg {
                                        let dispatch_span = trace.start_span(
                                            SpanType::ProtocolDispatch,
                                            &format!("Protocol: {:?}", std::mem::discriminant(&protocol_msg)),
                                            Some(&stream_span),
                                            None,
                                        );
                                        let mut dispatch_ctx = super::dispatch::DispatchContext::new(
                                            &*emitter,
                                            &pool_for_stream,
                                            &exec_id_for_stream,
                                            &persona_id_for_stream,
                                            &project_id_for_stream,
                                            &persona_name_for_stream,
                                            notif_channels_for_stream.as_deref(),
                                            &mut logger,
                                            Some(gate_config.clone()),
                                        );
                                        dispatch_ctx.ops_mode = is_ops_for_stream;
                                        dispatch_ctx.is_simulation = is_simulation_for_stream;
                                        dispatch_ctx.use_case_id = use_case_id_for_stream.as_deref();
                                        use super::protocol::ExecutionProtocol;
                                        match &protocol_msg {
                                            ProtocolMessage::EmitEvent { .. } => {
                                                events_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                            }
                                            ProtocolMessage::AgentMemory { .. } => {
                                                memories_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                            }
                                            ProtocolMessage::UserMessage { .. } => {
                                                messages_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                            }
                                            _ => {}
                                        }
                                        dispatch_ctx.dispatch_message(&protocol_msg);
                                        trace.end_span_ok(&dispatch_span);
                                    }
                                }
                            }
                        }
                        Ok(None) => break,  // EOF
                        Err(e) => {
                            logger.log(&format!("[RUNNER] stdout read error: {e}"));
                            break;
                        }
                    }
                }

                _ = heartbeat_interval.tick() => {
                    // Idle-path heartbeat. Skip only if a read-path heartbeat fired
                    // recently (busy→idle transition) to avoid a duplicate; the
                    // half-interval margin keeps the steady idle cadence robust
                    // against the sub-tick skew of the DB stamp inside emit_heartbeat.
                    if last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL / 2 {
                        let elapsed_ms = start_time.elapsed().as_millis() as u64;
                        let silence_ms = last_activity.elapsed().as_millis() as u64;
                        emit_heartbeat(elapsed_ms, silence_ms);
                        last_heartbeat = std::time::Instant::now();
                    }

                    // Startup watchdog. Total silence since the spawn is not a
                    // slow start: the CLI prints its init line before its first
                    // API request. Ending the loop here hands the run to the
                    // kill + finalize path below, which names it rather than
                    // letting it burn the rest of the deadline.
                    if !stdout_line_seen
                        && last_activity.elapsed()
                            >= std::time::Duration::from_secs(
                                personas_core::limits::STARTUP_SILENCE_SECS,
                            )
                    {
                        startup_stalled = true;
                        break;
                    }
                }
            }
        }
    })
    .await;

    // End stream processing span
    if stream_result.is_err() {
        trace.end_span_error(&stream_span, "Stream timed out");
        trace.end_span_error(&stream_output_stage, "Stream timed out");
    } else {
        trace.end_span_ok(&stream_span);
        trace.end_span_ok(&stream_output_stage);
    }

    // -- Pipeline Stage: FinalizeStatus -----------------------------------
    // Covers stderr collection, exit code handling, outcome assessment,
    // circuit breaker recording, audit logging, trace finalization, and status emit.
    let finalize_stage = trace.start_span(
        SpanType::PipelineStage,
        RunnerStage::FinalizeStatus.label(),
        None,
        Some(serde_json::json!({
            "pipeline_stage": RunnerStage::FinalizeStatus.key(),
            "boundary": RunnerStage::FinalizeStatus.boundary(),
        })),
    );

    // Get stderr
    let stderr_text = stderr_handle.await.unwrap_or_default();
    if !stderr_text.is_empty() {
        logger.log(&format!("[STDERR] {}", stderr_text.trim()));
        emit_to(
            &*emitter,
            event_name::EXECUTION_OUTPUT,
            &ExecutionOutputEvent {
                execution_id: execution_id.clone(),
                line: format!("[ERROR] {}", stderr_text.trim()),
            },
        );
    }

    // A stream that ended without its `result` line (timeout, kill, crash)
    // carries no CLI cost figure. Estimate one from the per-message usage the
    // stream did report, so the record does not read as a free run.
    let estimated_cost = parser::backfill_metrics_from_stream(
        &mut metrics,
        &usage_tally,
        execution_config
            .model_profile
            .as_ref()
            .and_then(|p| p.model.as_deref()),
    );
    if let Some(cost) = estimated_cost {
        logger.log(&format!(
            "[USAGE] no result line; estimated from streamed usage: ${cost:.4}, {} input / {} output tokens, {} assistant turn(s)",
            metrics.input_tokens,
            metrics.output_tokens,
            usage_tally.assistant_turns(),
        ));
    }

    // The startup watchdog fired: the CLI never produced a line. Kill it here
    // for the same reason the timeout path does -- the process is still alive,
    // just mute -- and say so on the output channel.
    if startup_stalled {
        logger.log("[STARTUP] no CLI output at all, killing process");
        driver.kill().await;
        emit_to(
            &*emitter,
            event_name::EXECUTION_OUTPUT,
            &ExecutionOutputEvent {
                execution_id: execution_id.clone(),
                line: format!(
                    "[STARTUP] {}",
                    crate::engine::error_taxonomy::startup_stall_message(
                        personas_core::limits::STARTUP_SILENCE_SECS
                    )
                ),
            },
        );
    }

    // Check timeout
    let timed_out = stream_result.is_err();
    if timed_out {
        logger.log("[TIMEOUT] Execution timed out, killing process");
        driver.kill().await;
        emit_to(
            &*emitter,
            event_name::EXECUTION_OUTPUT,
            &ExecutionOutputEvent {
                execution_id: execution_id.clone(),
                line: format!("[TIMEOUT] Execution timed out after {}s", timeout_ms / 1000),
            },
        );
    }

    // Wait for process to exit (after timeout kill, if applicable)
    let exit_status = driver.wait().await;
    let duration_ms = start_time.elapsed().as_millis() as u64;

    // Unregister child PID (process has exited)
    driver.unregister_pid(&child_pids, &execution_id).await;
    crate::engine::resources::end_run(crate::db::models::RunKind::Execution, &execution_id);

    let exit_code = exit_status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);

    logger.log(&format!("Process exited with code: {exit_code}"));
    logger.log(&format!("Duration: {duration_ms}ms"));
    logger.log("=== Persona Execution Finished ===");

    // Reactor for the Claude Code hooks sidecar: drain any Stop / PreCompact
    // payloads the CLI's native hooks dropped into `.personas/session_queue.jsonl`
    // and persist them as working-tier `context` memories. Same env gate as
    // the install side (`PERSONAS_HOOKS_SIDECAR=1`); a no-op otherwise. Failures
    // are non-fatal — capture is best-effort.
    match super::hooks_sidecar::drain_and_record_session_memories(
        &pool,
        &exec_dir,
        &persona.id,
        &execution_id,
    ) {
        Ok(0) => {}
        Ok(n) => logger.log(&format!(
            "[hooks] captured {n} session event(s) into persona_memories"
        )),
        Err(e) => logger.log(&format!("[hooks] reactor failed (non-fatal): {e}")),
    }

    // Post-execution drive sync: compare the drive snapshot taken before
    // spawn to its current state and emit `drive.document.*` events for
    // every file that changed. Lets personas that write outputs through the
    // built-in Local Drive surface them on the event bus without needing a
    // dedicated `drive_write_text` MCP tool registered with the CLI.
    if let (Some(drive_root), Some(before)) =
        (drive_root_for_sync.as_ref(), pre_drive_snapshot.as_ref())
    {
        let after = crate::commands::drive::snapshot_drive(drive_root);
        let emitted = crate::commands::drive::diff_and_emit_drive_events(&pool, before, &after);
        if emitted > 0 {
            logger.log(&format!(
                "[drive-sync] emitted {emitted} drive.document.* events from post-exec diff"
            ));
        }
    }

    // Post-mortem: extract execution flows and any protocol messages that were
    // missed during streaming (e.g. because they spanned multiple streaming deltas).
    let execution_flows = parser::extract_execution_flows(&assistant_text)
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .map(crate::db::models::Json);

    // Post-mortem protocol extraction: catch emit_event and agent_memory messages
    // that were missed during streaming (e.g. because they spanned multiple deltas).
    // Use execution-scoped counters from mid-stream dispatch to avoid persona-wide
    // dedup that would either skip recovery or duplicate across executions.
    {
        let mid_stream_events = stream_events_dispatched.load(std::sync::atomic::Ordering::Relaxed);
        let mid_stream_memories =
            stream_memories_dispatched.load(std::sync::atomic::Ordering::Relaxed);

        let need_events = mid_stream_events == 0;
        let need_memories = mid_stream_memories == 0;

        if need_events || need_memories {
            let notif_ref = persona.notification_channels.as_deref();
            let mut dispatch_ctx = super::dispatch::DispatchContext::new(
                &*emitter,
                &pool,
                &execution_id,
                &persona.id,
                &persona.project_id,
                &persona.name,
                notif_ref,
                &mut logger,
                None, // lazy-loaded on first use (context persists across loop)
            );
            dispatch_ctx.ops_mode = is_ops_mode;
            dispatch_ctx.is_simulation = is_simulation_mode;
            dispatch_ctx.use_case_id = execution_use_case_id.as_deref();
            use super::protocol::ExecutionProtocol;
            for line in assistant_text.split('\n') {
                let trimmed = line.trim();
                if trimmed.starts_with('{') {
                    if let Some(protocol_msg) = parser::extract_protocol_message(trimmed) {
                        match &protocol_msg {
                            ProtocolMessage::EmitEvent { .. } if need_events => {
                                dispatch_ctx.dispatch_message(&protocol_msg);
                            }
                            ProtocolMessage::AgentMemory { .. } if need_memories => {
                                dispatch_ctx.dispatch_message(&protocol_msg);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // Record tool usage (skip if persona deletion is in progress — rows will be CASCADE-deleted)
    let persona_being_deleted = cancelled.load(std::sync::atomic::Ordering::Acquire);
    if !persona_being_deleted {
        let tool_counts = parser::count_tool_usage(&tool_use_lines);
        for (tool_name, count) in &tool_counts {
            let _ = usage_repo::record(&pool, &execution_id, &persona.id, tool_name, *count as i32);
        }
    }

    // Close whatever the stream never closed. A step still open at persist
    // time is an unclosed step FOREVER — nothing else ever revisits the row —
    // and every read-side consumer (replay scrub, pipeline, cost accumulation)
    // treats `ended_at_ms == None` as "still running", which on a finished run
    // is a claim the record cannot support. The run's own end is the honest
    // upper bound for how long the call could have taken.
    //
    // Deliberately NOT marked as finalized: a `finalized: bool` on
    // `ToolCallStep` would regenerate its ts-rs binding, which is outside this
    // change's write set. The stamp is therefore indistinguishable from a
    // normally-closed step, which is why the writer fix above matters more
    // than this net does.
    let finalized_steps = finalize_open_tool_steps(&mut tool_steps, duration_ms);
    if finalized_steps > 0 {
        tracing::debug!(
            execution_id = %execution_id,
            finalized_steps,
            "stamped tool steps that the stream never closed with the run end"
        );
    }

    // Wrap tool steps for typed DB storage
    let tool_steps_json = if tool_steps.is_empty() {
        None
    } else {
        Some(crate::db::models::Json(tool_steps))
    };

    logger.close();
    let log_truncated = logger.had_write_errors();

    // Stable per-persona workspace dirs are NOT cleaned up (they persist
    // across executions for Claude Code memory and workspace files).
    // Only per-execution fallback dirs are cleaned up.

    // Build result — the terminal FACT first, the exit code second.
    //
    // The stream's `result` line is the CLI's own verdict on the turn
    // (`is_error`, `subtype`). Until 2026-08-25 it was parsed for cost and
    // tokens only, and status came from the exit code plus substring
    // heuristics over the assistant text — so `error_max_turns` on an exit-0
    // process read as "completed", and a stream that died before its `result`
    // line read exactly like a clean finish. A terminal header must be
    // supported by a terminal fact (research: apache/maka, runtime-core ch.1).
    let verdict = parser::terminal_verdict(&metrics);
    let success = !timed_out
        && !startup_stalled
        && exit_code == 0
        && !matches!(verdict, parser::TerminalVerdict::ErrorReported { .. });
    // Usage-limit details can land on stderr (CLI errors) or in the streamed
    // assistant/result text (stream-json runs) — check both on failure.
    let usage_limit = if timed_out {
        None
    } else if exit_code != 0 {
        parser::parse_usage_limit(&stderr_text)
            .or_else(|| parser::parse_usage_limit(&assistant_text))
    } else if let parser::TerminalVerdict::ErrorReported {
        text: Some(ref t), ..
    } = verdict
    {
        // Exit 0 but the result line said the turn broke — on this path the
        // usage-limit hit announces itself in the result text ("You've hit
        // your limit · resets 7pm"), measured against the captured corpus.
        parser::parse_usage_limit(t)
    } else {
        None
    };
    // A stall that DID print a provider usage-limit refusal on stderr is a
    // refusal, and the refusal is the better fact; keep the watchdog's verdict
    // only when nothing else explained the silence.
    let startup_stalled = startup_stalled && usage_limit.is_none();
    let error = if startup_stalled {
        Some(crate::engine::error_taxonomy::startup_stall_message(
            personas_core::limits::STARTUP_SILENCE_SECS,
        ))
    } else if timed_out {
        // The prefix stays exactly as before (classifiers and the healing
        // reader match "timed out"); the tail says how far the run got and
        // what it spent, which the next wake reads from the episode.
        let mut msg = format!(
            "Execution timed out after {}s ({} assistant turn(s)",
            timeout_ms / 1000,
            usage_tally.assistant_turns()
        );
        if let Some(cost) = estimated_cost {
            msg.push_str(&format!(", ~${cost:.4} estimated from streamed usage"));
        }
        msg.push(')');
        Some(msg)
    } else if exit_code != 0 {
        if let Some(ul) = &usage_limit {
            let resets = ul
                .resets_at
                .map(|ts| format!(" — resets at {}", ts.to_rfc3339()))
                .unwrap_or_default();
            Some(match ul.scope {
                crate::engine::error_taxonomy::UsageLimitScope::Weekly => {
                    format!("Claude weekly usage limit reached{resets}")
                }
                crate::engine::error_taxonomy::UsageLimitScope::Window => {
                    format!("Claude usage limit reached (rolling window){resets}")
                }
            })
        } else if parser::is_session_limit_error(&stderr_text) {
            Some("Session limit reached".into())
        } else {
            Some(format!(
                "Execution failed (exit code {}): {}",
                exit_code,
                stderr_text.trim()
            ))
        }
    } else if let parser::TerminalVerdict::ErrorReported {
        ref subtype,
        ref text,
    } = verdict
    {
        // Exit 0, but the CLI said the turn broke. Prefer the shared
        // usage-limit classification, then the CLI's own reason text — this is
        // the message the user (and the healing classifier) will read.
        if let Some(ul) = &usage_limit {
            let resets = ul
                .resets_at
                .map(|ts| format!(" — resets at {}", ts.to_rfc3339()))
                .unwrap_or_default();
            Some(match ul.scope {
                crate::engine::error_taxonomy::UsageLimitScope::Weekly => {
                    format!("Claude weekly usage limit reached{resets}")
                }
                crate::engine::error_taxonomy::UsageLimitScope::Window => {
                    format!("Claude usage limit reached (rolling window){resets}")
                }
            })
        } else {
            Some(parser::terminal_error_message(
                subtype.as_deref(),
                text.as_deref(),
            ))
        }
    } else {
        None
    };
    let mut error = error;

    // The failure's class, minted HERE from what this function structurally
    // knows -- the deadline it armed, the parser's typed usage-limit verdict,
    // an exit code with no diagnostic stderr. No branch reads `error`'s text.
    //
    // `None` for a non-zero exit that DID write stderr is deliberate: telling a
    // transient process failure from a provider 5xx there is a content
    // judgment, and a raise site that makes one has reinvented the ladder. Those
    // rows keep a NULL class and `classify_error` handles them exactly as today.
    let error_category = if startup_stalled {
        // The watchdog OBSERVED the silence; nothing is inferred from prose.
        Some(crate::engine::error_taxonomy::STARTUP_STALL_CLASS)
    } else {
        crate::engine::error_taxonomy::mint_runner_class(
            timed_out,
            exit_code,
            &stderr_text,
            usage_limit.is_some(),
        )
    };

    // Check outcome assessment: CLI exited 0 but task may not have been accomplished
    let mut final_status = if success {
        ExecutionState::Completed
    } else {
        ExecutionState::Failed
    };
    let mut parsed_business_outcome: Option<String> = None;
    if success {
        if let Some((accomplished, ref _summary, ref biz)) =
            parser::parse_outcome_assessment(&assistant_text)
        {
            parsed_business_outcome = biz.clone();
            if !accomplished {
                final_status = ExecutionState::Incomplete;
                logger.log("[OUTCOME] Task not accomplished -- marking as incomplete");
            }
            if let Some(b) = biz.as_deref() {
                logger.log(&format!("[OUTCOME] Business outcome: {b}"));
            }
        } else {
            // No outcome_assessment found -- use heuristic, but conservatively
            // defer to exit code 0. Agents often discuss errors they encountered
            // and fixed (e.g., "I found an error and resolved it"), so error
            // substrings alone are not reliable without checking for resolution
            // language. Only mark as incomplete when error indicators appear
            // WITHOUT any success or resolution indicators.
            let lower_text = assistant_text.to_lowercase();
            let has_error_indicators = lower_text.contains("error:")
                || lower_text.contains("failed to")
                || lower_text.contains("unable to")
                || lower_text.contains("could not");
            let has_success_indicators = lower_text.contains("successfully")
                || lower_text.contains("completed")
                || lower_text.contains("done");
            let has_resolution_indicators = lower_text.contains("fixed")
                || lower_text.contains("resolved")
                || lower_text.contains("corrected")
                || lower_text.contains("handled")
                || lower_text.contains("recovered")
                || lower_text.contains("worked around");
            if has_error_indicators && !has_success_indicators && !has_resolution_indicators {
                final_status = ExecutionState::Incomplete;
                logger.log("[OUTCOME] No assessment found, error indicators detected -- marking as incomplete");
            }
        }
    }

    // No `result` line at all on a clean exit: the stream lost its terminal
    // fact (killed mid-flight, truncated pipe, CLI crash after the last
    // message). Exit 0 cannot prove the turn finished, so this is Incomplete
    // — never Completed — and the reason is recorded where a human and the
    // zombie/healing sweeps can read it.
    if success && matches!(verdict, parser::TerminalVerdict::MissingTerminalFact) {
        final_status = ExecutionState::Incomplete;
        if error.is_none() {
            error = Some(parser::MISSING_TERMINAL_EVENT_MESSAGE.to_string());
        }
        logger.log("[OUTCOME] Stream ended without a result line -- marking as incomplete (missing_terminal_event)");
    }

    let session_limit_reached = usage_limit.is_some()
        || error
            .as_ref()
            .map(|e| e.contains("Session limit"))
            .unwrap_or(false);

    // Record circuit breaker outcome for the active provider
    if let Some(ref err) = error {
        if failover::classify_error(err).is_some() {
            let transitions = circuit_breaker.record_failure(active_engine_kind);
            for transition in &transitions {
                emit_to(
                    &*emitter,
                    event_name::CIRCUIT_BREAKER_TRANSITION,
                    transition,
                );
            }
            if transitions.iter().any(|t| t.provider == "global") {
                emit_to(
                    &*emitter,
                    event_name::CIRCUIT_BREAKER_GLOBAL_TRIPPED,
                    &circuit_breaker.get_status(),
                );
            }
        }
    } else {
        circuit_breaker.record_success(active_engine_kind);
    }

    // Record provider audit log entry (BYOM compliance trail)
    let audit_entry = super::byom::ProviderAuditEntry {
        id: uuid::Uuid::new_v4().to_string(),
        execution_id: execution_id.clone(),
        persona_id: persona.id.clone(),
        persona_name: persona.name.clone(),
        engine_kind: active_engine_kind.as_setting().to_string(),
        model_used: metrics.model_used.clone(),
        // True when ANY rung below the configured candidate served — a provider
        // change or a within-provider model downgrade. Chain index is the only
        // signal that sees both; see `active_candidate_idx` above.
        was_failover: active_engine_kind != primary_engine || active_candidate_idx > 0,
        routing_rule_name: policy_decision.routing_rule_name.clone(),
        compliance_rule_name: policy_decision.compliance_rule_name.clone(),
        cost_usd: Some(metrics.cost_usd),
        duration_ms: Some(duration_ms as i64),
        status: final_status.as_str().to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    if let Err(e) = crate::db::repos::execution::provider_audit::insert(&pool, &audit_entry) {
        tracing::warn!(execution_id = %execution_id, "Failed to record provider audit log: {}", e);
    }

    // End finalize stage before trace finalization (finalize drains all spans)
    if error.is_some() {
        trace.end_span_error(&finalize_stage, error.as_deref().unwrap_or("unknown"));
    } else {
        trace.end_span_ok(&finalize_stage);
    }

    // Finalize and save execution trace
    let final_trace = trace.finalize(
        Some(metrics.cost_usd),
        Some(metrics.input_tokens),
        Some(metrics.output_tokens),
        error.clone(),
    );
    if let Err(e) = crate::db::repos::execution::traces::save(&pool, &final_trace) {
        tracing::warn!(execution_id = %execution_id, "Failed to save execution trace: {}", e);
    }
    // Persist prompt-cache token breakdown (P1 cache visibility). Column-scoped
    // write keyed by execution_id; skipped when the CLI reported no cache usage
    // so older CLIs / uncached runs keep the default 0/0.
    if metrics.cache_read_tokens > 0 || metrics.cache_creation_tokens > 0 {
        if let Err(e) = crate::db::repos::execution::executions::set_cache_tokens(
            &pool,
            &execution_id,
            metrics.cache_read_tokens as i64,
            metrics.cache_creation_tokens as i64,
        ) {
            tracing::warn!(execution_id = %execution_id, "Failed to persist cache tokens: {}", e);
        }
    }
    // Emit the complete trace to frontend
    emit_to(&*emitter, event_name::EXECUTION_TRACE, &final_trace);

    // Emit process activity: final outcome
    {
        let action = if success { "completed" } else { "failed" };
        emit_to(
            &*emitter,
            event_name::PROCESS_ACTIVITY,
            &super::process_activity::ProcessActivityEvent::new(
                "execution",
                action,
                Some(&execution_id),
                Some(&persona.name),
            )
            .with_persona(&persona.id),
        );
    }

    // Emit final status
    emit_to(
        &*emitter,
        event_name::EXECUTION_STATUS,
        &ExecutionStatusEvent {
            execution_id: execution_id.clone(),
            status: final_status,
            error: error.clone(),
            duration_ms: Some(duration_ms),
            cost_usd: Some(metrics.cost_usd),
        },
    );

    // Scrub the sidecar config BEFORE the worktree finalize below: finalize runs
    // `git add -A` + commit onto the review branch, which would otherwise capture
    // the plaintext bridge/delegate keys in `.claude/personas-mcp-config.json`.
    // The Drop guard also scrubs at function exit, but that fires AFTER the commit
    // — too late for the worktree case — so this explicit call is load-bearing.
    // Idempotent with the guard.
    super::cli_mcp_config::scrub_mcp_sidecar(&exec_dir);

    // Tripwire verdict — did this run leave the operator's own checkout
    // somewhere else than it found it? Report loudly and raise a review naming
    // the run; there is nothing to roll back automatically, and a silent
    // parked checkout is what made the original incident expensive.
    if let Some((root, before)) = home_checkout_before.as_ref() {
        if let Some(after) = git_worktree_fingerprint(root).await {
            if let Some(drift) = describe_checkout_drift(before, &after) {
                let detail = format!(
                    "This run used {} — the project's own checkout — as its working directory, and left it changed: {drift}. \
                     Nothing was rolled back. Check the checkout before working in it again, and give this persona a \
                     worktree (or a codebase pin) so its git writes land somewhere disposable.",
                    root.display()
                );
                tracing::error!(
                    execution_id = %execution_id,
                    persona_id = %persona.id,
                    root = %root.display(),
                    drift = %drift,
                    "run modified the project's primary checkout"
                );
                logger.log(&format!("[HOME] TRIPWIRE: {detail}"));
                if let Err(e) = manual_review_repo::create(
                    &pool,
                    crate::db::models::CreateManualReviewInput {
                        execution_id: execution_id.clone(),
                        persona_id: persona.id.clone(),
                        title: "A run changed the project's primary checkout".to_string(),
                        description: Some(detail),
                        severity: Some("high".to_string()),
                        context_data: None,
                        suggested_actions: None,
                        use_case_id: None,
                        assignment_id: None,
                        step_id: None,
                    },
                ) {
                    tracing::warn!(execution_id = %execution_id, error = %e, "checkout-drift review could not be raised");
                }
            }
        }
    }

    // Finalize the per-execution worktree (Slice C). Auto-commits any dirty
    // work onto branch `personas/exec/<id>` and removes the worktree dir; the
    // branch is LEFT for review (no auto-merge). Best-effort — a finalize
    // failure must never affect the already-finalized execution status above.
    if let Some(ws) = exec_worktree {
        if let Err(e) = ws.finalize(
            crate::commands::infrastructure::dev_tools::workspace::ExecutionIntegration::LeaveAsBranch,
        ) {
            tracing::warn!(
                execution_id = %execution_id,
                error = %e,
                "[WORKTREE] finalize failed (execution already completed; branch may need manual cleanup)"
            );
        }
    }

    // Deliver message to persona_reports if execution produced output but the AI
    // did NOT already send a structured report via the emit_message protocol tool.
    // When a protocol UserMessage exists, it IS the report — the raw dump is redundant.
    // The INSERT is conditional on the execution NOT already being terminal in the DB,
    // checked atomically to avoid a race with cancel/timeout handlers.
    let protocol_messages_sent =
        stream_messages_dispatched.load(std::sync::atomic::Ordering::Relaxed);
    if success
        && !assistant_text.is_empty()
        && protocol_messages_sent == 0
        && !cancelled.load(std::sync::atomic::Ordering::Acquire)
    {
        // Generate a descriptive title: use the first heading, first sentence,
        // or persona name + date range as fallback instead of generic "Execution output"
        let title = {
            let first_line = assistant_text.lines().next().unwrap_or("").trim();
            // Strip markdown heading prefix
            let clean = first_line.trim_start_matches('#').trim();
            if clean.len() >= 8 && clean.len() <= 120 {
                clean.to_string()
            } else {
                // Use persona name + date for a more descriptive fallback
                format!(
                    "{} — {}",
                    persona.name,
                    chrono::Local::now().format("%b %d, %H:%M")
                )
            }
        };
        let content = if assistant_text.len() > 50_000 {
            format!(
                "{}...\n[truncated at 50KB]",
                crate::utils::text::truncate_on_char_boundary(&assistant_text, 50000)
            )
        } else {
            assistant_text.clone()
        };
        let msg_id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let _ = pool.get().map(|conn| {
            // Phase 17: content_type="output" is the canonical marker for execution-
            // produced summaries. Simple-mode's useUnifiedInbox surfaces these as
            // `output` kind items via isMessageOutput(), preferring this explicit
            // signal over the pre-Phase-17 keyword heuristic.
            conn.execute(
                "INSERT INTO persona_reports (id, persona_id, execution_id, title, content, content_type, priority, created_at)
                 SELECT ?1, ?2, ?3, ?4, ?5, 'output', 'normal', ?6
                 WHERE NOT EXISTS (
                     SELECT 1 FROM persona_executions WHERE id = ?3
                     AND status IN ('completed', 'failed', 'cancelled')
                 )",
                rusqlite::params![msg_id, persona.id, execution_id, title, content, now],
            ).ok();
        });
    }

    // -- Pipeline Stage: FinalizeStatus (runner owns its terminal status) ---
    // Historically the SUCCESS-path terminal DB write happened ONLY in the
    // caller (`engine::handle_execution_result`). `run_execution` is invoked
    // non-blocking, so a drop/panic between this function returning and the
    // caller persisting left the row `running` forever (the boot sweep only
    // mops it up reactively at the next launch). The error/cancel/abort paths
    // already write in-runner; this closes the last gap so the runner owns a
    // terminal status on EVERY path.
    //
    // We write the same status the caller writes absent output assertions
    // (success → Completed, CLI-failure → Failed) with all result fields, via
    // the status-guarded `if_not_final` write so a concurrent cancel is never
    // clobbered (its `WHERE status = 'running'` guard skips a `cancelled` row).
    // The caller then either (a) refines Completed → Incomplete via a
    // `completed`-guarded CAS when an output assertion downgrades the run, or
    // (b) re-runs its `persist_status_if_not_final` as an idempotent
    // confirmation. Best-effort single shot — mirrors the existing in-runner
    // error/cancel writes; the caller's retrying persist is the backstop
    // whenever this handler DOES run.
    {
        let runner_terminal_status = if success {
            ExecutionState::Completed
        } else {
            ExecutionState::Failed
        };
        let _ = exec_repo::update_status_if_not_final(
            &pool,
            &execution_id,
            crate::db::models::UpdateExecutionStatus {
                status: runner_terminal_status,
                output_data: if assistant_text.is_empty() {
                    None
                } else {
                    Some(assistant_text.clone())
                },
                error_message: error.clone(),
                duration_ms: Some(duration_ms as i64),
                log_file_path: Some(log_file_path.clone()),
                execution_flows: execution_flows.clone(),
                input_tokens: Some(metrics.input_tokens as i64),
                output_tokens: Some(metrics.output_tokens as i64),
                cost_usd: Some(metrics.cost_usd),
                tool_steps: tool_steps_json.clone(),
                claude_session_id: metrics.session_id.clone(),
                execution_config: execution_config_json.clone(),
                log_truncated,
                business_outcome: parsed_business_outcome.clone(),
                // The class rides the SAME write as the message, so a row can
                // never carry one without the other.
                error_category: error_category.map(crate::engine::error_taxonomy::category_token),
            },
        );
    }

    // Hook emit sites — `hooks::ObservationPoint::TaskSuccess` /
    // `hooks::ObservationPoint::TaskFailure` on the two terminal branches, then
    // `hooks::ObservationPoint::SessionEnd` once the run's identity is done
    // being written. Three sites, one per declared point; the pairing test in
    // `hooks::tests` fails the build if any declared point loses its site.
    //
    // Cancellation deliberately does NOT emit — see `hooks::registry::NON_FIRE`.
    {
        let terminal_event = |point: hooks::ObservationPoint| hooks::RunEvent {
            point,
            execution_id: execution_id.clone(),
            persona_id: persona.id.clone(),
            duration_ms: Some(duration_ms),
            input_tokens: Some(metrics.input_tokens),
            output_tokens: Some(metrics.output_tokens),
            cost_usd: Some(metrics.cost_usd),
            error: error.clone(),
        };
        let terminal_point = if success {
            hooks::ObservationPoint::TaskSuccess
        } else {
            hooks::ObservationPoint::TaskFailure
        };
        hooks::emit(terminal_point, || terminal_event(terminal_point));
        hooks::emit(hooks::ObservationPoint::SessionEnd, || {
            terminal_event(hooks::ObservationPoint::SessionEnd)
        });
    }

    ExecutionResult {
        success,
        output: if assistant_text.is_empty() {
            None
        } else {
            Some(assistant_text.clone())
        },
        error,
        session_limit_reached,
        usage_limit,
        log_file_path: Some(log_file_path),
        claude_session_id: metrics.session_id.clone(),
        duration_ms,
        execution_flows,
        model_used: metrics.model_used.clone(),
        input_tokens: metrics.input_tokens,
        output_tokens: metrics.output_tokens,
        cost_usd: metrics.cost_usd,
        tool_steps: tool_steps_json,
        trace_id: Some(final_trace.trace_id.clone()),
        execution_config: execution_config_json,
        log_truncated,
        business_outcome: parsed_business_outcome,
        error_category,
    }
}

/// Close the newest still-OPEN tool step, mirroring the trace-span closer.
///
/// Returns whether a step was closed.
///
/// The CLI dispatches tools in parallel — Claude Code routinely fires Bash and
/// Read in one turn — so results do not arrive in the order the calls were
/// made. This used to peek at `tool_steps.last_mut()` and no-op when that step
/// was already closed, which left the OLDER open step open forever: with A and
/// B in flight, B's result closed B, and A's result found B closed and did
/// nothing at all. Measured over two DB snapshots (2026-06): **240 of 2,998
/// persisted steps unclosed (8.0%) across 80 of 252 executions (31.7%), 239 of
/// them mid-list**, with Bash (157) and Read (61) making up 91% of them. The
/// `tool_call` trace spans, closed a few lines below the call site by a
/// backwards search for the newest OPEN span, were **0 of 48,732** unclosed —
/// same stream, same events, the other predicate.
///
/// This is now the FALLBACK. The parser carries `tool_use_id` on both
/// `AssistantToolUse` and `ToolResult`, and `close_tool_step_for_result` pairs
/// by id first; newest-open serves only a result the CLI sent without an id.
/// It is exact whenever tools complete in LIFO order or only one call is in
/// flight.
fn close_newest_open_tool_step(
    tool_steps: &mut [ToolCallStep],
    now_ms: u64,
    content_preview: &str,
) -> bool {
    let Some(step) = tool_steps
        .iter_mut()
        .rev()
        .find(|s| s.ended_at_ms.is_none())
    else {
        return false;
    };
    close_tool_step(step, now_ms, content_preview);
    true
}

/// Close the step a tool result answers.
///
/// `step_ids` is index-aligned with `tool_steps` (the `tool_use_id` each call
/// carried). With parallel tools (Bash + Read in one turn) results arrive out
/// of order, and newest-open pairing wrote one call's output onto another's
/// step. Rules:
/// - the result's id names a step: close that step (never reopen a closed one);
/// - no id on the result: newest open step (`close_newest_open_tool_step`);
/// - an id no step carries (TodoWrite, a second tool_use in one message): only
///   a step that has no id of its own may take it, newest first.
fn close_tool_step_for_result(
    tool_steps: &mut [ToolCallStep],
    step_ids: &[Option<String>],
    tool_use_id: Option<&str>,
    now_ms: u64,
    content_preview: &str,
) -> bool {
    let Some(id) = tool_use_id else {
        return close_newest_open_tool_step(tool_steps, now_ms, content_preview);
    };
    let has_id = |i: usize| step_ids.get(i).is_some_and(Option::is_some);
    let target = match step_ids.iter().position(|s| s.as_deref() == Some(id)) {
        Some(i) => Some(i),
        None => (0..tool_steps.len())
            .rev()
            .find(|&i| !has_id(i) && tool_steps[i].ended_at_ms.is_none()),
    };
    match target.and_then(|i| tool_steps.get_mut(i)) {
        Some(step) if step.ended_at_ms.is_none() => {
            close_tool_step(step, now_ms, content_preview);
            true
        }
        _ => false,
    }
}

fn close_tool_step(step: &mut ToolCallStep, now_ms: u64, content_preview: &str) {
    // Char-safe truncation: `&s[..500]` panics when byte 500 lands inside a
    // multi-byte UTF-8 char (≤, $, em-dash, currency symbols — common in real
    // tool output). That panic failed a persona execution and stalled an
    // autonomous team cascade (eval framework run-2 finding).
    step.output_preview = if content_preview.len() > 500 {
        format!(
            "{}...",
            content_preview.chars().take(500).collect::<String>()
        )
    } else {
        content_preview.to_string()
    };
    step.ended_at_ms = Some(now_ms);
    step.duration_ms = Some(now_ms.saturating_sub(step.started_at_ms));
}

/// Stamp every tool step still open at persist time with the run's end,
/// returning how many were stamped.
///
/// The writer above removes the mid-list cases; this is the net for the tail —
/// a stream that died, timed out or was cancelled between a tool call and its
/// result. A step left with `ended_at_ms == None` in the row is read as "still
/// running" by every consumer of the record, on an execution that has finished.
///
/// `end_ms` is clamped up to each step's own start so a step can never report a
/// negative duration when the run's recorded duration and the stream clock
/// disagree.
fn finalize_open_tool_steps(tool_steps: &mut [ToolCallStep], end_ms: u64) -> usize {
    let mut stamped = 0;
    for step in tool_steps.iter_mut().filter(|s| s.ended_at_ms.is_none()) {
        let end = end_ms.max(step.started_at_ms);
        step.ended_at_ms = Some(end);
        step.duration_ms = Some(end.saturating_sub(step.started_at_ms));
        stamped += 1;
    }
    stamped
}

/// How many reviews each half of the prior-feedback block carries.
const PRIOR_FEEDBACK_CAP: usize = 5;

/// The prior-feedback block and what went into it, for the run log.
struct PriorFeedback {
    text: String,
    decisions: usize,
    expired: usize,
}

/// Render recently resolved reviews into the prompt's prior-feedback block.
///
/// A review the GC closed unanswered (`manual_reviews::is_gc_expired`) is not
/// a decision, and rendered as one it did the most damage the block can do:
/// three App Master asks that aged out on 2026-09-22/23 reached the next runs
/// under "A human reviewed your recent work ... These decisions override your
/// defaults" (71c28238). Those rows go under their own heading with no
/// override framing, and never under "Apply These Decisions".
///
/// Pure, so the wording is tested without a database or a run.
fn render_prior_feedback(reviews: &[crate::db::models::PersonaManualReview]) -> PriorFeedback {
    let (expired, decided): (Vec<_>, Vec<_>) = reviews
        .iter()
        .partition(|r| manual_review_repo::is_gc_expired(r.reviewer_notes.as_deref()));
    let decided: Vec<_> = decided.into_iter().take(PRIOR_FEEDBACK_CAP).collect();
    let expired: Vec<_> = expired.into_iter().take(PRIOR_FEEDBACK_CAP).collect();

    let mut text = String::new();
    if !decided.is_empty() {
        text.push_str(
            "\n\n## Prior Human Feedback — Apply These Decisions\n\nA human reviewed your recent work. Repeat what was approved; do NOT repeat what was rejected. These decisions override your defaults.\n\n",
        );
        for r in &decided {
            text.push_str(&format!(
                "- [{}] **{}**: {}",
                r.status.as_str(),
                r.title,
                r.description.as_deref().unwrap_or("")
            ));
            if let Some(notes) = r.reviewer_notes.as_deref() {
                if !notes.trim().is_empty() {
                    text.push_str(&format!(" — reviewer said: {notes}"));
                }
            }
            text.push('\n');
        }
    }
    if !expired.is_empty() {
        text.push_str(
            "\n\n## Expired Unanswered — No Human Read These\n\nThese reviews and questions aged out of the review queue without an answer. They are NOT decisions: nothing here was approved or rejected, and nothing here overrides your defaults. A question you still need answered is still open; ask it again.\n\n",
        );
        for r in &expired {
            text.push_str(&format!(
                "- **{}**: {}\n",
                r.title,
                r.description.as_deref().unwrap_or("")
            ));
        }
    }
    PriorFeedback {
        text,
        decisions: decided.len(),
        expired: expired.len(),
    }
}

/// Build the argv for a persona run that resumes a CLI session: the provider's
/// resume args (session, model, effort), the provider env, and the persona's
/// guardrails (`--max-budget-usd`, `--max-turns`, `--allowedTools`).
///
/// The provider's resume builder takes no persona, so until this existed a
/// resumed run (chat follow-up, healing retry, the runner's "continue") spawned
/// on Claude Code's full default roster with no turn or spend cap, while the run
/// record said the allowlist was applied. `guardrails` is the SAME value the
/// runner records on `ExecutionConfig`, so the record and argv cannot disagree.
/// `prompt_text` is `Some` only for non-Stdin prompt delivery.
fn persona_resume_cli_args(
    cli_provider: &dyn provider::CliProvider,
    session_id: &str,
    profile: Option<&ModelProfile>,
    guardrails: &personas_engine::prompt::PersonaGuardrails,
    prompt_text: Option<&str>,
) -> CliArgs {
    let mut args = match prompt_text {
        Some(text) => cli_provider.build_resume_args_with_prompt(session_id, profile, text),
        None => cli_provider.build_resume_args(session_id, profile),
    };
    if let Some(profile) = profile {
        cli_provider.apply_provider_env(&mut args, profile);
    }
    args.args.extend(guardrails.to_args());
    args
}

/// The run's error when the BYOM policy forbids its remote-HTTP provider.
/// `reason` names the list or compliance rule (`ByomPolicy::remote_provider_block`).
fn remote_policy_blocked_message(reason: &str) -> String {
    format!(
        "Blocked by BYOM policy: {reason}. No request was sent. Change the agent's model \
         profile or the policy in Settings > BYOM."
    )
}

/// The compliance-trail row for a remote-HTTP run, carrying the remote
/// provider's own id (not `claude_code`), the model, cost, duration, terminal
/// status and the policy's rule names, the same fields the CLI path records.
fn remote_http_audit_entry(
    execution_id: &str,
    persona: &Persona,
    provider_id: &str,
    profile_model: Option<&str>,
    policy_decision: &super::byom::PolicyDecision,
    result: &ExecutionResult,
    cancelled: bool,
) -> super::byom::ProviderAuditEntry {
    let status = if result.success {
        ExecutionState::Completed
    } else if cancelled {
        ExecutionState::Cancelled
    } else {
        ExecutionState::Failed
    };
    super::byom::ProviderAuditEntry {
        id: uuid::Uuid::new_v4().to_string(),
        execution_id: execution_id.to_string(),
        persona_id: persona.id.clone(),
        persona_name: persona.name.clone(),
        engine_kind: provider_id.to_string(),
        model_used: result
            .model_used
            .clone()
            .or_else(|| profile_model.map(str::to_string)),
        // The remote path has no failover ladder.
        was_failover: false,
        routing_rule_name: policy_decision.routing_rule_name.clone(),
        compliance_rule_name: policy_decision.compliance_rule_name.clone(),
        cost_usd: Some(result.cost_usd),
        duration_ms: Some(result.duration_ms as i64),
        status: status.as_str().to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
    }
}

#[cfg(test)]
mod remote_http_byom_tests {
    use super::{remote_http_audit_entry, remote_policy_blocked_message};
    use crate::db::models::{CreatePersonaInput, Persona};
    use crate::db::repos::core::personas as persona_repo;
    use crate::db::DbPool;
    use crate::engine::byom::{ByomPolicy, ComplianceRule, PolicyDecision};
    use crate::engine::types::ExecutionResult;

    fn persona(pool: &DbPool) -> Persona {
        persona_repo::create(
            pool,
            CreatePersonaInput {
                name: "Remote Writer".into(),
                system_prompt: "You write.".into(),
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
        .expect("create persona")
    }

    fn decision() -> PolicyDecision {
        PolicyDecision {
            preferred_provider: None,
            preferred_model: None,
            blocked_providers: Vec::new(),
            routing_rule_name: Some("cheap".into()),
            compliance_rule_name: Some("EU only".into()),
        }
    }

    /// A remote-HTTP run writes one audit row under its own provider label,
    /// carrying model, cost, duration, status and the rule names.
    #[test]
    fn a_remote_run_writes_one_audit_row_under_its_own_provider() {
        let pool = crate::db::init_test_db().unwrap();
        let result = ExecutionResult {
            success: true,
            model_used: Some("qwen3-max".into()),
            cost_usd: 0.012,
            duration_ms: 4_200,
            ..Default::default()
        };
        let entry = remote_http_audit_entry(
            "exec-remote",
            &persona(&pool),
            "qwen",
            Some("qwen3-coder-plus"),
            &decision(),
            &result,
            false,
        );
        crate::db::repos::execution::provider_audit::insert(&pool, &entry).unwrap();

        let rows = crate::db::repos::execution::provider_audit::list(&pool, None).unwrap();
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|r| r.execution_id == "exec-remote")
            .collect();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.engine_kind, "qwen");
        assert_eq!(row.model_used.as_deref(), Some("qwen3-max"));
        assert_eq!(row.cost_usd, Some(0.012));
        assert_eq!(row.duration_ms, Some(4_200));
        assert_eq!(row.status, "completed");
        assert_eq!(row.routing_rule_name.as_deref(), Some("cheap"));
        assert_eq!(row.compliance_rule_name.as_deref(), Some("EU only"));
        assert!(!row.was_failover);
    }

    #[test]
    fn a_failed_or_cancelled_remote_run_records_its_status() {
        let failed = ExecutionResult {
            success: false,
            ..Default::default()
        };
        let pool = crate::db::init_test_db().unwrap();
        let p = persona(&pool);
        let e = remote_http_audit_entry("e", &p, "qwen", None, &decision(), &failed, false);
        assert_eq!(e.status, "failed");
        let e = remote_http_audit_entry("e", &p, "qwen", None, &decision(), &failed, true);
        assert_eq!(e.status, "cancelled");
    }

    /// Allowed, blocked and no-policy, as the runner's remote branch sees them.
    #[test]
    fn the_policy_blocks_or_allows_the_remote_provider_with_a_named_reason() {
        let tags = vec!["healthcare".to_string()];
        let no_policy: Option<ByomPolicy> = None;
        assert!(no_policy
            .as_ref()
            .and_then(|p| p.remote_provider_block("qwen", &tags))
            .is_none());

        let mut policy = ByomPolicy {
            enabled: true,
            compliance_rules: vec![ComplianceRule {
                name: "HIPAA".into(),
                workflow_tags: vec!["healthcare".into()],
                allowed_providers: vec!["claude_code".into()],
                enabled: true,
            }],
            ..Default::default()
        };
        let reason = policy
            .remote_provider_block("qwen", &tags)
            .expect("blocked");
        let msg = remote_policy_blocked_message(&reason);
        assert!(msg.starts_with("Blocked by BYOM policy:"), "{msg}");
        assert!(msg.contains("'HIPAA'"), "{msg}");

        policy.compliance_rules[0]
            .allowed_providers
            .push("qwen".into());
        assert!(policy.remote_provider_block("qwen", &tags).is_none());
    }
}

/// Error text on a ToolCall span whose `tool_result` came back `is_error`.
/// Worded as the tool's outcome, not the execution's: a tool error is routine
/// (grep with no match exits 1) and the run may well recover from it.
const TOOL_RESULT_ERROR_SPAN: &str = "tool returned an error";

/// Close a ToolCall span with the status its `tool_result` reported. Before
/// this, every span ended `ok`, so a failed tool call was traced as a success.
fn end_tool_call_span(trace: &TraceCollector, span_id: &str, is_error: bool) {
    if is_error {
        trace.end_span_error(span_id, TOOL_RESULT_ERROR_SPAN);
    } else {
        trace.end_span_ok(span_id);
    }
}

#[cfg(test)]
mod tool_result_span_tests {
    use super::{end_tool_call_span, SpanType, TraceCollector, TOOL_RESULT_ERROR_SPAN};

    #[test]
    fn an_errored_tool_result_ends_its_span_with_an_error_and_a_clean_one_ok() {
        let trace = TraceCollector::new("exec-t", "persona-t", None);
        let failed = trace.start_span(SpanType::ToolCall, "ToolCall: Bash", None, None);
        let clean = trace.start_span(SpanType::ToolCall, "ToolCall: Read", None, None);

        end_tool_call_span(&trace, &failed, true);
        end_tool_call_span(&trace, &clean, false);

        let failed = trace.get_span(&failed).expect("failed span");
        assert_eq!(failed.error.as_deref(), Some(TOOL_RESULT_ERROR_SPAN));
        assert!(failed.end_ms.is_some());
        let clean = trace.get_span(&clean).expect("clean span");
        assert_eq!(clean.error, None);
        assert!(clean.end_ms.is_some());
    }
}

#[cfg(test)]
mod persona_resume_guardrail_tests {
    use super::persona_resume_cli_args;
    use crate::engine::provider::{resolve_provider, EngineKind};
    use personas_engine::prompt::PersonaGuardrails;

    fn flag_value(args: &[String], flag: &str) -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    }

    /// The defect: a resumed run of a persona restricted to a roster with a
    /// turn and budget cap spawned with none of the three flags.
    #[test]
    fn a_resumed_persona_run_carries_its_roster_turn_cap_and_budget() {
        let provider = resolve_provider(EngineKind::ClaudeCode);
        let guardrails = PersonaGuardrails {
            max_budget_usd: Some(0.75),
            max_turns: Some(7),
            allowed_tools: Some(vec!["Read".into(), "Grep".into()]),
        };
        for prompt in [None, Some("go on")] {
            let args =
                persona_resume_cli_args(&*provider, "sess-g", None, &guardrails, prompt).args;
            assert_eq!(flag_value(&args, "--resume").as_deref(), Some("sess-g"));
            assert_eq!(
                flag_value(&args, "--allowedTools").as_deref(),
                Some("Read,Grep")
            );
            assert_eq!(flag_value(&args, "--max-turns").as_deref(), Some("7"));
            assert_eq!(
                flag_value(&args, "--max-budget-usd").as_deref(),
                Some("0.75")
            );
            // The record's roster source names the flag the argv carries.
            assert_eq!(guardrails.tool_roster_source(), "cli_allowlist");
        }
    }

    /// An unguarded persona resumes byte-for-byte as before.
    #[test]
    fn an_unguarded_persona_resume_is_unchanged() {
        let provider = resolve_provider(EngineKind::ClaudeCode);
        let guardrails = PersonaGuardrails::default();
        let args = persona_resume_cli_args(&*provider, "sess-u", None, &guardrails, None);
        let plain = provider.build_resume_args("sess-u", None);
        assert_eq!(args.args, plain.args);
        assert_eq!(guardrails.tool_roster_source(), "cli_default");
    }
}

#[cfg(test)]
mod prior_feedback_tests {
    use super::render_prior_feedback;
    use crate::db::models::{ManualReviewStatus, PersonaManualReview};
    use crate::db::repos::communication::manual_reviews::GC_AUTO_RESOLVED_NOTE;

    fn review(title: &str, status: ManualReviewStatus, notes: Option<&str>) -> PersonaManualReview {
        PersonaManualReview {
            id: format!("rev-{title}"),
            execution_id: Some("exec-1".into()),
            persona_id: "p1".into(),
            title: title.into(),
            description: Some(format!("about {title}")),
            severity: "info".into(),
            context_data: None,
            suggested_actions: None,
            status,
            reviewer_notes: notes.map(str::to_string),
            resolved_at: Some("2026-09-23T10:00:00Z".into()),
            created_at: "2026-09-20T10:00:00Z".into(),
            updated_at: "2026-09-23T10:00:00Z".into(),
            use_case_id: None,
            assignment_id: None,
            step_id: None,
        }
    }

    /// 71c28238: a GC-closed ask renders only under "Expired unanswered",
    /// never after "override your defaults".
    #[test]
    fn a_gc_closed_review_is_expired_not_a_decision() {
        let fb = render_prior_feedback(&[
            review(
                "Merge PR 57?",
                ManualReviewStatus::Resolved,
                Some(GC_AUTO_RESOLVED_NOTE),
            ),
            review("Ship the parser", ManualReviewStatus::Approved, Some("yes")),
        ]);
        assert_eq!((fb.decisions, fb.expired), (1, 1));
        let decisions_at = fb
            .text
            .find("Apply These Decisions")
            .expect("decisions block");
        let expired_at = fb.text.find("Expired Unanswered").expect("expired block");
        assert!(decisions_at < expired_at, "{}", fb.text);
        let decisions = &fb.text[decisions_at..expired_at];
        assert!(
            decisions.contains("[approved] **Ship the parser**"),
            "{decisions}"
        );
        assert!(!decisions.contains("Merge PR 57?"), "{decisions}");
        let expired = &fb.text[expired_at..];
        assert!(expired.contains("**Merge PR 57?**"), "{expired}");
        assert!(expired.contains("NOT decisions"), "{expired}");
        assert!(!expired.contains("override your defaults."), "{expired}");
        assert!(!expired.contains("[resolved]"), "{expired}");
    }

    /// Only expired rows: no "Apply These Decisions" block at all.
    #[test]
    fn only_expired_reviews_render_no_decision_block() {
        let fb = render_prior_feedback(&[review(
            "Which channel?",
            ManualReviewStatus::Resolved,
            Some("earlier note (auto-resolved: stale > GC threshold)"),
        )]);
        assert_eq!((fb.decisions, fb.expired), (0, 1));
        assert!(!fb.text.contains("Apply These Decisions"), "{}", fb.text);
        assert!(!fb.text.contains("A human reviewed"), "{}", fb.text);
        assert!(fb.text.contains("**Which channel?**"), "{}", fb.text);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        close_newest_open_tool_step, close_tool_step_for_result, finalize_open_tool_steps,
        ToolCallStep, DEFAULT_EXECUTION_TIMEOUT_MS,
    };

    fn step(step_index: u32, tool_name: &str, started_at_ms: u64) -> ToolCallStep {
        ToolCallStep {
            step_index,
            tool_name: tool_name.to_string(),
            input_preview: String::new(),
            output_preview: String::new(),
            started_at_ms,
            ended_at_ms: None,
            duration_ms: None,
        }
    }

    /// Two tools dispatched before either result lands — the shape Claude Code
    /// produces for a Bash + Read turn. The old `last_mut()` peek closed B and
    /// then no-opped on A, leaving A open forever.
    #[test]
    fn two_parallel_tool_calls_both_close() {
        let mut steps = vec![step(0, "Bash", 100), step(1, "Read", 120)];

        assert!(close_newest_open_tool_step(&mut steps, 300, "read output"));
        assert!(close_newest_open_tool_step(&mut steps, 500, "bash output"));

        assert_eq!(steps[1].ended_at_ms, Some(300), "newest open closes first");
        assert_eq!(steps[1].duration_ms, Some(180));
        assert_eq!(steps[1].output_preview, "read output");
        assert_eq!(
            steps[0].ended_at_ms,
            Some(500),
            "the older open step must not be skipped because a newer one is closed"
        );
        assert_eq!(steps[0].duration_ms, Some(400));
        assert_eq!(steps[0].output_preview, "bash output");
    }

    #[test]
    fn a_result_with_no_open_step_closes_nothing() {
        let mut steps = vec![step(0, "Bash", 100)];
        assert!(close_newest_open_tool_step(&mut steps, 200, "first"));
        assert!(!close_newest_open_tool_step(&mut steps, 400, "stray"));
        assert_eq!(
            steps[0].ended_at_ms,
            Some(200),
            "an already-closed step is never reopened"
        );
        assert_eq!(steps[0].output_preview, "first");
    }

    /// `&s[..500]` panics when byte 500 lands inside a multi-byte char.
    #[test]
    fn oversized_multibyte_output_truncates_without_panicking() {
        let mut steps = vec![step(0, "Bash", 0)];
        let preview = "≤".repeat(400); // 1200 bytes, 400 chars
        assert!(close_newest_open_tool_step(&mut steps, 10, &preview));
        assert_eq!(
            steps[0].output_preview.chars().count(),
            403,
            "400 chars fit under the 500-CHAR take; the byte length is what tripped the cap"
        );
    }

    /// case 6: parallel tools, results out of order. With the ids the parser
    /// now carries, A's result closes A even though B is the newest open step.
    #[test]
    fn a_result_closes_the_step_its_tool_use_id_names() {
        let mut steps = vec![step(0, "Bash", 0), step(1, "Read", 10)];
        let ids = vec![Some("a".to_string()), Some("b".to_string())];

        assert!(close_tool_step_for_result(
            &mut steps,
            &ids,
            Some("a"),
            300,
            "bash output"
        ));
        assert_eq!(
            steps[0].ended_at_ms,
            Some(300),
            "A is closed by its own result"
        );
        assert_eq!(steps[0].output_preview, "bash output");
        assert_eq!(steps[1].ended_at_ms, None, "B stays open");
        assert_eq!(steps[1].output_preview, "");

        assert!(close_tool_step_for_result(
            &mut steps,
            &ids,
            Some("b"),
            400,
            "read output"
        ));
        assert_eq!(steps[1].ended_at_ms, Some(400));
        assert_eq!(steps[1].output_preview, "read output");
    }

    /// [guard] a result with no id still closes the newest open step.
    #[test]
    fn a_result_without_an_id_falls_back_to_newest_open() {
        let mut steps = vec![step(0, "Bash", 0), step(1, "Read", 10)];
        let ids = vec![Some("a".to_string()), Some("b".to_string())];
        assert!(close_tool_step_for_result(
            &mut steps, &ids, None, 300, "out"
        ));
        assert_eq!(steps[1].ended_at_ms, Some(300));
        assert_eq!(steps[0].ended_at_ms, None);
    }

    /// A result whose id names no tracked step (TodoWrite, a second tool_use
    /// in one message) must not close a step that carries a different id.
    #[test]
    fn a_result_for_an_untracked_id_closes_no_tracked_step() {
        let mut steps = vec![step(0, "Bash", 0)];
        let ids = vec![Some("a".to_string())];
        assert!(!close_tool_step_for_result(
            &mut steps,
            &ids,
            Some("todo"),
            300,
            "x"
        ));
        assert_eq!(steps[0].ended_at_ms, None);
    }

    #[test]
    fn finalizer_stamps_only_the_steps_the_stream_left_open() {
        let mut steps = vec![
            step(0, "Bash", 100),
            step(1, "Read", 200),
            step(2, "Edit", 900),
        ];
        steps[1].ended_at_ms = Some(400);
        steps[1].duration_ms = Some(200);

        assert_eq!(finalize_open_tool_steps(&mut steps, 1_000), 2);

        assert_eq!(steps[0].ended_at_ms, Some(1_000));
        assert_eq!(steps[0].duration_ms, Some(900));
        assert_eq!(
            steps[1].ended_at_ms,
            Some(400),
            "a closed step keeps its own end"
        );
        assert_eq!(steps[1].duration_ms, Some(200));
        assert_eq!(steps[2].ended_at_ms, Some(1_000));
        assert_eq!(steps[2].duration_ms, Some(100));

        assert_eq!(
            finalize_open_tool_steps(&mut steps, 2_000),
            0,
            "finalizing twice must be a no-op — nothing is left open"
        );
    }

    /// A step that started after the recorded run end (clock skew between the
    /// stream's monotonic elapsed time and the persisted duration) must not
    /// produce a step that ends before it began.
    #[test]
    fn finalizer_never_writes_a_negative_duration() {
        let mut steps = vec![step(0, "Bash", 5_000)];
        assert_eq!(finalize_open_tool_steps(&mut steps, 1_000), 1);
        assert_eq!(steps[0].ended_at_ms, Some(5_000));
        assert_eq!(steps[0].duration_ms, Some(0));
    }

    /// Defensive guard: the fallback must stay above the Claude Code CLI
    /// 2.1.113 subagent-stall cutoff (10 minutes). See handoff T6 in
    /// `.planning/handoffs/2026-04-17-claude-cli-2-1-111-adapter-drift.md`.
    #[test]
    fn default_execution_timeout_exceeds_cli_subagent_stall_cutoff() {
        const CLI_SUBAGENT_STALL_CUTOFF_MS: u64 = 600_000;
        const _: () = assert!(
            DEFAULT_EXECUTION_TIMEOUT_MS > CLI_SUBAGENT_STALL_CUTOFF_MS,
            "DEFAULT_EXECUTION_TIMEOUT_MS must be > CLI_SUBAGENT_STALL_CUTOFF_MS so the \
             CLI's clearer error can surface before personas' generic timeout fires"
        );
    }

    #[test]
    fn default_execution_timeout_is_660_000_ms() {
        assert_eq!(DEFAULT_EXECUTION_TIMEOUT_MS, 660_000);
    }
}

// ---------------------------------------------------------------------------
// The `browser` connector (spark browser-control, WP3)
// ---------------------------------------------------------------------------

/// The builtin connector that grants a persona the browser lane. Mirrors
/// `scripts/connectors/builtin/browser.json`'s `name`.
pub(crate) const BROWSER_CONNECTOR: &str = "browser";

/// The one execution's browser-bridge session, and the `--mcp-config` file
/// that points its CLI at it.
///
/// **Why a guard rather than a teardown call.** The session token IS the
/// capability: while it lives, whatever holds it can reach the operator's
/// Whitelist through this app. A revoke placed on the normal exit path would
/// leave it alive on every other one — a cancelled run, a failover that gives
/// up, a timeout, a panic-unwind — and an execution's reach into the
/// operator's web apps must not outlive the execution. `Drop` is the only
/// placement that covers all of them, and it is the same reasoning (and the
/// same shape) as the `SidecarScrubGuard` built directly above it.
pub(crate) struct BrowserConnectorSession {
    token: String,
    pub(crate) config_path: std::path::PathBuf,
}

impl BrowserConnectorSession {
    /// Open a bridge session for this run, or `None` when the persona did not
    /// bind the `browser` connector.
    ///
    /// `None` is also the answer when the local HTTP server is down or the
    /// config cannot be written. There is then no bridge to point at, and a
    /// run that continues without the browser tools is strictly better than a
    /// run that fails over something optional — the log line at the call site
    /// only claims the lane when this returned `Some`.
    pub(crate) fn open(
        pool: &crate::db::DbPool,
        tools: &[crate::db::models::PersonaToolDefinition],
        execution_id: &str,
        exec_dir: &std::path::Path,
    ) -> Option<Self> {
        if !binds_browser_connector(pool, tools) {
            return None;
        }
        // `Principal::Session(<execution id>)` is what every refusal, lease
        // and ledger row will name — so a tab held by one run says WHICH run,
        // and `browser_lease_revoke` has something to take it back from.
        let token = crate::browser_bridge::register_session(
            crate::browser_bridge::backend::Principal::Session(execution_id.to_string()),
            crate::browser_bridge::policy::AllowPolicy::Whitelist,
        );
        let Some(config) = crate::commands::browser::bridge_mcp_config_json(&token) else {
            tracing::debug!(
                "browser connector: local_http is not up; this run gets no browser tools"
            );
            crate::browser_bridge::revoke_session(&token);
            return None;
        };
        let dir = exec_dir.join(".claude");
        let path = dir.join("browser-mcp-config.json");
        let written = serde_json::to_string_pretty(&config)
            .map_err(|e| std::io::Error::other(e.to_string()))
            .and_then(|body| std::fs::create_dir_all(&dir).map(|()| body))
            .and_then(|body| std::fs::write(&path, body));
        if let Err(e) = written {
            tracing::warn!(
                error = %e,
                path = %path.display(),
                "browser connector: could not write the bridge --mcp-config"
            );
            crate::browser_bridge::revoke_session(&token);
            return None;
        }
        Some(Self {
            token,
            config_path: path,
        })
    }
}

impl Drop for BrowserConnectorSession {
    fn drop(&mut self) {
        crate::browser_bridge::revoke_session(&self.token);
        // The file carries a session token and the default exec_dir is a
        // stable, reused per-persona directory. Once revoked the token is
        // inert, but leaving it on disk is still a stale credential sitting
        // exactly where the next run will look.
        if let Err(e) = std::fs::remove_file(&self.config_path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    error = %e,
                    "browser connector: could not scrub the bridge --mcp-config"
                );
            }
        }
    }
}

/// Does this persona bind the `browser` connector?
///
/// Matched the way `resolve_credential_env_vars` matches every other
/// connector — a tool whose name is one of the connector's declared services,
/// or a tool naming the connector as its required credential type — and
/// deliberately NOT by a `browser_` name prefix. A persona could define a tool
/// called `browser_helper` that has nothing to do with this bridge, and
/// prefix-matching would hand it the operator's logged-in web apps.
fn binds_browser_connector(
    pool: &crate::db::DbPool,
    tools: &[crate::db::models::PersonaToolDefinition],
) -> bool {
    if tools
        .iter()
        .any(|t| t.requires_credential_type.as_deref() == Some(BROWSER_CONNECTOR))
    {
        return true;
    }
    let Ok(connectors) = crate::db::repos::resources::connectors::get_all(pool) else {
        return false;
    };
    let Some(connector) = connectors.iter().find(|c| c.name == BROWSER_CONNECTOR) else {
        return false;
    };
    let Ok(services) = serde_json::from_str::<Vec<serde_json::Value>>(&connector.services) else {
        tracing::warn!("browser connector: unparseable services; treating as unbound");
        return false;
    };
    services.iter().any(|s| {
        s.get("toolName")
            .and_then(|v| v.as_str())
            .is_some_and(|name| tools.iter().any(|t| t.name == name))
    })
}

#[cfg(test)]
mod browser_connector_tests {
    use super::*;
    use crate::db::models::PersonaToolDefinition;

    fn tool(name: &str, cred: Option<&str>) -> PersonaToolDefinition {
        PersonaToolDefinition {
            id: format!("tool-{name}"),
            name: name.to_string(),
            category: "browser".into(),
            description: String::new(),
            script_path: String::new(),
            input_schema: None,
            output_schema: None,
            requires_credential_type: cred.map(str::to_string),
            implementation_guide: None,
            is_builtin: true,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    /// The contract deliverable 2 asks for: a persona that binds the
    /// connector is recognised, one that does not is not — and a tool that
    /// merely LOOKS browser-shaped does not count, which is the whole reason
    /// this is a service lookup and not a prefix match.
    #[test]
    fn only_a_real_binding_opens_the_browser_lane() {
        let pool = crate::db::init_test_db().expect("test db");

        // The builtin seed is what declares the service names; if it is not
        // in this database the lookup must answer "unbound", never "sure".
        let seeded = crate::db::repos::resources::connectors::get_all(&pool)
            .unwrap_or_default()
            .iter()
            .any(|c| c.name == BROWSER_CONNECTOR);

        // A tool naming the connector as its credential type always binds —
        // it needs no seed row to be unambiguous.
        assert!(binds_browser_connector(
            &pool,
            &[tool("drive_anything", Some(BROWSER_CONNECTOR))]
        ));

        // Nothing browser-ish about it at all.
        assert!(!binds_browser_connector(
            &pool,
            &[tool("read_file", Some("codebase"))]
        ));

        // The prefix trap: a persona-defined tool that merely starts with
        // `browser_` must NOT be handed the operator's web apps.
        assert!(!binds_browser_connector(
            &pool,
            &[tool("browser_helper", None)]
        ));

        if seeded {
            // A declared service name binds.
            assert!(binds_browser_connector(
                &pool,
                &[tool("browser_click", None)]
            ));
        }
    }
}

#[cfg(test)]
mod checkout_drift_tests {
    use super::*;

    fn fp(branch: &str, dirty: usize) -> (String, usize) {
        (branch.to_string(), dirty)
    }

    #[test]
    fn an_untouched_checkout_reports_nothing() {
        assert_eq!(
            describe_checkout_drift(&fp("main", 3), &fp("main", 3)),
            None
        );
        // Dirt the run CLEANED is not drift — the operator lost nothing.
        assert_eq!(
            describe_checkout_drift(&fp("main", 5), &fp("main", 1)),
            None
        );
    }

    #[test]
    fn a_parked_checkout_names_both_halves() {
        let drift = describe_checkout_drift(&fp("main", 0), &fp("feat/x", 23))
            .expect("moved HEAD and new dirt is drift");
        assert!(drift.contains("HEAD moved main -> feat/x"), "{drift}");
        assert!(drift.contains("23 new uncommitted path(s)"), "{drift}");
    }

    #[test]
    fn new_dirt_alone_is_enough() {
        let drift =
            describe_checkout_drift(&fp("main", 2), &fp("main", 4)).expect("new dirt is drift");
        assert!(
            drift.contains("2 new uncommitted path(s) (2 -> 4)"),
            "{drift}"
        );
        assert!(!drift.contains("HEAD moved"), "{drift}");
    }

    #[test]
    fn the_authoring_root_is_under_the_data_dir() {
        // The containment check is only meaningful if the root ends in the
        // dirname the orchestrator's own root ends in.
        let root = authoring_worktrees_root_for_runner();
        assert!(root.ends_with(personas_engine::unattended_worktree::AUTHORING_WORKTREES_DIRNAME));
    }
}

#[cfg(test)]
mod exec_dir_lane_tests {
    use super::*;
    use std::path::Path;

    /// The precedence, one rung at a time: `_projectId` beats every other
    /// lane (including a pinned repo's per-execution worktree), and scratch is
    /// only what is left when nothing else applies.
    #[test]
    fn the_bound_project_wins_and_each_lane_yields_to_the_one_above() {
        let bound = Path::new("/gigs/acme");
        let wt = Path::new("/wt/exec");
        let step = Path::new("/wt/step");
        let home = Path::new("/repo/home");

        assert_eq!(
            pick_exec_dir_lane(Some(bound), Some(wt), Some(step), Some(home)),
            ExecDirLane::BoundProject(bound)
        );
        assert_eq!(
            pick_exec_dir_lane(Some(bound), None, None, None),
            ExecDirLane::BoundProject(bound)
        );
        assert_eq!(
            pick_exec_dir_lane(None, Some(wt), Some(step), Some(home)),
            ExecDirLane::ExecWorktree(wt)
        );
        assert_eq!(
            pick_exec_dir_lane(None, None, Some(step), Some(home)),
            ExecDirLane::StepWorktree(step)
        );
        assert_eq!(
            pick_exec_dir_lane(None, None, None, Some(home)),
            ExecDirLane::HomeProject(home)
        );
        assert_eq!(
            pick_exec_dir_lane(None, None, None, None),
            ExecDirLane::Scratch
        );
    }
}

#[cfg(test)]
mod stdout_line_clip_tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, BufReader};

    async fn read_one(payload: Vec<u8>) -> Option<(String, Option<Clip>)> {
        let (client, mut server) = tokio::io::duplex(16 * 1024);
        // The handle is held and aborted once the read returns: the writer
        // parks forever so the reader sees no EOF before the line arrives.
        let writer = tokio::spawn(async move {
            let _ = server.write_all(&payload).await;
            let _ = server.write_all(b"\n").await;
            let _ = server.flush().await;
            std::future::pending::<()>().await;
        });
        let mut reader = BufReader::new(client);
        let got = read_stdout_line(&mut reader).await.unwrap();
        writer.abort();
        got
    }

    #[tokio::test]
    async fn a_record_over_the_old_64k_cap_arrives_whole() {
        let body = "x".repeat(100 * 1024);
        let line = format!(r#"{{"type":"user","message":{{"content":"{body}"}}}}"#);
        let (got, clip) = read_one(line.clone().into_bytes()).await.expect("a line");
        assert!(clip.is_none(), "a 100 KB record was clipped");
        assert_eq!(got, line);
    }

    #[tokio::test]
    async fn a_record_over_the_cap_is_reported_out_of_band_without_a_marker() {
        let line = format!(
            r#"{{"type":"user","pad":"{}"}}"#,
            "y".repeat(RUNNER_STDOUT_MAX_LINE_BYTES)
        );
        let (got, clip) = read_one(line.into_bytes()).await.expect("a line");
        let clip = clip.expect("over-cap line must report a clip");
        assert!(!got.ends_with("[truncated]"), "marker must not be in-band");
        assert_eq!(got.len(), clip.at_bytes());
        let (_, display) = parser::parse_stream_line_bounded(&got, Some(clip));
        assert!(display
            .expect("clip surfaces a line")
            .contains("[clipped] a `user` record"));
    }
}
