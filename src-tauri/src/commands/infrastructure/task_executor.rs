//! Task execution engine -- executes dev-tools tasks through the fleet.
//!
//! Follows the same BackgroundJobManager pattern as idea_scanner.rs for the
//! job ledger and the live panel (status + output events, DB updates). The
//! process itself is NOT this module's any more: every task is admitted as a
//! headless fleet session through the fleet's one door (`queue::admit`,
//! origin `dev_runner`, run label `dev-runner:<batch>`), so it is visible in
//! the fleet grid and counted against the global `fleet.max_parallel_sessions`
//! cap like every other session. The runner attaches to that session's
//! cooked display lines and lifecycle state and forwards them into the same
//! `TASK_EXEC_JOBS` stream the panel always read — see [`run_task_execution`].

use std::sync::Arc;

use serde_json::json;
use tauri::{Emitter, State};
use tokio_util::sync::CancellationToken;

use crate::background_job::spawn_guarded;
use crate::background_job::BackgroundJobManager;
use crate::commands::fleet::queue::{self, DispatchOrigin, DispatchRequest};
use crate::commands::fleet::registry::registry;
use crate::commands::fleet::types::{FleetSessionMode, FleetSessionState};
use crate::commands::fleet::wait;
use crate::commands::infrastructure::run_checkpoints as checkpoints;
use crate::db::repos::dev_tools as repo;
use crate::engine::event_registry::event_name;
use crate::error::AppError;
use crate::ipc_auth::require_auth;
use crate::AppState;

// =============================================================================
// Job state
// =============================================================================

#[derive(Clone, Default)]
struct TaskExecExtra;

static TASK_EXEC_JOBS: BackgroundJobManager<TaskExecExtra> = BackgroundJobManager::new(
    "task-executor lock poisoned",
    event_name::TASK_EXEC_STATUS,
    event_name::TASK_EXEC_OUTPUT,
);

#[derive(Clone, Default)]
struct AutoRunExtra;

static AUTO_RUN_JOBS: BackgroundJobManager<AutoRunExtra> = BackgroundJobManager::new(
    "auto-run lock poisoned",
    event_name::AUTO_RUN_STATUS,
    event_name::AUTO_RUN_STATUS, // no separate output stream; status doubles
);

// =============================================================================
// Context gathering (with warning collection)
// =============================================================================

struct TaskContext {
    idea: Option<String>,
    /// The execution plan the ANALYSING model left on the backlog item — the
    /// work itself, not context about it. `None` for an item filed before the
    /// plan contract or by a producer that files none, in which case the prompt
    /// falls back to asking the worker to plan (see [`build_task_prompt`]).
    plan: Option<personas_core::models::IdeaPlan>,
    goal: Option<String>,
    codebase: Option<String>,
    /// What this project development loop has already learned: constraints
    /// from rejected ideas first, then settled decisions, then outcomes of
    /// earlier tasks. Before Phase 2 the executor was memory-blind, so a
    /// guardrail recorded at triage time never reached the agent that could
    /// violate it. (docs/plans/backlog-memory-loop.md Phase 2.)
    memories: Option<String>,
    warnings: Vec<String>,
}

fn gather_task_context(
    pool: &crate::db::DbPool,
    source_idea_id: Option<&str>,
    goal_id: Option<&str>,
    project_id: &str,
) -> TaskContext {
    let mut warnings = Vec::new();

    // ONE read. The prose and the plan are two fields of the same row, and for
    // two commits they were not: `plan` reached neither `IDEA_COLUMNS` nor
    // `DevIdea`, so the plan had to be fetched by a second query through a
    // module that existed only because the column was unreadable. Both are on
    // the row now, so both come off one `get_idea_by_id`.
    //
    // A read failure is a warning and never a refusal: the prompt degrades to
    // the no-plan shape, which is exactly what every item filed before this
    // contract will use.
    let (idea, plan) = match source_idea_id {
        Some(idea_id) => match repo::get_idea_by_id(pool, idea_id) {
            Ok(idea) => {
                let mut s = String::new();
                if let Some(desc) = &idea.description {
                    s.push_str(desc);
                    s.push('\n');
                }
                if let Some(reasoning) = &idea.reasoning {
                    s.push_str(reasoning);
                    s.push('\n');
                }
                // `is_actionable` rather than `is_some`: a plan whose steps name
                // no file cannot be scheduled against anything, and handing one
                // to a worker as if it were a plan is worse than handing it none.
                let plan = crate::db::models::IdeaPlan::from_json(idea.plan.as_deref())
                    .filter(|p| p.is_actionable());
                (Some(s), plan)
            }
            Err(e) => {
                tracing::warn!(idea_id, error = %e, "Failed to load linked idea context");
                warnings.push(format!("Could not load linked idea {idea_id}: {e}"));
                (None, None)
            }
        },
        None => (None, None),
    };

    let goal = match goal_id {
        Some(gid) => match repo::get_goal_by_id(pool, gid) {
            Ok(goal) => {
                let mut s = goal.title.to_string();
                if let Some(desc) = &goal.description {
                    s.push_str(&format!(": {desc}"));
                }
                s.push('\n');
                Some(s)
            }
            Err(e) => {
                tracing::warn!(goal_id = gid, error = %e, "Failed to load linked goal context");
                warnings.push(format!("Could not load linked goal {gid}: {e}"));
                None
            }
        },
        None => None,
    };

    let codebase = match repo::list_contexts_by_project(pool, project_id, None) {
        Ok(contexts) if !contexts.is_empty() => {
            let mut s = String::new();
            for ctx in &contexts {
                s.push_str(&format!("### {}\n", ctx.name));
                if let Some(desc) = &ctx.description {
                    s.push_str(&format!("{desc}\n"));
                }
                s.push_str(&format!("Files: {}\n\n", ctx.file_paths));
            }
            Some(s)
        }
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(project_id, error = %e, "Failed to load codebase contexts");
            warnings.push(format!("Could not load codebase contexts: {e}"));
            None
        }
    };

    // Budgeted so a long-lived project cannot crowd out the task itself:
    // at most 12 memories and ~1.5k characters, constraints ordered first.
    let memories = match crate::db::repos::dev_memories::get_for_injection(pool, project_id, 12) {
        Ok(rows) => crate::db::repos::dev_memories::render_for_prompt(&rows, 1_500),
        Err(e) => {
            tracing::warn!(project_id, error = %e, "Failed to load project memories");
            warnings.push(format!("Could not load project memories: {e}"));
            None
        }
    };

    TaskContext {
        idea,
        plan,
        goal,
        codebase,
        memories,
        warnings,
    }
}

// =============================================================================
// Outcome memory (docs/plans/backlog-memory-loop.md Phase 2)
// =============================================================================

/// Write what a finished run taught this project into the development loop
/// memory. Goal signals already recorded that a task ENDED; this records what
/// was learned, so the next scan and the next task can read it. The project is
/// re-read from the task row rather than threaded through every spawn closure -
/// one indexed lookup at a terminal moment, and no capture plumbing to drift.
///
/// Idempotent by construction: dev_memories has a unique index on
/// (project_id, source_kind, source_id), so a retried task cannot inflate the
/// record with duplicate outcomes.
/// `pub(crate)` so the headless write-back door
/// ([`super::app_master_writeback`]) closes a task through the SAME learning
/// write-backs `finalize_task` uses. A worker-reported outcome must teach the
/// project exactly what an in-app run teaches it, and the only way to guarantee
/// that is to call this rather than to copy it.
pub(crate) fn record_task_outcome(pool: &crate::db::DbPool, task_id: &str, ok: bool, detail: &str) {
    let task = match repo::get_task_by_id(pool, task_id) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(task_id, error = %e, "outcome memory: task lookup failed");
            return;
        }
    };
    let project_id = match task.project_id.as_deref() {
        Some(p) if !p.is_empty() => p,
        // A task with no project has nowhere to remember anything.
        _ => return,
    };

    // Failures carry more forward than successes: the next attempt needs to
    // know what already did not work.
    let (importance, verb) = if ok { (5, "completed") } else { (7, "FAILED") };
    let title = format!("Task {verb}: {}", task.title);
    let mut content = format!("A dev-runner task {verb}: {}.", task.title);
    if let Some(idea_id) = task.source_idea_id.as_deref() {
        content.push_str(&format!(" Promoted from backlog idea {idea_id}."));
    }
    if !detail.trim().is_empty() {
        content.push_str(&format!(" {}", detail.trim()));
    }

    if let Err(e) = crate::db::repos::dev_memories::record(
        pool,
        project_id,
        "learned",
        &title,
        &content,
        importance,
        "task_outcome",
        Some(task_id),
    ) {
        tracing::warn!(task_id, error = %e, "outcome memory: write failed");
    }
}

// =============================================================================
// Prompt construction
// =============================================================================

/// Render the item's own plan as the WORK — numbered steps, each with the files
/// it touches and the condition that makes it finished.
///
/// The heading is `## Plan` and it sits immediately under the task, ahead of
/// the execution strategy, because position is the instruction here: the same
/// prose under `## Background` is what the worker ignored while it wrote a plan
/// of its own.
fn render_plan(plan: &personas_core::models::IdeaPlan) -> String {
    let mut s = String::from("## Plan\n");
    s.push_str(
        "This work has already been analysed and planned. These steps ARE the task - \
         execute them in order. Do not re-plan and do not re-scope. If a step turns out \
         to be wrong against the real code, say so in your summary and stop; do not \
         silently substitute your own plan.\n\n",
    );
    for step in &plan.steps {
        s.push_str(&format!("{}. {}\n", step.n, step.action.trim()));
        if !step.files.is_empty() {
            s.push_str(&format!("   - Files: {}\n", step.files.join(", ")));
        }
        let done_when = step.done_when.trim();
        if !done_when.is_empty() {
            s.push_str(&format!("   - Done when: {done_when}\n"));
        }
    }
    s.push('\n');
    s
}

#[allow(clippy::too_many_arguments)]
fn build_task_prompt(
    task_title: &str,
    task_description: Option<&str>,
    idea_context: Option<String>,
    idea_plan: Option<personas_core::models::IdeaPlan>,
    goal_context: Option<String>,
    codebase_context: Option<String>,
    memory_context: Option<String>,
    depth: &str,
) -> String {
    let mut prompt = String::new();

    // A plan only counts when it is actionable — `IdeaPlan::is_actionable()` is
    // the ONE definition of that (every step names a path), and inventing a
    // second one here is how the wave computation and the prompt would come to
    // disagree about which items are planned.
    let plan = idea_plan.filter(|p| p.is_actionable());

    prompt.push_str("You are an expert software engineer. Execute the following task:\n\n");
    prompt.push_str(&format!("## Task: {task_title}\n"));
    if let Some(desc) = task_description {
        prompt.push_str(desc);
        prompt.push('\n');
    }
    prompt.push('\n');

    if let Some(plan) = &plan {
        prompt.push_str(&render_plan(plan));
    }

    // Depth-specific instructions. When a plan is present the research and
    // planning phases are SUPPRESSED: asking a worker to "write a detailed
    // plan" right after handing it one is how the plan gets ignored, and it
    // spends the expensive part of the run redoing analysis that already
    // happened. Execution and validation survive — those are the phases the
    // depth was actually chosen for.
    match (depth, plan.is_some()) {
        ("campaign", false) => {
            prompt.push_str("## Execution Strategy: Campaign\n");
            prompt.push_str("This task has multiple deliverables. Break it into subtasks first:\n");
            prompt.push_str("1. Analyze the goal and identify 3-7 concrete subtasks\n");
            prompt.push_str("2. Execute each subtask in sequence\n");
            prompt.push_str("3. After each subtask, report progress and what was completed\n");
            prompt.push_str("4. When all subtasks are done, provide a consolidated summary\n\n");
        }
        ("campaign", true) => {
            prompt.push_str("## Execution Strategy: Campaign\n");
            prompt.push_str(
                "This task has multiple deliverables and the Plan above is the subtask list:\n",
            );
            prompt.push_str("1. Execute each planned step in sequence\n");
            prompt.push_str("2. After each step, report progress and what was completed\n");
            prompt.push_str("3. When all steps are done, provide a consolidated summary\n\n");
        }
        ("deep_build", false) => {
            prompt.push_str("## Execution Strategy: Deep Build\n");
            prompt.push_str(
                "This is a complex task requiring thorough planning before implementation:\n",
            );
            prompt.push_str("1. **Research phase**: Explore the codebase, identify all affected files and dependencies\n");
            prompt.push_str("2. **Planning phase**: Write a detailed plan with specific file changes, new files, and test strategy\n");
            prompt.push_str("3. **Implementation phase**: Execute the plan methodically, one component at a time\n");
            prompt.push_str(
                "4. **Validation phase**: Run tests, verify correctness, check for regressions\n",
            );
            prompt
                .push_str("5. **Summary**: Provide a comprehensive report of all changes made\n\n");
        }
        ("deep_build", true) => {
            prompt.push_str("## Execution Strategy: Deep Build\n");
            prompt.push_str(
                "This is a complex task and the analysis is already done - the Plan above is it:\n",
            );
            prompt.push_str(
                "1. **Implementation phase**: Execute the plan methodically, one step at a time\n",
            );
            prompt.push_str(
                "2. **Validation phase**: Run tests, verify correctness, check for regressions\n",
            );
            prompt
                .push_str("3. **Summary**: Provide a comprehensive report of all changes made\n\n");
        }
        _ => {
            prompt.push_str("## Execution Strategy: Quick Task\n");
            prompt.push_str("Execute this task directly with minimal planning overhead.\n\n");
        }
    }

    if let Some(idea) = idea_context {
        // With a plan present the prose is demoted to what it actually is:
        // why the work was filed. Without one it keeps the heading it always
        // had, because that fallback is the only shape most items still have.
        if plan.is_some() {
            prompt.push_str("## Why This Was Filed (context, not instructions)\n");
        } else {
            prompt.push_str("## Background\n");
        }
        prompt.push_str(&idea);
        prompt.push('\n');
    }

    if let Some(goal) = goal_context {
        prompt.push_str("## Goal Context\n");
        prompt.push_str(&goal);
        prompt.push('\n');
    }

    // Placed BEFORE the codebase dump so it survives any downstream
    // truncation: a constraint the team already settled is the most
    // expensive thing to relearn by violating it.
    if let Some(memories) = memory_context {
        prompt.push_str("## What This Project Has Already Learned\n");
        prompt.push_str("Settled constraints and decisions from earlier triage and runs. Honour these - do NOT re-litigate or contradict them.\n");
        prompt.push_str(&memories);
        prompt.push('\n');
    }

    if let Some(codebase) = codebase_context {
        prompt.push_str("## Codebase Context\n");
        prompt.push_str(&codebase);
        prompt.push('\n');
    }

    prompt.push_str(TASK_PROMPT_CLOSING);

    prompt
}

/// The closing instruction every task prompt ends with. The lifecycle contract
/// is inserted just above it, so "When done" stays the worker's last line.
const TASK_PROMPT_CLOSING: &str =
    "\nWork in the project directory. Make all necessary code changes.\n\
When done, output a brief summary of what was accomplished.\n";

/// Insert the project's lifecycle contract (the Run Desk door, see
/// `crate::lifecycle::contract`) above [`TASK_PROMPT_CLOSING`]. An empty block
/// leaves the prompt byte-identical.
fn insert_lifecycle_contract(prompt: &str, block: &str) -> String {
    if block.trim().is_empty() {
        return prompt.to_string();
    }
    match prompt.strip_suffix(TASK_PROMPT_CLOSING) {
        Some(head) => format!("{head}\n{}\n{TASK_PROMPT_CLOSING}", block.trim_end()),
        None => format!("{}\n\n{}\n", prompt.trim_end(), block.trim_end()),
    }
}

// =============================================================================
// Terminal chokepoint
// =============================================================================

/// The per-path differences between the three task-execution arms. Everything
/// else about reaching a terminal state is identical and lives in
/// [`finalize_task`].
struct FinalizeOpts<'a> {
    /// `Some(project_name)` → also send a desktop notification. Only the
    /// single-task path does; batch and auto-run would spam one per task.
    notify_project: Option<&'a str>,
    /// Message attached to the `task_completed` goal signal.
    goal_success_message: &'a str,
    /// When true the success outcome memory quotes the produced line count
    /// (single-task path); otherwise it records a flat "Completed successfully.".
    outcome_quotes_line_count: bool,
}

/// THE single terminal chokepoint for a dev-task run.
///
/// Every path that can end a task — single execute, batch, auto-run — funnels
/// its result through here, so the terminal `update_task` write, the job-status
/// flip, the `TASK_EXEC_COMPLETE` emit, the outcome memory and the goal signal
/// happen exactly once and in one order. This used to be three hand-copied
/// blocks that had already drifted; anything that must happen when a task
/// finishes (completion write-back, verification arming, …) belongs HERE and
/// nowhere else.
///
/// Completion write-back to the SOURCE IDEA of a finished task (plan 1D).
///
/// **What a completed task means, in one place.** A task that finished means
/// the work exists in the repository, and the item that asked for it is done.
/// This closes it through [`repo::mark_idea_delivered`] — the same door the
/// headless worker's write-back uses
/// (`app_master_writeback::record_idea_outcome`) — so an item closed by an
/// in-app run and one closed by a worker are indistinguishable, because they
/// were closed by the same code.
///
/// It replaces arming `verify_state = 'pending'`, which this function did on
/// every success and **nothing in the tree ever cleared**: 519 rows carried it
/// on 2026-09-21 against 518 items that held a completed task and were still
/// `accepted`. `pending` ARMS a re-check; it is not a verdict, and leaving it
/// standing forever was the shape of a loop with no exit.
///
/// **KNOWN CONSEQUENCE, recorded rather than discovered later:** the findings
/// verification sweep's eligibility rule
/// (`src/features/plugins/dev-tools/sub_triage/findings/verify.ts:155`) is
/// `origin != null && dedup_key != null && status == 'accepted' && a linked
/// task completed`. An item this function moves to `delivered` no longer
/// satisfies the `status == 'accepted'` clause, so the sweep will stop
/// re-measuring it. That clause has to widen to `accepted | delivered` for the
/// B-side learning route to keep running — it is a frontend change outside this
/// module and is reported with the work that made it necessary.
///
/// Best-effort throughout: a task's terminal state must never depend on the
/// projections hanging off it.
/// `pub(crate)` for the same reason as [`record_task_outcome`] — see its note.
pub(crate) fn write_back_to_source_idea(pool: &crate::db::DbPool, task_id: &str, success: bool) {
    let task = match repo::get_task_by_id(pool, task_id) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(task_id, error = %e, "completion write-back: task unreadable");
            return;
        }
    };
    let Some(idea_id) = task.source_idea_id.as_deref() else {
        return;
    };
    let idea = match repo::get_idea_by_id(pool, idea_id) {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(task_id, idea_id, error = %e, "completion write-back: idea unreadable");
            return;
        }
    };

    if !success {
        return;
    }

    // A completed task means the work exists in the repository, and that is the
    // one event the backlog item's terminal status is FOR. Routing the in-app
    // path through the same door the worker write-back uses
    // (`app_master_writeback::record_idea_outcome`) is what stops the two
    // disagreeing about what a completed task means — and it is the only thing
    // that resolves the `verify_state = 'pending'` this function used to arm and
    // nothing in the tree ever cleared (519 rows carried it on 2026-09-21).
    //
    // An item already in a terminal status is left alone: a task completing
    // after a human rejected the item must not resurrect it as delivered.
    let terminal = personas_core::models::IdeaStatus::from_token(&idea.status)
        .is_some_and(|s| s.is_terminal());
    if terminal {
        return;
    }

    // `worktree_branch` is `autopilot/<slug>` — the branch a reviewer merges, so
    // it is the evidence this path has. There is no commit: the runner never
    // reads one back, which is exactly why `mark_idea_delivered` takes Options.
    if let Err(e) = repo::mark_idea_delivered(pool, &idea.id, task.worktree_branch.as_deref(), None)
    {
        tracing::warn!(task_id, idea_id, error = %e,
            "completion write-back: failed to close the backlog item");
    }
}

/// The finished task's lifecycle evidence row and, for a Solo practice, the
/// auto-land of its branch (`crate::lifecycle::land`). It runs git, so it goes
/// to the blocking pool; it is best-effort and never touches the task's status.
fn record_lifecycle(
    pool: &crate::db::DbPool,
    task_id: &str,
    succeeded: bool,
    output_lines: Option<i32>,
) {
    let pool = pool.clone();
    let task_id = task_id.to_string();
    // Detached on purpose (the task's status is already final); the panic
    // boundary turns a crash into a reported error instead of a silent gap.
    tauri::async_runtime::spawn_blocking(move || {
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::lifecycle::land::record_task(&pool, &task_id, succeeded, output_lines)
        }));
        match run {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(task_id = %task_id, error = %e, "lifecycle: task evidence not recorded")
            }
            Err(panic) => tracing::error!(
                task_id = %task_id,
                panic = %personas_core::utils::extract_panic_message(panic),
                "lifecycle: task evidence recording panicked"
            ),
        }
    });
}

/// Returns the final status (`"completed"` / `"failed"`).
fn finalize_task(
    app: &tauri::AppHandle,
    pool: &crate::db::DbPool,
    task_id: &str,
    result: Result<i32, AppError>,
    context_warnings: &[String],
    goal_id: Option<&str>,
    opts: FinalizeOpts<'_>,
) -> String {
    let completed_now = chrono::Utc::now().to_rfc3339();

    match result {
        Ok(line_count) => {
            let _ = repo::update_task(
                pool,
                task_id,
                None,
                None,
                Some("completed"),
                None,
                Some(100),
                Some(line_count),
                None,
                None,
                Some(Some(&completed_now)),
            );
            TASK_EXEC_JOBS.set_status(app, task_id, "completed", None);
            let _ = app.emit(
                event_name::TASK_EXEC_COMPLETE,
                json!({
                    "task_id": task_id,
                    "output_lines": line_count,
                    "context_warnings": context_warnings,
                }),
            );
            if let Some(project_name) = opts.notify_project {
                crate::notifications::send(
                    app,
                    "Task Complete",
                    &format!("{project_name}: task finished with {line_count} output lines."),
                );
            }

            // Learning loop: record what this run taught the project.
            let detail = if opts.outcome_quotes_line_count {
                format!("Produced {line_count} output lines.")
            } else {
                "Completed successfully.".to_string()
            };
            record_task_outcome(pool, task_id, true, &detail);
            write_back_to_source_idea(pool, task_id, true);
            record_lifecycle(pool, task_id, true, Some(line_count));

            if let Some(gid) = goal_id {
                let _ = repo::create_goal_signal(
                    pool,
                    gid,
                    "task_completed",
                    Some(task_id),
                    Some(10),
                    Some(opts.goal_success_message),
                );
                // A completed task that names a goal is progress on it: the
                // goal's percentage is derived from its linked tasks too, and
                // nothing else recomputes it when a task lands.
                if let Err(e) = repo::apply_resolved_goal_progress(pool, gid) {
                    tracing::warn!(task_id = %task_id, goal_id = %gid, error = %e,
                        "task executor: goal progress recompute failed");
                }
            }
            "completed".to_string()
        }
        Err(e) => {
            let msg = format!("{e}");
            let _ = repo::update_task(
                pool,
                task_id,
                None,
                None,
                Some("failed"),
                None,
                None,
                None,
                Some(Some(&msg)),
                None,
                Some(Some(&completed_now)),
            );
            TASK_EXEC_JOBS.set_status(app, task_id, "failed", Some(msg.clone()));
            TASK_EXEC_JOBS.emit_line(app, task_id, format!("[Error] {msg}"));
            if let Some(project_name) = opts.notify_project {
                crate::notifications::send(app, "Task Failed", &format!("{project_name}: {msg}"));
            }

            // Learning loop: a failure is the most instructive outcome.
            record_task_outcome(pool, task_id, false, &msg);
            write_back_to_source_idea(pool, task_id, false);
            record_lifecycle(pool, task_id, false, None);

            if let Some(gid) = goal_id {
                let _ = repo::create_goal_signal(
                    pool,
                    gid,
                    "task_failed",
                    Some(task_id),
                    None,
                    Some(&msg),
                );
            }
            "failed".to_string()
        }
    }
}

// =============================================================================
// Tauri commands
// =============================================================================

#[tauri::command]
pub async fn dev_tools_execute_task(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    task_id: String,
    // Optional model override for THIS run (e.g. skill adopt/share pins a
    // model). None keeps the dev-runner default (`DEV_TASK_CLASS`'s route).
    // Effort is always the class route's.
    model: Option<String>,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;
    start_task_execution(&state.db, &app, task_id, model)
}

/// The body of [`dev_tools_execute_task`] after its auth check: mark the task
/// running and spawn its execution through the fleet. Shared with the
/// lifecycle install (`crate::lifecycle::install`), which creates a task and
/// starts it exactly as the Run Desk does rather than keeping a second executor.
pub(crate) fn start_task_execution(
    db: &crate::db::DbPool,
    app: &tauri::AppHandle,
    task_id: String,
    model: Option<String>,
) -> Result<serde_json::Value, AppError> {
    let task = repo::get_task_by_id(db, &task_id)?;
    if owned_by_fleet_session(&task.status, task.session_id.as_deref()) {
        return Err(AppError::Validation(format!(
            "Task {task_id} is owned by fleet session {}; it is not started again",
            task.session_id.as_deref().unwrap_or("-")
        )));
    }
    let project_id = task
        .project_id
        .as_deref()
        .ok_or_else(|| AppError::Validation("Task has no project_id".into()))?;
    let project = repo::get_project_by_id(db, project_id)?;

    let ctx = gather_task_context(
        db,
        task.source_idea_id.as_deref(),
        task.goal_id.as_deref(),
        project_id,
    );
    let context_warnings = ctx.warnings;

    let prompt_text = build_task_prompt(
        &task.title,
        task.description.as_deref(),
        ctx.idea,
        ctx.plan,
        ctx.goal,
        ctx.codebase,
        ctx.memories,
        &task.depth,
    );

    // Mark task as running
    let now = chrono::Utc::now().to_rfc3339();
    let _ = repo::update_task(
        db,
        &task_id,
        None, // title
        None, // description
        Some("running"),
        None,             // session_id
        Some(0),          // progress_pct
        None,             // output_lines
        None,             // error
        Some(Some(&now)), // started_at
        None,             // completed_at
    );

    let cancel_token = CancellationToken::new();
    TASK_EXEC_JOBS.insert_running(task_id.clone(), cancel_token.clone(), TaskExecExtra)?;
    TASK_EXEC_JOBS.set_status(app, &task_id, "running", None);

    let app_handle = app.clone();
    let pool = db.clone();
    let task_id_for_spawn = task_id.clone();
    let token_for_task = cancel_token;
    let root_path = project.root_path.clone();
    let project_name = project.name.clone();
    let goal_id = task.goal_id.clone();
    let title = task.title.clone();
    let exec_model = model.unwrap_or_else(|| DEV_TASK_CLASS.route().model.to_string());

    let app_handle_for_panic = app_handle.clone();
    let pool_for_panic = pool.clone();
    let task_id_for_panic = task_id_for_spawn.clone();

    spawn_guarded(
        "dev-tools task execution",
        task_id_for_panic.clone(),
        async move {
            for w in &context_warnings {
                TASK_EXEC_JOBS.emit_line(&app_handle, &task_id_for_spawn, format!("[Warning] {w}"));
            }

            // A single execute is a batch of one: its own id is the run label.
            let result = run_task_execution(
                &app_handle,
                &task_id_for_spawn,
                &pool,
                &root_path,
                prompt_text,
                &exec_model,
                &title,
                &task_id_for_spawn,
                &token_for_task,
            )
            .await;

            finalize_task(
                &app_handle,
                &pool,
                &task_id_for_spawn,
                result,
                &context_warnings,
                goal_id.as_deref(),
                FinalizeOpts {
                    notify_project: Some(&project_name),
                    goal_success_message: "Task completed successfully",
                    outcome_quotes_line_count: true,
                },
            );
        },
        move |msg| async move {
            let completed_now = chrono::Utc::now().to_rfc3339();
            let _ = repo::update_task(
                &pool_for_panic,
                &task_id_for_panic,
                None,
                None,
                Some("failed"),
                None,
                None,
                None,
                Some(Some(&msg)),
                None,
                Some(Some(&completed_now)),
            );
            TASK_EXEC_JOBS.set_status(
                &app_handle_for_panic,
                &task_id_for_panic,
                "failed",
                Some(msg.clone()),
            );
            TASK_EXEC_JOBS.emit_line(
                &app_handle_for_panic,
                &task_id_for_panic,
                format!("[Error] {msg}"),
            );
        },
    );

    Ok(json!({ "task_id": task_id }))
}

/// One batch task's execution, guarded exactly as it has always been.
///
/// Extracted verbatim from the old inline loop body so that BOTH dispatch
/// shapes below run the same code: the same `spawn_guarded` panic arm, the
/// same `TASK_EXEC_JOBS` status/output stream, the same `finalize_task`. The
/// `JoinHandle` is returned so a lane strand can await it; the fan-out drops
/// it, which is exactly what the old loop did.
fn spawn_batch_task(
    app: &tauri::AppHandle,
    db: &crate::db::DbPool,
    batch_id: &str,
    tid: String,
) -> tokio::task::JoinHandle<()> {
    let batch_id = batch_id.to_string();
    let app_handle = app.clone();
    let pool = db.clone();
    let app_handle_for_panic = app_handle.clone();
    let pool_for_panic = pool.clone();
    let tid_for_panic = tid.clone();

    spawn_guarded(
        "dev-tools batch task execution",
        tid_for_panic.clone(),
        async move {
            // Read task to get project info
            let task = match repo::get_task_by_id(&pool, &tid) {
                Ok(t) => t,
                Err(e) => {
                    TASK_EXEC_JOBS.emit_line(
                        &app_handle,
                        &tid,
                        format!("[Error] Failed to read task: {e}"),
                    );
                    return;
                }
            };
            // A Start batch collects every queued id; a row a fleet session
            // owns (a hand-steered finding, a queued dispatch) is skipped.
            if owned_by_fleet_session(&task.status, task.session_id.as_deref()) {
                TASK_EXEC_JOBS.emit_line(
                    &app_handle,
                    &tid,
                    format!(
                        "[Skipped] Owned by fleet session {}; not started again",
                        task.session_id.as_deref().unwrap_or("-")
                    ),
                );
                return;
            }

            let project_id = match task.project_id.as_deref() {
                Some(pid) => pid.to_string(),
                None => {
                    TASK_EXEC_JOBS.emit_line(
                        &app_handle,
                        &tid,
                        "[Error] Task has no project_id".to_string(),
                    );
                    return;
                }
            };

            let project = match repo::get_project_by_id(&pool, &project_id) {
                Ok(p) => p,
                Err(e) => {
                    TASK_EXEC_JOBS.emit_line(
                        &app_handle,
                        &tid,
                        format!("[Error] Failed to read project: {e}"),
                    );
                    return;
                }
            };

            let ctx = gather_task_context(
                &pool,
                task.source_idea_id.as_deref(),
                task.goal_id.as_deref(),
                &project_id,
            );
            let context_warnings = ctx.warnings;

            let prompt_text = build_task_prompt(
                &task.title,
                task.description.as_deref(),
                ctx.idea,
                ctx.plan,
                ctx.goal,
                ctx.codebase,
                ctx.memories,
                &task.depth,
            );

            // Mark task as running
            let now = chrono::Utc::now().to_rfc3339();
            let _ = repo::update_task(
                &pool,
                &tid,
                None,
                None,
                Some("running"),
                None,
                Some(0),
                None,
                None,
                Some(Some(&now)),
                None,
            );

            let cancel_token = CancellationToken::new();
            if TASK_EXEC_JOBS
                .insert_running(tid.clone(), cancel_token.clone(), TaskExecExtra)
                .is_err()
            {
                return;
            }
            TASK_EXEC_JOBS.set_status(&app_handle, &tid, "running", None);

            for w in &context_warnings {
                TASK_EXEC_JOBS.emit_line(&app_handle, &tid, format!("[Warning] {w}"));
            }

            let result = run_task_execution(
                &app_handle,
                &tid,
                &pool,
                &project.root_path,
                prompt_text,
                DEV_TASK_CLASS.route().model,
                &task.title,
                &batch_id,
                &cancel_token,
            )
            .await;

            let goal_id = task.goal_id.clone();

            finalize_task(
                &app_handle,
                &pool,
                &tid,
                result,
                &context_warnings,
                goal_id.as_deref(),
                FinalizeOpts {
                    notify_project: None,
                    goal_success_message: "Task completed successfully",
                    outcome_quotes_line_count: false,
                },
            );
        },
        move |msg| async move {
            let completed_now = chrono::Utc::now().to_rfc3339();
            let _ = repo::update_task(
                &pool_for_panic,
                &tid_for_panic,
                None,
                None,
                Some("failed"),
                None,
                None,
                None,
                Some(Some(&msg)),
                None,
                Some(Some(&completed_now)),
            );
            TASK_EXEC_JOBS.set_status(
                &app_handle_for_panic,
                &tid_for_panic,
                "failed",
                Some(msg.clone()),
            );
            TASK_EXEC_JOBS.emit_line(
                &app_handle_for_panic,
                &tid_for_panic,
                format!("[Error] {msg}"),
            );
        },
    )
}

/// The lane width a batch may ask for. Mirrored by `MIN_PARALLEL` /
/// `MAX_PARALLEL` in
/// `src/features/agents/quick-answer/triage/deck/useAcceptedDispatch.ts`,
/// which is now the one TypeScript declaration of these two numbers and
/// cites these constants by name.
const MIN_BATCH_LANES: usize = 1;
const MAX_BATCH_LANES: usize = 8;

/// A batch's work, split into the strands that will run it.
///
/// Pure, so the rule it encodes is testable without a Tauri handle, a pool or
/// a fleet: the spawning below does nothing but walk what this returns.
struct BatchPlan {
    /// `columns[i]` is the ordered list strand `i` must run first.
    columns: Vec<std::collections::VecDeque<String>>,
    /// Everything nobody pinned, in the order the caller listed it. Each
    /// strand pulls from here once its own column is empty.
    pool: std::collections::VecDeque<String>,
}

/// Split `task_ids` across `width` strands, honouring `lanes` as pins.
///
/// The rules, all of which exist because the caller is a UI that can be a
/// version behind the backend:
///
/// * a column index at or beyond `width` wraps (`i % width`) rather than
///   being dropped, so shrinking the lane count never silently loses work;
/// * an id a column names that is not in `task_ids` is ignored, because it
///   is not this batch's to start;
/// * an id named by two columns belongs to the first, so a double-pin is a
///   resolved conflict rather than a task started twice;
/// * everything else goes to the shared pool, in the caller's order.
fn plan_batch_lanes(
    task_ids: Vec<String>,
    width: usize,
    lanes: Option<Vec<Vec<String>>>,
) -> BatchPlan {
    debug_assert!(width >= MIN_BATCH_LANES);
    let known: std::collections::HashSet<&str> = task_ids.iter().map(String::as_str).collect();
    let mut columns: Vec<std::collections::VecDeque<String>> =
        vec![std::collections::VecDeque::new(); width];
    let mut claimed: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (column, ids) in lanes.unwrap_or_default().into_iter().enumerate() {
        for tid in ids {
            if !known.contains(tid.as_str()) || claimed.contains(&tid) {
                continue;
            }
            claimed.insert(tid.clone());
            columns[column % width].push_back(tid);
        }
    }
    let pool = task_ids
        .into_iter()
        .filter(|tid| !claimed.contains(tid))
        .collect();
    BatchPlan { columns, pool }
}

/// Start a batch of tasks, either as a fan-out or down N lanes.
///
/// ## `max_parallel: None` — the fan-out (unchanged, and still the default)
///
/// Every task is admitted to the fleet at once and the fleet's global cap
/// (`fleet.max_parallel_sessions`) decides how many run now and how many wait
/// as `queued` sessions, visible in the fleet grid in rank order. That cap is
/// already a real worker pool: [`queue::admit`] promotes the next queued row
/// as each slot frees. A batch that names no width wants exactly this, and
/// gets it with no second gate in front of it.
///
/// ## `max_parallel: Some(n)` — N lanes
///
/// `n` strands (clamped to [`MIN_BATCH_LANES`]..=[`MAX_BATCH_LANES`], and
/// never more than there are tasks), each pulling its next task only once its
/// current one has finished. This IS a second bound, inside the fleet's: a
/// lane-held task has not been admitted to the fleet yet, so it is not a
/// queued fleet session. It is not invisible either - it is still a
/// `dev_tasks` row at its birth status `queued`, which is exactly what the
/// Run Desk's own queue lists (`dev_tools_tasks_page` with a status filter).
/// That is the trade a named width buys, and it is why `None` rather than a
/// number is the default: a caller that says nothing keeps the behaviour in
/// which every task is a fleet-visible session from the moment it starts.
///
/// `lanes` PINS tasks to strands: `lanes[i]` is the ordered list of task ids
/// strand `i` must run, in that order. A column beyond the clamped width
/// wraps onto `i % width`. Any id in `task_ids` that no column claims - and
/// any id a column names twice, or names without it being in `task_ids` -
/// goes into one shared pool every strand pulls from when its own column is
/// empty, so an unassigned task runs on whichever lane frees up first.
///
/// A task that FAILS does not wedge its strand: the per-task
/// [`spawn_guarded`] catches its panic and reports it, so the join always
/// resolves and the strand pulls the next one.
#[tauri::command]
pub async fn dev_tools_start_batch(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    task_ids: Vec<String>,
    max_parallel: Option<usize>,
    lanes: Option<Vec<Vec<String>>>,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;

    let batch_id = uuid::Uuid::new_v4().to_string();
    let started = task_ids.len();

    let width = match max_parallel {
        Some(n) => n.clamp(MIN_BATCH_LANES, MAX_BATCH_LANES).min(started),
        None => 0,
    };

    if width == 0 {
        for tid in task_ids {
            spawn_batch_task(&app, &state.db, &batch_id, tid);
        }
        return Ok(json!({ "batch_id": batch_id, "started": started, "lanes": 0 }));
    }

    let plan = plan_batch_lanes(task_ids, width, lanes);
    let shared = Arc::new(tokio::sync::Mutex::new(plan.pool));

    for (lane, mut column) in plan.columns.into_iter().enumerate() {
        let shared = shared.clone();
        let app_handle = app.clone();
        let pool = state.db.clone();
        let batch = batch_id.clone();
        spawn_guarded(
            "dev-tools batch lane",
            format!("{batch_id}#{lane}"),
            async move {
                loop {
                    let next = match column.pop_front() {
                        Some(tid) => Some(tid),
                        None => shared.lock().await.pop_front(),
                    };
                    let Some(tid) = next else { break };
                    // Joining a guarded task: the guard has already caught and
                    // reported any panic, so this never resolves to an error
                    // and the strand always gets to pull the next task.
                    let _ = spawn_batch_task(&app_handle, &pool, &batch, tid).await;
                }
            },
            move |msg| async move {
                tracing::error!(lane, panic = %msg, "dev-tools batch lane died");
            },
        );
    }

    Ok(json!({ "batch_id": batch_id, "started": started, "lanes": width }))
}

#[tauri::command]
pub async fn dev_tools_cancel_task_execution(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    task_id: String,
) -> Result<bool, AppError> {
    require_auth(&state).await?;

    if let Some(token) = TASK_EXEC_JOBS.get_cancel_token(&task_id)? {
        token.cancel();
        TASK_EXEC_JOBS.set_status(&app, &task_id, "cancelled", None);
        let now = chrono::Utc::now().to_rfc3339();
        let _ = repo::update_task(
            &state.db,
            &task_id,
            None,
            None,
            Some("cancelled"),
            None,
            None,
            None,
            Some(Some("Cancelled by user")),
            None,
            Some(Some(&now)),
        );
        Ok(true)
    } else {
        Ok(false)
    }
}

// =============================================================================
// Hand-steered fleet tasks (the findings loop's `signal_dispatch_fleet` arm)
// =============================================================================

/// A task row a fleet session already owns: bound to a session and not yet
/// settled. A `queued` bound row belongs to a session waiting in the fleet
/// queue (its promotion flips the row `running`; a cancel unbinds it), a
/// `running` bound row to a live worker. The runner must never start either:
/// that ran the same work twice, in the same repo, beside the session that
/// owns it.
pub(crate) fn owned_by_fleet_session(status: &str, session_id: Option<&str>) -> bool {
    session_id.is_some_and(|s| !s.is_empty()) && matches!(status, "queued" | "running")
}

/// A fleet session that ended the way a finished piece of work ends: a
/// one-shot worker parked `Finished`, or a process that exited 0 (the
/// operator's `/exit`). A kill, a crash, a non-zero code or a session gone
/// from the registry is not clean.
fn ended_cleanly(outcome: Option<&(FleetSessionState, Option<i32>, Option<String>)>) -> bool {
    matches!(
        outcome,
        Some((FleetSessionState::Finished, _, _)) | Some((FleetSessionState::Exited, Some(0), _))
    )
}

/// Whether the follower of a hand-steered session should complete its task:
/// the session ended cleanly AND the row is still the one it bound (still
/// unsettled, still naming this session). A row the worker wrote back, the
/// orphaned-task sweep released, or the operator settled by hand is not
/// overwritten.
fn should_complete_hand_steered(
    outcome: Option<&(FleetSessionState, Option<i32>, Option<String>)>,
    task_status: &str,
    task_session_id: Option<&str>,
    session_id: &str,
) -> bool {
    // `queued` too: a row bound while its session waited in the queue and
    // whose promotion flip was missed still belongs to that session, and a
    // clean end means the session ran. (A queue cancel unbinds the row, so a
    // cancelled session never matches here.)
    ended_cleanly(outcome)
        && owned_by_fleet_session(task_status, task_session_id)
        && task_session_id == Some(session_id)
}

/// Link an operator-steered fleet session to a new task row for its finding.
///
/// The findings loop's "I want to control it" arm opens an interactive
/// session and needs the finding-to-task link that verification reads. It
/// used to create the row and throw the session id away: the row sat
/// `queued`, the next Start batch ran the same work autonomously beside the
/// operator, and a row nobody ever completed meant the finding could never
/// be verified. Now the row carries the session id from the start, the same
/// way the dispatch-queue arm binds its rows (`drive_fleet_wave`): `running`
/// with `started_at` when the session already started, `queued` and bound
/// when it waits in the fleet queue (the queue's promotion flips it). A
/// follower completes the row through [`finalize_task`] when the session
/// ends cleanly; any other end is left to the orphaned-task sweep, which
/// releases a `running` row whose worker is gone.
pub(crate) fn link_hand_steered_task(
    db: &crate::db::DbPool,
    app: &tauri::AppHandle,
    session_id: &str,
    title: &str,
    project_id: Option<&str>,
    description: Option<&str>,
    source_idea_id: Option<&str>,
) -> Result<crate::db::models::DevTask, AppError> {
    if is_terminal(registry().session_state(session_id)) {
        return Err(AppError::Validation(format!(
            "fleet session {session_id} has already ended; no task was linked"
        )));
    }
    let task = crate::commands::infrastructure::dev_tools::create_task_core(
        db,
        project_id,
        title,
        description,
        source_idea_id,
        None,
        Some("queued"),
        None,
    )?;
    let now = chrono::Utc::now().to_rfc3339();
    let started_now = !matches!(
        registry().session_state(session_id),
        Some(FleetSessionState::Queued)
    );
    let mut task = repo::update_task(
        db,
        &task.id,
        None,
        None,
        started_now.then_some("running"),
        Some(Some(session_id)),
        None,
        None,
        None,
        started_now.then_some(Some(now.as_str())),
        None,
    )?;
    // The queue may have promoted the session between the read above and the
    // bind: its promotion hook found no bound row then, so flip it here. Only
    // a `queued` row bound to this session moves, so this is idempotent.
    if !started_now
        && !matches!(
            registry().session_state(session_id),
            Some(FleetSessionState::Queued)
        )
        && repo::mark_tasks_running_for_session(db, session_id, &now)? > 0
    {
        task = repo::get_task_by_id(db, &task.id)?;
    }

    let app_handle = app.clone();
    let pool = db.clone();
    let task_id = task.id.clone();
    let sid = session_id.to_string();
    spawn_guarded(
        "dev-tools hand-steered fleet task",
        task_id.clone(),
        async move {
            wait::wait_until_state(&sid, is_terminal, None).await;
            let outcome = registry().session_outcome(&sid);
            let row = match repo::get_task_by_id(&pool, &task_id) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(task_id = %task_id, error = %e,
                        "hand-steered fleet task: row unreadable at session end");
                    return;
                }
            };
            if !should_complete_hand_steered(
                outcome.as_ref(),
                &row.status,
                row.session_id.as_deref(),
                &sid,
            ) {
                tracing::debug!(task_id = %task_id, session_id = %sid, status = %row.status,
                    "hand-steered fleet task: not completed here (unclean end or already settled)");
                return;
            }
            finalize_task(
                &app_handle,
                &pool,
                &task_id,
                Ok(row.output_lines),
                &[],
                row.goal_id.as_deref(),
                FinalizeOpts {
                    notify_project: None,
                    goal_success_message: "Hand-steered fleet session ended cleanly",
                    outcome_quotes_line_count: false,
                },
            );
        },
        move |msg| async move {
            tracing::error!(panic = %msg, "hand-steered fleet task follower died");
        },
    );
    Ok(task)
}

/// Link a hand-steered fleet session to a new task row for a finding. See
/// [`link_hand_steered_task`].
#[tauri::command]
pub async fn dev_tools_link_fleet_task(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    session_id: String,
    title: String,
    project_id: Option<String>,
    description: Option<String>,
    source_idea_id: Option<String>,
) -> Result<crate::db::models::DevTask, AppError> {
    require_auth(&state).await?;
    link_hand_steered_task(
        &state.db,
        &app,
        &session_id,
        &title,
        project_id.as_deref(),
        description.as_deref(),
        source_idea_id.as_deref(),
    )
}

// =============================================================================
// Core task execution logic
// =============================================================================

/// Call class of a dev-runner task: a tool-using task that acts on the
/// project's tree. Model and effort come from the class table
/// (`personas_core::model_class`). A per-run MODEL override (e.g. skill
/// adopt/share) is threaded from `dev_tools_execute_task`; every other caller
/// uses the route's model. The effort is always the route's.
const DEV_TASK_CLASS: personas_core::model_class::CallClass =
    personas_core::model_class::CallClass::AgentTask;

// =============================================================================
// Where a runner task executes (Grand Simulation G12)
// =============================================================================

/// The directory one runner task runs in, and what the task row records about
/// it.
///
/// Until G12 this was unconditionally `dev_projects.root_path` — the operator's
/// **live checkout**. A backlog wave dispatched through
/// [`dev_tools_start_auto_run`] therefore edited the tree its operator was
/// working in, while they were working in it. The fleet arm had already solved
/// exactly this (bench sweep #23, see
/// [`personas_engine::unattended_worktree`]); the runner arm had none of it.
struct TaskWorkspace {
    /// The CLI's `cwd`. The isolated worktree, or `root_path` on the fallback.
    /// The headless transcript is filed under a path derived from this cwd, so
    /// pointing it here moves the transcript with the work.
    exec_dir: std::path::PathBuf,
    /// `autopilot/<slug>` — `None` ⟺ the run was not isolated.
    branch: Option<String>,
    /// Why isolation was refused — `None` ⟺ it was not.
    fallback_reason: Option<String>,
}

impl TaskWorkspace {
    /// The shared checkout, with the reason we could not do better. **Never
    /// silent**: the caller logs it, emits it to the live panel, and writes it
    /// to the task row.
    fn fallback(root_path: &str, reason: String) -> Self {
        Self {
            exec_dir: std::path::PathBuf::from(root_path),
            branch: None,
            fallback_reason: Some(reason),
        }
    }
}

/// Resolve — and if necessary create — the isolated git worktree this task
/// executes in.
///
/// Reuses [`personas_engine::unattended_worktree::prepare_authoring_worktree`],
/// the helper the fleet arm already authors through, rather than growing a
/// second one: the branch namespace, the free-slot rule, the dependency borrow
/// and the "a non-repository is refused, not dispatched into" refusal are all
/// one implementation for both arms.
///
/// **Reuse before creation.** A task that already recorded a worktree whose
/// directory is still there runs in it again, so a retry lands on top of its own
/// earlier attempt instead of forking a second branch for the same work. A
/// recorded worktree the operator has since removed falls through to creation.
///
/// **The fallback is a fallback, not a refusal.** The fleet arm refuses to
/// dispatch at all when it cannot get a worktree, because an overnight worker
/// has nobody watching. The runner arm is reached from the Run Desk with a
/// person present, and a project that is not a git repository at all is a
/// legitimate thing to run a task in — so it runs in the root, and says so
/// three times over (log, live panel, task row).
/// `worktrees_root` is passed in rather than resolved here so the decision is
/// reachable from a test: the only reason this function would otherwise need a
/// `tauri::AppHandle` is
/// [`super::dev_tools::authoring_worktrees_root`], and an `AppHandle` is not
/// something a unit test can produce. The caller resolves it and hands over
/// either the root or the reason there is none.
async fn resolve_task_workspace(
    pool: &crate::db::DbPool,
    task_id: &str,
    root_path: &str,
    worktrees_root: Result<std::path::PathBuf, String>,
) -> TaskWorkspace {
    let task = match repo::get_task_by_id(pool, task_id) {
        Ok(t) => t,
        Err(e) => {
            return TaskWorkspace::fallback(root_path, format!("task row unreadable: {e}"));
        }
    };

    // Reuse: the same task, running again, in the place it ran before.
    if let (Some(path), Some(branch)) = (
        task.worktree_path
            .as_deref()
            .filter(|p| !p.trim().is_empty()),
        task.worktree_branch
            .as_deref()
            .filter(|b| !b.trim().is_empty()),
    ) {
        let dir = std::path::PathBuf::from(path);
        // A linked worktree carries a `.git` FILE pointing at the common dir;
        // a directory that merely survived is not a worktree.
        if dir.join(".git").exists() {
            return TaskWorkspace {
                exec_dir: dir,
                branch: Some(branch.to_string()),
                fallback_reason: None,
            };
        }
    }

    let Some(project_id) = task.project_id.as_deref().filter(|p| !p.trim().is_empty()) else {
        return TaskWorkspace::fallback(
            root_path,
            "task carries no project, so there is no worktree root to author under".to_string(),
        );
    };

    let worktrees_root = match worktrees_root {
        Ok(r) => r,
        Err(e) => return TaskWorkspace::fallback(root_path, e),
    };
    let main_branch = repo::get_project_by_id(pool, project_id)
        .ok()
        .and_then(|p| p.main_branch);

    match personas_engine::unattended_worktree::prepare_authoring_worktree(
        std::path::Path::new(root_path),
        &worktrees_root,
        project_id,
        &task.title,
        main_branch.as_deref(),
    )
    .await
    {
        Ok(wt) => TaskWorkspace {
            exec_dir: wt.path,
            branch: Some(wt.branch),
            fallback_reason: None,
        },
        Err(e) => TaskWorkspace::fallback(root_path, e),
    }
}

/// The dispatch a Dev-runner task becomes: ONE headless fleet session named
/// after the task, origin `dev_runner`, under the batch's `dev-runner:<batch>`
/// run label (which is what makes it a one-shot worker — its process is
/// freed the moment its single turn ends, as the runner's own child used to
/// exit by itself). The model rides as `--model`. Pure over its inputs so a
/// batch can be checked without an app.
fn dev_runner_request(
    exec_dir: &std::path::Path,
    title: &str,
    prompt_text: String,
    model: &str,
    batch_id: &str,
) -> DispatchRequest {
    let extra: Vec<String> = vec![
        "--model".to_string(),
        model.to_string(),
        "--effort".to_string(),
        DEV_TASK_CLASS.route().effort.to_string(),
    ];
    DispatchRequest {
        cwd: exec_dir.to_string_lossy().into_owned(),
        name: Some(title.trim().to_string()).filter(|s| !s.is_empty()),
        title: None,
        args: queue::headless_args(&prompt_text, extra),
        mode: FleetSessionMode::Headless,
        run_label: Some(personas_engine::unattended::dev_runner_run_label(batch_id)),
        origin: DispatchOrigin::DevRunner,
        persona_id: None,
        goal_id: None,
        cycle_index: None,
        not_before_ms: None,
        profile: None,
    }
}

/// How long a started task may run before the runner ends it — the same ten
/// minutes the runner's own child got. Counted from the moment the session
/// STARTS: time spent waiting in the fleet queue is not the task's.
const TASK_RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
/// Stderr lines kept for the non-zero-exit report.
const STDERR_TAIL_CAP: usize = 200;

/// What following an admitted session to its end produced.
struct Followed {
    output_lines: i32,
    stderr_tail: Vec<String>,
    state: FleetSessionState,
    exit_code: Option<i32>,
    state_reason: Option<String>,
}

/// A task's terminal state as the runner reads it. `Finished` is what a
/// one-shot worker parks in after its `result` event (declared or not);
/// `Exited` is the process dying first (crash, kill, clean exit of a resumed
/// conversation). A session gone from the registry is terminal too.
fn is_terminal(state: Option<FleetSessionState>) -> bool {
    match state {
        None => true,
        Some(s) => matches!(s, FleetSessionState::Exited | FleetSessionState::Finished),
    }
}

/// One cooked display line from the headless lane, into the runner's stream.
///
/// The headless reader renders a stream-json event to plain text: `● <tool>`
/// for a tool call, `— turn complete (…)` for the result, `! <line>` for
/// stderr, `· session started (<model>)` for init, and the assistant's own
/// prose verbatim — which is where the `[Progress] {…}` markers the task
/// prompt asks for arrive, one per line.
fn note_fleet_line(
    app: &tauri::AppHandle,
    task_id: &str,
    pool: &crate::db::DbPool,
    line: &str,
    output_lines: &mut i32,
    stderr_tail: &mut std::collections::VecDeque<String>,
) {
    if let Some(err) = line.strip_prefix("! ") {
        if stderr_tail.len() >= STDERR_TAIL_CAP {
            stderr_tail.pop_front();
        }
        stderr_tail.push_back(err.to_string());
        TASK_EXEC_JOBS.record_line(task_id, line.to_string());
        return;
    }
    if let Some(tool) = line.strip_prefix("● ") {
        TASK_EXEC_JOBS.emit_line(app, task_id, format!("[Tool] {tool}"));
        *output_lines += 1;
        return;
    }
    if line.starts_with("— turn complete") {
        TASK_EXEC_JOBS.emit_line(app, task_id, "[Milestone] Task complete.");
        return;
    }
    if line.starts_with("· session started") {
        return;
    }

    *output_lines += 1;
    // Verbose model prose → bounded ring only; the [Progress]/[Milestone]
    // markers parsed below carry the high-level state to the live panel.
    TASK_EXEC_JOBS.record_line(task_id, line.to_string());

    // Parse structured [Progress] markers for milestone tracking.
    // Format: [Progress] {"milestone": "implementing", "detail": "..."}
    if let Some(json_str) = line.strip_prefix("[Progress]").map(|s| s.trim()) {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(json_str) {
            if let Some(milestone) = parsed.get("milestone").and_then(|v| v.as_str()) {
                let pct = match milestone {
                    "analyzing" => 10,
                    "planning" => 25,
                    "implementing" => 55,
                    "testing" => 80,
                    "committing" => 95,
                    "done" => 100,
                    _ => 0,
                };
                if pct > 0 {
                    let _ = repo::update_task(
                        pool,
                        task_id,
                        None,
                        None,
                        None,
                        None,
                        Some(pct),
                        Some(*output_lines),
                        None,
                        None,
                        None,
                    );
                }
            }
        }
    }

    // Fallback: estimate progress from output volume (every 10 lines)
    if *output_lines % 10 == 0 {
        // Only update if we haven't received a structured milestone
        let current = repo::get_task_by_id(pool, task_id)
            .map(|t| t.progress_pct)
            .unwrap_or(0);
        let estimated = (*output_lines).min(90);
        if estimated > current {
            let _ = repo::update_task(
                pool,
                task_id,
                None,
                None,
                None,
                None,
                Some(estimated),
                Some(*output_lines),
                None,
                None,
                None,
            );
        }
    }
}

/// Follow a STARTED fleet session to its terminal state, forwarding its
/// display lines into the task's stream. Event-driven: the session's output
/// ring and the fleet's state generation are the wakes, with a bounded
/// re-check. Ends the session itself on the run timeout or a cancel — the
/// runner used to own the child and kill it in both cases; through the fleet
/// it asks the session's own kill handle (`close_pty_handles`) instead.
async fn follow_fleet_session(
    app: &tauri::AppHandle,
    task_id: &str,
    pool: &crate::db::DbPool,
    session_id: &str,
    cancel: &CancellationToken,
) -> Result<Followed, AppError> {
    let Some((ring, _, _)) = registry().wait_handle(session_id) else {
        return Err(AppError::Internal(
            "fleet session vanished before its output could be read".into(),
        ));
    };
    let mut ring_rx = {
        let r = ring.lock().unwrap_or_else(|e| e.into_inner());
        r.subscribe()
    };
    let mut ring_closed = false;
    let mut state_rx = wait::state_changes();
    let mut cursor: u64 = 0;
    let mut pending = String::new();
    let mut output_lines = 0i32;
    let mut stderr_tail: std::collections::VecDeque<String> =
        std::collections::VecDeque::with_capacity(STDERR_TAIL_CAP);
    let deadline = tokio::time::Instant::now() + TASK_RUN_TIMEOUT;

    loop {
        ring_rx.borrow_and_update();
        state_rx.borrow_and_update();
        let (chunk, next) = {
            let r = ring.lock().unwrap_or_else(|e| e.into_inner());
            r.read_since(cursor)
        };
        cursor = next;
        pending.push_str(&chunk);
        while let Some(pos) = pending.find('\n') {
            let line = pending[..pos].trim_end_matches('\r').trim().to_string();
            pending.drain(..=pos);
            if !line.is_empty() {
                note_fleet_line(
                    app,
                    task_id,
                    pool,
                    &line,
                    &mut output_lines,
                    &mut stderr_tail,
                );
            }
        }

        let outcome = registry().session_outcome(session_id);
        if is_terminal(outcome.as_ref().map(|(s, _, _)| *s)) {
            let rest = pending.trim().to_string();
            if !rest.is_empty() {
                note_fleet_line(
                    app,
                    task_id,
                    pool,
                    &rest,
                    &mut output_lines,
                    &mut stderr_tail,
                );
            }
            let (state, exit_code, state_reason) =
                outcome.unwrap_or((FleetSessionState::Exited, None, None));
            return Ok(Followed {
                output_lines,
                stderr_tail: stderr_tail.into_iter().collect(),
                state,
                exit_code,
                state_reason,
            });
        }

        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = registry().close_pty_handles(session_id);
                return Err(AppError::Internal("Task execution cancelled by user".into()));
            }
            changed = ring_rx.changed(), if !ring_closed => {
                if changed.is_err() {
                    ring_closed = true;
                }
            }
            _ = state_rx.changed() => {}
            // Bounded re-check, not the primary wake.
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            _ = tokio::time::sleep_until(deadline) => {
                // A hung session is ended FIRST, through its own kill handle,
                // the way the runner used to kill its own hung child.
                let _ = registry().close_pty_handles(session_id);
                return Err(AppError::Internal(
                    "Task execution timed out after 10 minutes".into(),
                ));
            }
        }
    }
}

/// Run one task: admit it to the fleet, wait for the queue, follow the
/// session to its end. This is the one place all three arms (single execute,
/// batch, auto-run) funnel through, so it is the one place the decision is
/// made — the same reason `finalize_task` is the one terminal chokepoint.
///
/// `cancel` is handled HERE (not by the caller's `select!`): a cancelled task
/// whose session is still queued is removed from the queue, and one whose
/// session runs has that session ended — dropping the future alone would
/// leave a fleet session running with nobody following it.
///
/// Returns the output line count on success, as before. Parity note: the
/// runner never turned a non-zero CLI exit into `Err` — it surfaced the stderr
/// tail and returned `Ok` — and that stands; `Err` is spawn refusal, timeout,
/// cancel, or a session that could not start.
#[allow(clippy::too_many_arguments)]
async fn run_task_execution(
    app: &tauri::AppHandle,
    task_id: &str,
    pool: &crate::db::DbPool,
    root_path: &str,
    prompt_text: String,
    model: &str,
    title: &str,
    batch_id: &str,
    cancel: &CancellationToken,
) -> Result<i32, AppError> {
    TASK_EXEC_JOBS.emit_line(app, task_id, "[Milestone] Starting task execution...");

    // G12: every runner task authors in an isolated worktree of the project's
    // repository, never in the operator's live checkout.
    let workspace = resolve_task_workspace(
        pool,
        task_id,
        root_path,
        super::dev_tools::authoring_worktrees_root(app),
    )
    .await;
    match (&workspace.branch, &workspace.fallback_reason) {
        (Some(branch), _) => {
            TASK_EXEC_JOBS.emit_line(
                app,
                task_id,
                format!(
                    "[Milestone] Authoring in isolated worktree {} (branch {branch})",
                    workspace.exec_dir.display()
                ),
            );
        }
        (None, Some(reason)) => {
            tracing::warn!(
                task_id,
                root_path,
                reason = %reason,
                "task executor: no isolated worktree — running in the project root"
            );
            TASK_EXEC_JOBS.emit_line(
                app,
                task_id,
                format!(
                    "[Warning] Not isolated: running in the project root {root_path} — {reason}"
                ),
            );
        }
        (None, None) => {}
    }
    if let Err(e) = repo::record_task_worktree(
        pool,
        task_id,
        &workspace.exec_dir.to_string_lossy(),
        workspace.branch.as_deref(),
        workspace.fallback_reason.as_deref(),
    ) {
        // Bookkeeping must never abort a run, but without it the operator has
        // no way to find the branch this task authored.
        tracing::warn!(task_id, error = %e, "task executor: could not record the run's worktree");
    }

    // Lifecycle contract, Run Desk door. Rendered here rather than in
    // `build_task_prompt` because the branch it names exists only now. A run
    // that could not be isolated has nothing the app can land, so it gets the
    // fleet-row form (no Land line) instead of a Land rule that would not hold.
    let block = {
        let pool = pool.clone();
        let tid = task_id.to_string();
        let branch = workspace.branch.clone();
        let rendering = tokio::task::spawn_blocking(move || {
            let project_id = repo::get_task_by_id(&pool, &tid).ok()?.project_id?;
            Some(match branch {
                Some(b) => crate::lifecycle::contract::run_desk_contract(&pool, &project_id, &b),
                None => crate::lifecycle::contract_for_project(
                    &pool,
                    &project_id,
                    crate::lifecycle::ContractContext::FleetRow,
                ),
            })
        });
        match rendering.await {
            Ok(block) => block.unwrap_or_default(),
            Err(e) => {
                // A missing contract never blocks the run; a panic is reported.
                tracing::warn!(task_id, panicked = e.is_panic(), error = %e,
                    "task executor: lifecycle contract not rendered");
                String::new()
            }
        }
    };
    let prompt_text = insert_lifecycle_contract(&prompt_text, &block);

    let exec_dir = workspace.exec_dir;
    let request = dev_runner_request(&exec_dir, title, prompt_text, model, batch_id);
    let admission = queue::admit(app, request).await?;
    let session_id = admission.session_id.clone();
    // Bind the task row to its fleet session so the Run Desk can find it.
    let _ = repo::update_task(
        pool,
        task_id,
        None,
        None,
        None,
        Some(Some(session_id.as_str())),
        None,
        None,
        None,
        None,
        None,
    );
    let id8 = &session_id[..session_id.len().min(8)];
    match admission.rank {
        Some(rank) => TASK_EXEC_JOBS.emit_line(
            app,
            task_id,
            format!(
                "[Milestone] Queued in the fleet as session {id8} at position {rank} \
                 ({} of {} slots live) — starts when a slot frees",
                admission.running, admission.cap
            ),
        ),
        None => TASK_EXEC_JOBS.emit_line(
            app,
            task_id,
            format!("[Milestone] Admitted to the fleet as session {id8}"),
        ),
    }

    // Wait for the queue — as long as it takes; only a cancel cuts it short.
    tokio::select! {
        _ = cancel.cancelled() => {
            if let Err(e) = queue::cancel_dispatch(app, &session_id) {
                // Not queued any more (it just started): end it instead.
                tracing::debug!(task_id, error = %e, "task executor: cancel after promotion");
                let _ = registry().close_pty_handles(&session_id);
            }
            return Err(AppError::Internal("Task execution cancelled by user".into()));
        }
        _ = wait::wait_until_state(
            &session_id,
            |s| !matches!(s, Some(FleetSessionState::Queued)),
            None,
        ) => {}
    }
    if is_terminal(registry().session_state(&session_id)) {
        let reason = registry()
            .session_outcome(&session_id)
            .and_then(|(_, _, r)| r)
            .unwrap_or_else(|| "session ended before it started".into());
        return Err(AppError::ProcessSpawn(format!(
            "fleet session {id8} could not start: {reason}"
        )));
    }
    TASK_EXEC_JOBS.emit_line(app, task_id, "[Milestone] Claude CLI started. Executing...");

    let followed = follow_fleet_session(app, task_id, pool, &session_id, cancel).await?;
    let Followed {
        output_lines,
        stderr_tail,
        state,
        exit_code,
        state_reason,
    } = followed;

    // Surface up to the last 10 stderr lines when the process died non-zero.
    // Without this, a `--worktree` collision (or any other CLI-side error)
    // surfaces only as `[Complete] Task finished with 0 output lines`.
    let died_badly =
        matches!(state, FleetSessionState::Exited) && exit_code.map(|c| c != 0).unwrap_or(true);
    if died_badly {
        let tail: Vec<String> = stderr_tail.iter().rev().take(10).rev().cloned().collect();
        TASK_EXEC_JOBS.emit_line(
            app,
            task_id,
            format!(
                "[Error] Claude CLI exited with code {} ({}).{}",
                exit_code.unwrap_or(-1),
                state_reason.as_deref().unwrap_or("no reason recorded"),
                if tail.is_empty() {
                    String::new()
                } else {
                    format!(" Last stderr:\n{}", tail.join("\n"))
                }
            ),
        );
    }

    TASK_EXEC_JOBS.emit_line(
        app,
        task_id,
        format!("[Complete] Task finished with {output_lines} output lines"),
    );

    Ok(output_lines)
}

// =============================================================================
// Auto-run scheduler — drains a project's pending backlog respecting
// goal-DAG dependencies. See AUTO_RUN_DESIGN.md alongside this file.
// =============================================================================

#[derive(serde::Serialize, Clone)]
struct AutoRunCompletePayload {
    run_id: String,
    completed: u32,
    failed: u32,
    skipped: u32,
    iterations: u32,
    snapshot_size: u32,
    termination_reason: String,
}

/// Run one queued task to completion as part of an auto-run wave.
/// Mirrors `dev_tools_start_batch`'s per-task body but is called by the
/// scheduler from a `JoinSet`. Returns the final task status string.
async fn run_one_task_for_auto(
    app: tauri::AppHandle,
    pool: crate::db::DbPool,
    task_id: String,
    run_id: String,
) -> String {
    let task = match repo::get_task_by_id(&pool, &task_id) {
        Ok(t) => t,
        Err(e) => {
            TASK_EXEC_JOBS.emit_line(&app, &task_id, format!("[Error] Failed to read task: {e}"));
            return "failed".to_string();
        }
    };

    let project_id = match task.project_id.as_deref() {
        Some(pid) => pid.to_string(),
        None => {
            TASK_EXEC_JOBS.emit_line(&app, &task_id, "[Error] Task has no project_id".to_string());
            return "failed".to_string();
        }
    };

    let project = match repo::get_project_by_id(&pool, &project_id) {
        Ok(p) => p,
        Err(e) => {
            TASK_EXEC_JOBS.emit_line(
                &app,
                &task_id,
                format!("[Error] Failed to read project: {e}"),
            );
            return "failed".to_string();
        }
    };

    let ctx = gather_task_context(
        &pool,
        task.source_idea_id.as_deref(),
        task.goal_id.as_deref(),
        &project_id,
    );
    let context_warnings = ctx.warnings;

    let prompt_text = build_task_prompt(
        &task.title,
        task.description.as_deref(),
        ctx.idea,
        ctx.plan,
        ctx.goal,
        ctx.codebase,
        ctx.memories,
        &task.depth,
    );

    let now = chrono::Utc::now().to_rfc3339();
    let _ = repo::update_task(
        &pool,
        &task_id,
        None,
        None,
        Some("running"),
        None,
        Some(0),
        None,
        None,
        Some(Some(&now)),
        None,
    );

    let cancel_token = CancellationToken::new();
    if TASK_EXEC_JOBS
        .insert_running(task_id.clone(), cancel_token.clone(), TaskExecExtra)
        .is_err()
    {
        return "failed".to_string();
    }
    TASK_EXEC_JOBS.set_status(&app, &task_id, "running", None);

    for w in &context_warnings {
        TASK_EXEC_JOBS.emit_line(&app, &task_id, format!("[Warning] {w}"));
    }

    let result = run_task_execution(
        &app,
        &task_id,
        &pool,
        &project.root_path,
        prompt_text,
        DEV_TASK_CLASS.route().model,
        &task.title,
        &run_id,
        &cancel_token,
    )
    .await;

    let goal_id = task.goal_id.clone();
    finalize_task(
        &app,
        &pool,
        &task_id,
        result,
        &context_warnings,
        goal_id.as_deref(),
        FinalizeOpts {
            notify_project: None,
            goal_success_message: "Task completed (auto-run)",
            outcome_quotes_line_count: false,
        },
    )
}

#[tauri::command]
pub async fn dev_tools_start_auto_run(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    project_id: String,
    max_parallel: Option<usize>,
    max_iterations: Option<u32>,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;

    // A wave is every task that is READY (its goal-DAG dependencies done);
    // how many of them run at once is the fleet queue's decision, not this
    // scheduler's. `max_parallel` stays on the wire and is ignored.
    let _ = max_parallel;
    let max_iterations = max_iterations.unwrap_or(50).clamp(1, 200);

    // Take a snapshot of queued task IDs that exist at start. Tasks created
    // during the run are NOT picked up — see AUTO_RUN_DESIGN.md non-goals.
    let snapshot_ids: std::collections::HashSet<String> =
        repo::list_tasks(&state.db, Some(&project_id), Some("queued"))?
            .into_iter()
            // A queued row a fleet session owns is that session's work.
            .filter(|t| !owned_by_fleet_session(&t.status, t.session_id.as_deref()))
            .map(|t| t.id)
            .collect();
    let snapshot_size = snapshot_ids.len();

    let run_id = uuid::Uuid::new_v4().to_string();
    let cancel_token = CancellationToken::new();
    AUTO_RUN_JOBS.insert_running(run_id.clone(), cancel_token.clone(), AutoRunExtra)?;
    AUTO_RUN_JOBS.set_status(&app, &run_id, "running", None);

    // Durable ledger row. Best-effort: bookkeeping must never abort the run,
    // but without it a restart mid-wave leaves no trace the wave existed.
    if let Err(e) = repo::start_auto_run(&state.db, &run_id, &project_id, snapshot_size as u32) {
        tracing::warn!(run_id = %run_id, error = %e, "auto-run: failed to record start row");
    }

    // The run's workspace, resolved once: it cannot change mid-run, and the
    // checkpoint at every wave boundary needs it. `None` is a recorded gap, not
    // a refusal to run -- a project without a readable root_path still executes.
    let workspace_root = repo::get_project_by_id(&state.db, &project_id)
        .ok()
        .map(|p| p.root_path)
        .filter(|r| !r.trim().is_empty());

    let app_handle = app.clone();
    let pool = state.db.clone();
    let project_id_for_spawn = project_id.clone();
    let run_id_for_spawn = run_id.clone();
    let cancel_for_spawn = cancel_token.clone();

    let app_handle_for_panic = app_handle.clone();
    let run_id_for_panic = run_id_for_spawn.clone();
    let pool_for_panic = pool.clone();

    spawn_guarded(
        "dev-tools auto-run",
        run_id_for_panic.clone(),
        async move {
            let mut iterations: u32 = 0;
            let mut termination_reason = "exhausted".to_string();

            if snapshot_size == 0 {
                // Nothing to do — emit complete immediately.
            } else {
                // Wave 0: the state the run started from. Without it the
                // earliest reachable point is *after* the first wave, which is
                // exactly the wave most likely to be the one you want undone.
                checkpoints::checkpoint_stage_boundary(
                    &pool,
                    &run_id_for_spawn,
                    "wave-0",
                    workspace_root.as_deref(),
                )
                .await;

                'outer: while iterations < max_iterations {
                    if cancel_for_spawn.is_cancelled() {
                        termination_reason = "cancelled".to_string();
                        break;
                    }

                    let ready = match repo::list_ready_tasks(
                        &pool,
                        &project_id_for_spawn,
                        snapshot_size.max(1),
                    ) {
                        Ok(v) => v
                            .into_iter()
                            .filter(|t| snapshot_ids.contains(&t.id))
                            .collect::<Vec<_>>(),
                        Err(e) => {
                            tracing::warn!(error = %e, "auto-run: list_ready_tasks failed");
                            break;
                        }
                    };

                    if ready.is_empty() {
                        break 'outer;
                    }

                    let mut join_set: tokio::task::JoinSet<String> = tokio::task::JoinSet::new();
                    for task in ready {
                        let app_inner = app_handle.clone();
                        let pool_inner = pool.clone();
                        let run_inner = run_id_for_spawn.clone();
                        let tid = task.id.clone();
                        join_set.spawn(async move {
                            run_one_task_for_auto(app_inner, pool_inner, tid, run_inner).await
                        });
                    }
                    while let Some(_res) = join_set.join_next().await {
                        // Per-task signals are already emitted inside run_one_task_for_auto.
                    }

                    iterations += 1;

                    // Stage boundary: the JoinSet above is drained, so no agent
                    // is mid-write and the tree is quiet. This is the only such
                    // moment in the loop. Best-effort by contract — a failed
                    // checkpoint records a typed gap and the wave continues.
                    checkpoints::checkpoint_stage_boundary(
                        &pool,
                        &run_id_for_spawn,
                        &format!("wave-{iterations}"),
                        workspace_root.as_deref(),
                    )
                    .await;
                }

                if iterations >= max_iterations && !cancel_for_spawn.is_cancelled() {
                    termination_reason = "max_iterations".to_string();
                }
                if cancel_for_spawn.is_cancelled() {
                    termination_reason = "cancelled".to_string();
                }
            }

            // Tally final state by re-reading task statuses for the snapshot set.
            let mut completed = 0u32;
            let mut failed = 0u32;
            let mut skipped = 0u32;
            for tid in &snapshot_ids {
                if let Ok(t) = repo::get_task_by_id(&pool, tid) {
                    match t.status.as_str() {
                        "completed" => completed += 1,
                        "failed" => failed += 1,
                        _ => skipped += 1,
                    }
                }
            }

            let payload = AutoRunCompletePayload {
                run_id: run_id_for_spawn.clone(),
                completed,
                failed,
                skipped,
                iterations,
                snapshot_size: snapshot_size as u32,
                termination_reason: termination_reason.clone(),
            };
            let _ = app_handle.emit(event_name::AUTO_RUN_COMPLETE, &payload);
            let terminal_status = if termination_reason == "cancelled" {
                "cancelled"
            } else {
                "completed"
            };
            if let Err(e) = repo::finish_auto_run(
                &pool,
                &run_id_for_spawn,
                terminal_status,
                completed,
                failed,
                skipped,
                iterations,
                &termination_reason,
            ) {
                tracing::warn!(run_id = %run_id_for_spawn, error = %e, "auto-run: failed to record completion row");
            }
            AUTO_RUN_JOBS.set_status(&app_handle, &run_id_for_spawn, terminal_status, None);
            crate::notifications::send(
                &app_handle,
                "Auto-Run Complete",
                &format!(
                "{completed} completed, {failed} failed, {skipped} skipped — {termination_reason}"
            ),
            );
        },
        move |msg| async move {
            AUTO_RUN_JOBS.set_status(
                &app_handle_for_panic,
                &run_id_for_panic,
                "failed",
                Some(msg),
            );
            // Never leave the durable row `running` — a stuck row is what makes
            // the rehydrated banner claim a wave is still in flight.
            if let Err(e) = repo::set_auto_run_status(&pool_for_panic, &run_id_for_panic, "failed")
            {
                tracing::warn!(run_id = %run_id_for_panic, error = %e, "auto-run: failed to mark panicked run");
            }
        },
    );

    Ok(json!({
        "run_id": run_id,
        "snapshot_size": snapshot_size,
    }))
}

/// What the Run Desk's auto-run banner rehydrates from.
///
/// `live = true` means the in-memory scheduler still owns this run (the
/// tallies are the last durable snapshot, not a live count); `live = false`
/// means this is the most recent finished run. `run_id: None` = the project
/// has never had an auto-run.
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AutoRunStatus {
    pub run_id: Option<String>,
    pub project_id: Option<String>,
    /// `running` | `completed` | `cancelled` | `failed`, or `None` when there
    /// is no run to report.
    pub status: Option<String>,
    pub snapshot_size: u32,
    pub completed: u32,
    pub failed: u32,
    pub skipped: u32,
    pub iterations: u32,
    pub termination_reason: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// True when the in-memory scheduler still reports this run as running.
    pub live: bool,
}

impl AutoRunStatus {
    fn from_row(row: crate::db::repos::dev_tools::DevAutoRun, live: bool) -> Self {
        Self {
            run_id: Some(row.id),
            project_id: row.project_id,
            status: Some(row.status),
            snapshot_size: row.snapshot_size,
            completed: row.completed,
            failed: row.failed,
            skipped: row.skipped,
            iterations: row.iterations,
            termination_reason: row.termination_reason,
            started_at: row.started_at,
            finished_at: row.finished_at,
            live,
        }
    }

    fn none() -> Self {
        Self {
            run_id: None,
            project_id: None,
            status: None,
            snapshot_size: 0,
            completed: 0,
            failed: 0,
            skipped: 0,
            iterations: 0,
            termination_reason: None,
            started_at: None,
            finished_at: None,
            live: false,
        }
    }
}

/// Latest auto-run for a project (or globally when `project_id` is `None`),
/// cross-checked against the live `AUTO_RUN_JOBS` map. The DB row is the
/// source of truth for identity and tallies; the in-memory map only decides
/// whether the run is still in flight, so a row left `running` by a hard kill
/// reports `live: false` rather than a banner that never clears.
#[tauri::command]
pub async fn dev_tools_get_auto_run_status(
    state: State<'_, Arc<AppState>>,
    project_id: Option<String>,
) -> Result<AutoRunStatus, AppError> {
    require_auth(&state).await?;

    let latest = repo::latest_auto_run(&state.db, project_id.as_deref())?;
    Ok(match latest {
        Some(row) => {
            let live = AUTO_RUN_JOBS
                .get_snapshot(&row.id)
                .map(|s| s.status == "running")
                .unwrap_or(false);
            AutoRunStatus::from_row(row, live)
        }
        None => AutoRunStatus::none(),
    })
}

#[tauri::command]
pub async fn dev_tools_cancel_auto_run(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    run_id: String,
) -> Result<bool, AppError> {
    require_auth(&state).await?;

    if let Some(token) = AUTO_RUN_JOBS.get_cancel_token(&run_id)? {
        token.cancel();
        AUTO_RUN_JOBS.set_status(&app, &run_id, "cancelled", None);
        // Mark the durable row immediately: the wave may take a whole task to
        // notice the token, and a restart in that window must not rehydrate a
        // banner for a run the user already stopped. The completion arm
        // overwrites this with the real tallies if it still gets to run.
        if let Err(e) = repo::set_auto_run_status(&state.db, &run_id, "cancelled") {
            tracing::warn!(run_id = %run_id, error = %e, "auto-run: failed to mark cancelled run");
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use personas_core::models::{IdeaPlan, PlanStep};
    use std::path::Path;

    // ── Hand-steered fleet tasks ──────────────────────────────────────────

    /// The orphan defect: a finding sent to Fleet left a queued row the next
    /// Start batch ran on its own. A row a session owns is never started.
    #[test]
    fn a_row_a_fleet_session_owns_is_not_started_by_the_runner() {
        assert!(owned_by_fleet_session("queued", Some("sess-1")));
        assert!(owned_by_fleet_session("running", Some("sess-1")));
        assert!(
            !owned_by_fleet_session("queued", None),
            "an unbound queued row is runnable"
        );
        assert!(
            !owned_by_fleet_session("queued", Some("")),
            "an empty id binds nothing"
        );
        assert!(
            !owned_by_fleet_session("failed", Some("sess-1")),
            "a settled row may be retried"
        );
        assert!(!owned_by_fleet_session("completed", Some("sess-1")));
    }

    /// The follower completes only a clean end of the session it bound.
    #[test]
    fn a_hand_steered_task_completes_only_on_a_clean_end_of_its_own_session() {
        let exited = |c: Option<i32>| (FleetSessionState::Exited, c, None);
        let finished = (FleetSessionState::Finished, None, None);
        let clean = exited(Some(0));
        assert!(should_complete_hand_steered(
            Some(&clean),
            "running",
            Some("s1"),
            "s1"
        ));
        assert!(should_complete_hand_steered(
            Some(&finished),
            "running",
            Some("s1"),
            "s1"
        ));
        // Unclean ends are the orphaned-task sweep's.
        assert!(!should_complete_hand_steered(
            Some(&exited(Some(1))),
            "running",
            Some("s1"),
            "s1"
        ));
        assert!(!should_complete_hand_steered(
            Some(&exited(None)),
            "running",
            Some("s1"),
            "s1"
        ));
        assert!(!should_complete_hand_steered(
            None,
            "running",
            Some("s1"),
            "s1"
        ));
        // A row already settled, or re-bound elsewhere, is not overwritten.
        assert!(!should_complete_hand_steered(
            Some(&clean),
            "failed",
            Some("s1"),
            "s1"
        ));
        assert!(!should_complete_hand_steered(
            Some(&clean),
            "completed",
            Some("s1"),
            "s1"
        ));
        assert!(!should_complete_hand_steered(
            Some(&clean),
            "running",
            Some("s2"),
            "s1"
        ));
        assert!(
            !should_complete_hand_steered(Some(&clean), "queued", None, "s1"),
            "unbound by a cancel"
        );
    }

    // ── The plan is the work ──────────────────────────────────────────────

    fn a_plan() -> IdeaPlan {
        IdeaPlan {
            steps: vec![
                PlanStep {
                    n: 1,
                    action: "Clamp the retry backoff at one second".into(),
                    files: vec!["src/retry.rs".into()],
                    done_when: "the zero-backoff test passes".into(),
                },
                PlanStep {
                    n: 2,
                    action: "Surface the clamp in the run desk".into(),
                    files: vec!["src/ui/RunDesk.tsx".into(), "src/ui/row.css".into()],
                    done_when: "the row shows the clamped value".into(),
                },
            ],
        }
    }

    /// The whole point of the plan contract: the analysing model's steps reach
    /// the worker AS the work, and the worker is not asked to plan on top of
    /// them. Both halves are asserted, because either one alone is the defect.
    #[test]
    fn a_planned_item_hands_the_worker_the_steps_and_stops_asking_it_to_plan() {
        let prompt = build_task_prompt(
            "Fix the retry storm",
            Some("the desk retries instantly"),
            Some("Background prose about why this was filed\n".to_string()),
            Some(a_plan()),
            None,
            None,
            None,
            "deep_build",
        );

        // The steps, with their files and their done-when, under a heading that
        // positions them as the instruction.
        assert!(prompt.contains("## Plan\n"), "{prompt}");
        assert!(prompt.contains("1. Clamp the retry backoff at one second"));
        assert!(prompt.contains("   - Files: src/retry.rs\n"));
        assert!(prompt.contains("   - Done when: the zero-backoff test passes\n"));
        assert!(prompt.contains("2. Surface the clamp in the run desk"));
        assert!(prompt.contains("   - Files: src/ui/RunDesk.tsx, src/ui/row.css\n"));
        // Position is the instruction: the plan precedes the strategy, and the
        // prose that used to BE the plan is demoted to context that says so.
        assert!(
            prompt.find("## Plan").unwrap() < prompt.find("## Execution Strategy").unwrap(),
            "the plan has to arrive before the strategy that executes it"
        );
        assert!(!prompt.contains("## Background\n"), "{prompt}");
        assert!(prompt.contains("## Why This Was Filed (context, not instructions)"));
        assert!(prompt.contains("Background prose about why this was filed"));

        // And the depth switch no longer demands a plan it was just handed.
        assert!(!prompt.contains("Planning phase"), "{prompt}");
        assert!(!prompt.contains("Research phase"), "{prompt}");
        assert!(!prompt.contains("Write a detailed plan"));
        // The phases the depth was actually chosen for survive.
        assert!(prompt.contains("**Implementation phase**"));
        assert!(prompt.contains("**Validation phase**"));
    }

    /// A plan whose steps touch nothing is not a plan — `is_actionable()` is
    /// the ONE definition and the prompt must key on it, not on `Some`.
    #[test]
    fn a_plan_that_names_no_files_falls_back_rather_than_rendering_an_empty_plan() {
        let unusable = IdeaPlan {
            steps: vec![PlanStep {
                n: 1,
                action: "Make it better".into(),
                files: vec![],
                done_when: String::new(),
            }],
        };
        let prompt = build_task_prompt(
            "Fix the retry storm",
            None,
            Some("prose\n".to_string()),
            Some(unusable),
            None,
            None,
            None,
            "deep_build",
        );
        assert!(!prompt.contains("## Plan"), "{prompt}");
        assert!(prompt.contains("## Background\n"));
        assert!(prompt.contains("Planning phase"));
    }

    /// The fallback is the shape most items still have, so it is asserted in
    /// full rather than restated: an unplanned item must reach the worker
    /// byte-for-byte as it did before the plan contract existed.
    #[test]
    fn an_unplanned_item_builds_exactly_the_prompt_it_always_did() {
        let prompt = build_task_prompt(
            "Fix the retry storm",
            Some("the desk retries instantly"),
            Some("why it was filed\n".to_string()),
            None,
            Some("Ship faster\n".to_string()),
            Some("### retry\nFiles: src/retry.rs\n\n".to_string()),
            Some("- do not add a dependency\n".to_string()),
            "deep_build",
        );

        let expected = concat!(
            "You are an expert software engineer. Execute the following task:\n\n",
            "## Task: Fix the retry storm\n",
            "the desk retries instantly\n",
            "\n",
            "## Execution Strategy: Deep Build\n",
            "This is a complex task requiring thorough planning before implementation:\n",
            "1. **Research phase**: Explore the codebase, identify all affected files and dependencies\n",
            "2. **Planning phase**: Write a detailed plan with specific file changes, new files, and test strategy\n",
            "3. **Implementation phase**: Execute the plan methodically, one component at a time\n",
            "4. **Validation phase**: Run tests, verify correctness, check for regressions\n",
            "5. **Summary**: Provide a comprehensive report of all changes made\n\n",
            "## Background\n",
            "why it was filed\n",
            "\n",
            "## Goal Context\n",
            "Ship faster\n",
            "\n",
            "## What This Project Has Already Learned\n",
            "Settled constraints and decisions from earlier triage and runs. Honour these - do NOT re-litigate or contradict them.\n",
            "- do not add a dependency\n",
            "\n",
            "## Codebase Context\n",
            "### retry\nFiles: src/retry.rs\n\n",
            "\n",
            "\nWork in the project directory. Make all necessary code changes.\n",
            "When done, output a brief summary of what was accomplished.\n",
        );
        assert_eq!(prompt, expected);
    }

    /// The lifecycle contract rides above the closing instruction, names its
    /// version, and an empty block changes nothing.
    #[test]
    fn a_task_prompt_carries_the_lifecycle_contract_with_its_version() {
        use crate::db::models::LifecyclePreset;
        use crate::lifecycle::{contract::render_contract, presets::preset_doc, ContractContext};
        let prompt = build_task_prompt("Fix it", None, None, None, None, None, None, "quick");
        let block = render_contract(
            &preset_doc(LifecyclePreset::Solo),
            4,
            ContractContext::RunDesk {
                branch: "autopilot/fix-it".into(),
                gh_authenticated: false,
            },
        );
        let with = insert_lifecycle_contract(&prompt, &block);
        let at = with
            .find("## Development practice (lifecycle v4, solo)")
            .expect("the contract is in the prompt");
        assert!(at < with.find("Work in the project directory").unwrap());
        assert!(with.contains("Commit your work on `autopilot/fix-it` and stop"));
        assert!(with.ends_with("When done, output a brief summary of what was accomplished.\n"));
        assert_eq!(insert_lifecycle_contract(&prompt, ""), prompt);

        let team = render_contract(
            &preset_doc(LifecyclePreset::Team),
            1,
            ContractContext::RunDesk {
                branch: "autopilot/fix-it".into(),
                gh_authenticated: true,
            },
        );
        let with = insert_lifecycle_contract(&prompt, &team);
        assert!(with.contains("(lifecycle v1, team)"));
        assert!(with.contains(
            &personas_engine::unattended::worktree_ship_rule("autopilot/fix-it", true)
                .split_whitespace()
                .skip(1)
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }

    /// A campaign's step 1 is "identify 3-7 concrete subtasks" — planning by
    /// another name. A planned campaign gets the plan as its subtask list.
    #[test]
    fn a_planned_campaign_executes_the_steps_instead_of_inventing_subtasks() {
        let prompt = build_task_prompt(
            "Land the retry work",
            None,
            None,
            Some(a_plan()),
            None,
            None,
            None,
            "campaign",
        );
        assert!(prompt.contains("## Execution Strategy: Campaign"));
        assert!(prompt.contains("the Plan above is the subtask list"));
        assert!(
            !prompt.contains("identify 3-7 concrete subtasks"),
            "{prompt}"
        );
        assert!(prompt.contains("1. Clamp the retry backoff at one second"));
    }

    /// A batch of N tasks is N admissions with origin `dev_runner`, headless,
    /// under ONE `dev-runner:<batch>` run label, each named after its task and
    /// carrying its model behind the task marker.
    #[test]
    fn a_batch_of_tasks_becomes_dev_runner_dispatches_under_one_run_label() {
        let batch = "batch-42";
        let titles = ["Fix the retry test", "Rename the door", "Trim the log"];
        let requests: Vec<DispatchRequest> = titles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                dev_runner_request(
                    Path::new("C:/repo/wt"),
                    t,
                    format!("do {i}"),
                    DEV_TASK_CLASS.route().model,
                    batch,
                )
            })
            .collect();
        assert_eq!(requests.len(), 3);
        for (i, r) in requests.iter().enumerate() {
            assert_eq!(r.origin, DispatchOrigin::DevRunner);
            assert_eq!(r.mode, FleetSessionMode::Headless);
            assert_eq!(r.run_label.as_deref(), Some("dev-runner:batch-42"));
            assert!(personas_engine::unattended::is_dev_runner_run(
                r.run_label.as_deref()
            ));
            assert_eq!(r.name.as_deref(), Some(titles[i]));
            assert_eq!(r.cwd, "C:/repo/wt");
            // The task rides behind the marker; the CLI extras follow it.
            assert_eq!(r.args[0], queue::TASK_ARG);
            assert_eq!(r.args[1], format!("do {i}"));
            let route = DEV_TASK_CLASS.route();
            assert_eq!(&r.args[2..4], ["--model", route.model]);
            assert_eq!(&r.args[4..6], ["--effort", route.effort]);
        }
        for r in &requests {
            assert_eq!(
                r.args.len(),
                6,
                "the class route's model and effort are the only CLI extras"
            );
        }
        // The one-shot classification the reap relies on reads the same label.
        assert!(crate::commands::fleet::classify::is_one_shot_worker_label(
            requests[0].run_label.as_deref()
        ));
    }

    // A real throwaway repository and real `git`, the discipline
    // `personas_engine::unattended_worktree::tests` already uses: the claim
    // under test is a claim about what git does to a checkout, and a mock would
    // pin our belief about it rather than the behaviour that cost an operator
    // their working tree.
    //
    // Driven through `app_master_gates::git` — the repository's existing git
    // runner, and the one the code under test uses — rather than a third
    // hand-rolled `Command::new("git")`. That keeps the fixture honest (the
    // test and production agree on what "git said no" means) and keeps the
    // census rule `process-spawn-outside-chokepoint` from growing.
    use personas_engine::app_master_gates::git;

    async fn git_in(cwd: &Path, args: &[&str]) -> Option<String> {
        git(cwd, args).await.ok()
    }

    async fn git_available() -> bool {
        git(Path::new("."), &["--version"]).await.is_ok()
    }

    /// A git repository with one commit on `main`.
    async fn repo_at(dir: &Path) -> Option<()> {
        git_in(dir, &["init", "--initial-branch=main"]).await?;
        git_in(dir, &["config", "user.email", "t@example.com"]).await?;
        git_in(dir, &["config", "user.name", "T"]).await?;
        git_in(dir, &["config", "commit.gpgsign", "false"]).await?;
        std::fs::write(dir.join("README.md"), "hello").ok()?;
        git_in(dir, &["add", "README.md"]).await?;
        git_in(dir, &["commit", "-m", "chore: initial"]).await?;
        Some(())
    }

    /// The production schema, never a hand-built fixture.
    fn seed_task(pool: &crate::db::DbPool, root: &Path) -> Result<(), AppError> {
        let conn = pool.get()?;
        conn.execute(
            "INSERT INTO dev_projects (id, name, root_path) VALUES ('p-1', 'Proj', ?1)",
            rusqlite::params![root.to_string_lossy()],
        )?;
        conn.execute(
            "INSERT INTO dev_tasks (id, project_id, title, status)
             VALUES ('t-1', 'p-1', 'Fix the retry test', 'queued')",
            [],
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn a_task_in_a_git_project_authors_in_an_isolated_autopilot_worktree(
    ) -> Result<(), AppError> {
        if !git_available().await {
            return Ok(());
        }
        let project = tempfile::tempdir().unwrap();
        let Some(()) = repo_at(project.path()).await else {
            return Ok(());
        };
        let data = tempfile::tempdir().unwrap();
        let wt_root = data.path().join("worktrees");

        let pool = crate::db::init_test_db()?;
        seed_task(&pool, project.path())?;

        let head_before = git_in(project.path(), &["rev-parse", "HEAD"])
            .await
            .unwrap();
        let status_before = git_in(project.path(), &["status", "--porcelain"])
            .await
            .unwrap();

        let ws = resolve_task_workspace(
            &pool,
            "t-1",
            &project.path().to_string_lossy(),
            Ok(wt_root.clone()),
        )
        .await;

        // 1. It is isolated, on the reconciler's own branch namespace.
        assert_eq!(
            ws.branch.as_deref(),
            Some("autopilot/fix-the-retry-test"),
            "fallback_reason: {:?}",
            ws.fallback_reason
        );
        assert!(ws.fallback_reason.is_none());

        // 2. The exec dir IS that worktree — outside the project, on the branch.
        assert!(ws.exec_dir.is_dir());
        assert!(ws.exec_dir.starts_with(&wt_root));
        assert!(!ws.exec_dir.starts_with(project.path()));
        assert_eq!(
            git_in(&ws.exec_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
                .await
                .unwrap(),
            "autopilot/fix-the-retry-test"
        );

        // 3. The operator's checkout did not move and gained nothing.
        assert_eq!(
            git_in(project.path(), &["rev-parse", "--abbrev-ref", "HEAD"])
                .await
                .unwrap(),
            "main"
        );
        assert_eq!(
            git_in(project.path(), &["rev-parse", "HEAD"])
                .await
                .unwrap(),
            head_before
        );
        assert_eq!(
            git_in(project.path(), &["status", "--porcelain"])
                .await
                .unwrap(),
            status_before
        );

        // 4. The row records where to look for the work — path AND branch, so
        //    a reviewer can find the branch this task authored.
        repo::record_task_worktree(
            &pool,
            "t-1",
            &ws.exec_dir.to_string_lossy(),
            ws.branch.as_deref(),
            ws.fallback_reason.as_deref(),
        )?;
        let row = repo::get_task_by_id(&pool, "t-1")?;
        assert_eq!(
            row.worktree_branch.as_deref(),
            Some("autopilot/fix-the-retry-test")
        );
        assert_eq!(
            row.worktree_path.as_deref(),
            Some(ws.exec_dir.to_string_lossy().as_ref())
        );
        assert!(row.worktree_fallback_reason.is_none());

        // 5. A second resolution of the SAME task reuses it rather than
        //    forking `autopilot/fix-the-retry-test-2` for the same work.
        let again = resolve_task_workspace(
            &pool,
            "t-1",
            &project.path().to_string_lossy(),
            Ok(wt_root.clone()),
        )
        .await;
        assert_eq!(again.exec_dir, ws.exec_dir);
        assert_eq!(again.branch, ws.branch);

        git_in(
            project.path(),
            &[
                "worktree",
                "remove",
                "--force",
                &ws.exec_dir.to_string_lossy(),
            ],
        )
        .await;
        Ok(())
    }

    #[tokio::test]
    async fn a_project_that_is_not_a_repository_falls_back_to_the_root_and_says_so(
    ) -> Result<(), AppError> {
        if !git_available().await {
            return Ok(());
        }
        // A real directory, with no `git init` — the shape a project pointed at
        // a plain folder actually has.
        let plain = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();

        let pool = crate::db::init_test_db()?;
        seed_task(&pool, plain.path())?;

        let ws = resolve_task_workspace(
            &pool,
            "t-1",
            &plain.path().to_string_lossy(),
            Ok(data.path().join("worktrees")),
        )
        .await;

        // It runs — a non-repository project is a legitimate thing to run a
        // task in — but in the root, and never silently.
        assert_eq!(ws.exec_dir, plain.path());
        assert!(ws.branch.is_none());
        let reason = ws.fallback_reason.clone().expect("a reason is mandatory");
        assert!(reason.contains("not a git work tree"), "{reason}");

        // The reason reaches the row, not only the log line.
        repo::record_task_worktree(
            &pool,
            "t-1",
            &ws.exec_dir.to_string_lossy(),
            ws.branch.as_deref(),
            ws.fallback_reason.as_deref(),
        )?;
        let row = repo::get_task_by_id(&pool, "t-1")?;
        assert!(row.worktree_branch.is_none());
        assert_eq!(row.worktree_fallback_reason.as_deref(), Some(&reason[..]));
        Ok(())
    }

    // ── Lanes: what a batch's width and pins actually produce ─────────────

    fn ids(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn column(plan: &BatchPlan, lane: usize) -> Vec<String> {
        plan.columns[lane].iter().cloned().collect()
    }

    fn pool(plan: &BatchPlan) -> Vec<String> {
        plan.pool.iter().cloned().collect()
    }

    #[test]
    fn with_no_pins_every_task_goes_to_the_shared_pool() {
        let plan = plan_batch_lanes(ids(&["a", "b", "c"]), 2, None);
        assert_eq!(plan.columns.len(), 2);
        assert!(plan.columns.iter().all(|c| c.is_empty()));
        // In the caller's order: the pool is a queue, not a set.
        assert_eq!(pool(&plan), ids(&["a", "b", "c"]));
    }

    #[test]
    fn a_pinned_task_keeps_its_lane_and_its_place_in_it() {
        let plan = plan_batch_lanes(
            ids(&["a", "b", "c", "d"]),
            2,
            Some(vec![ids(&["c", "a"]), ids(&["d"])]),
        );
        assert_eq!(column(&plan, 0), ids(&["c", "a"]));
        assert_eq!(column(&plan, 1), ids(&["d"]));
        assert_eq!(pool(&plan), ids(&["b"]));
    }

    #[test]
    fn a_column_beyond_the_width_wraps_rather_than_dropping_its_work() {
        // The UI can be a version behind, or the reviewer can shrink the lane
        // count after assigning. Losing the task silently is the one outcome
        // that must not happen.
        let plan = plan_batch_lanes(
            ids(&["a", "b", "c"]),
            2,
            Some(vec![ids(&["a"]), ids(&["b"]), ids(&["c"])]),
        );
        assert_eq!(column(&plan, 0), ids(&["a", "c"]));
        assert_eq!(column(&plan, 1), ids(&["b"]));
        assert!(pool(&plan).is_empty());
    }

    #[test]
    fn an_id_two_columns_claim_is_started_once_by_the_first() {
        let plan = plan_batch_lanes(
            ids(&["a", "b"]),
            2,
            Some(vec![ids(&["a"]), ids(&["a", "b"])]),
        );
        assert_eq!(column(&plan, 0), ids(&["a"]));
        assert_eq!(column(&plan, 1), ids(&["b"]));
        assert!(pool(&plan).is_empty());
    }

    #[test]
    fn a_pin_to_an_id_outside_the_batch_is_ignored() {
        let plan = plan_batch_lanes(ids(&["a"]), 1, Some(vec![ids(&["ghost", "a"])]));
        assert_eq!(column(&plan, 0), ids(&["a"]));
        assert!(pool(&plan).is_empty());
    }

    #[test]
    fn one_lane_is_strictly_sequential_and_still_holds_every_task() {
        let plan = plan_batch_lanes(ids(&["a", "b", "c"]), 1, Some(vec![ids(&["c"])]));
        assert_eq!(plan.columns.len(), 1);
        assert_eq!(column(&plan, 0), ids(&["c"]));
        assert_eq!(pool(&plan), ids(&["a", "b"]));
        // Nothing is lost between the column and the pool, whatever the pins.
        let total = plan.columns.iter().map(|c| c.len()).sum::<usize>() + plan.pool.len();
        assert_eq!(total, 3);
    }
}
