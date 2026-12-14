use crate::commands::blocking::run_blocking;
use crate::db::models::{
    AttentionQueue, AttentionThresholds, DevGoal, DevGoalDependency, DevGoalItem, DevGoalSignal,
    GoalProgressSuggestion, UndispatchedIdea,
};
use crate::db::repos::dev_tools as repo;
use crate::error::AppError;
use crate::ipc_auth::require_auth_sync;
use crate::AppState;
use std::sync::Arc;
use tauri::State;

// ============================================================================
// Goals
// ============================================================================

#[tauri::command]
pub async fn dev_tools_list_goals(
    state: State<'_, Arc<AppState>>,
    project_id: String,
    status: Option<String>,
) -> Result<Vec<DevGoal>, AppError> {
    require_auth_sync(&state)?;
    let db = state.db.clone();
    run_blocking("dev_tools_list_goals", move || {
        repo::list_goals_by_project(&db, &project_id, status.as_deref())
    })
    .await
}

#[tauri::command]
// `too_many_arguments`: this signature is wide and stays wide for now. The
// workspace already carries 159 site-level allows on functions of the same
// shape; these were simply the ones that never got one. Converting them to a
// parameter struct is a later wave's job, and the attribute is the marker
// that says so.
#[allow(clippy::too_many_arguments)]
pub fn dev_tools_create_goal(
    state: State<'_, Arc<AppState>>,
    project_id: String,
    title: String,
    description: Option<String>,
    context_id: Option<String>,
    status: Option<String>,
    target_date: Option<String>,
    parent_goal_id: Option<String>,
) -> Result<DevGoal, AppError> {
    require_auth_sync(&state)?;
    repo::create_goal(
        &state.db,
        &project_id,
        &title,
        description.as_deref(),
        context_id.as_deref(),
        status.as_deref(),
        target_date.as_deref(),
        parent_goal_id.as_deref(),
    )
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn dev_tools_update_goal(
    state: State<'_, Arc<AppState>>,
    id: String,
    title: Option<String>,
    description: Option<Option<String>>,
    status: Option<String>,
    progress: Option<i32>,
    target_date: Option<Option<String>>,
    context_id: Option<Option<String>>,
    started_at: Option<Option<String>>,
    completed_at: Option<Option<String>>,
    // Manual goal↔KPI link (UAT F-MAJOR-15). Some(Some) links, Some(None)
    // unlinks, None leaves untouched.
    kpi_id: Option<Option<String>>,
) -> Result<DevGoal, AppError> {
    require_auth_sync(&state)?;
    repo::update_goal(
        &state.db,
        &id,
        title.as_deref(),
        description.as_ref().map(|o| o.as_deref()),
        status.as_deref(),
        progress,
        target_date.as_ref().map(|o| o.as_deref()),
        context_id.as_ref().map(|o| o.as_deref()),
        started_at.as_ref().map(|o| o.as_deref()),
        completed_at.as_ref().map(|o| o.as_deref()),
        kpi_id.as_ref().map(|o| o.as_deref()),
    )
}

#[tauri::command]
pub fn dev_tools_delete_goal(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    repo::delete_goal(&state.db, &id)
}

#[tauri::command]
pub fn dev_tools_reorder_goals(
    state: State<'_, Arc<AppState>>,
    ids: Vec<String>,
) -> Result<(), AppError> {
    require_auth_sync(&state)?;
    repo::reorder_goals(&state.db, &ids)
}

// ============================================================================
// Goal Dependencies
// ============================================================================

#[tauri::command]
pub fn dev_tools_list_goal_dependencies(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
) -> Result<Vec<DevGoalDependency>, AppError> {
    require_auth_sync(&state)?;
    repo::list_goal_dependencies(&state.db, &goal_id)
}

#[tauri::command]
pub fn dev_tools_add_goal_dependency(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
    depends_on_id: String,
    dependency_type: Option<String>,
) -> Result<DevGoalDependency, AppError> {
    require_auth_sync(&state)?;
    repo::add_goal_dependency(
        &state.db,
        &goal_id,
        &depends_on_id,
        dependency_type.as_deref(),
    )
}

#[tauri::command]
pub fn dev_tools_remove_goal_dependency(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    repo::remove_goal_dependency(&state.db, &id)
}

// ============================================================================
// Goal Signals
// ============================================================================

#[tauri::command]
pub fn dev_tools_list_goal_signals(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
    limit: Option<i64>,
) -> Result<Vec<DevGoalSignal>, AppError> {
    require_auth_sync(&state)?;
    repo::list_goal_signals(&state.db, &goal_id, limit)
}

/// Record one signal on a goal's history (the UI records `team_aborted` when
/// the user stops a team, `auto_heal_attempt` when the Run Desk heals a task).
/// The backend's own signals go through the same repo door.
#[tauri::command]
pub fn dev_tools_record_goal_signal(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
    signal_type: String,
    delta: Option<i32>,
    message: Option<String>,
    source_id: Option<String>,
) -> Result<DevGoalSignal, AppError> {
    require_auth_sync(&state)?;
    record_goal_signal(
        &state.db,
        &goal_id,
        &signal_type,
        delta,
        message.as_deref(),
        source_id.as_deref(),
    )
}

fn record_goal_signal(
    pool: &crate::db::DbPool,
    goal_id: &str,
    signal_type: &str,
    delta: Option<i32>,
    message: Option<&str>,
    source_id: Option<&str>,
) -> Result<DevGoalSignal, AppError> {
    personas_core::validation::require_non_empty("signal_type", signal_type)?;
    repo::create_goal_signal(pool, goal_id, signal_type, source_id, delta, message)
}

// ============================================================================
// Goal Items (lightweight checklist) + progress resolver
// ============================================================================

#[tauri::command]
pub fn dev_tools_list_goal_items(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
) -> Result<Vec<DevGoalItem>, AppError> {
    require_auth_sync(&state)?;
    repo::list_goal_items(&state.db, &goal_id)
}

#[tauri::command]
pub fn dev_tools_create_goal_item(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
    title: String,
) -> Result<DevGoalItem, AppError> {
    require_auth_sync(&state)?;
    let item = repo::create_goal_item(&state.db, &goal_id, &title)?;
    // New (incomplete) work invalidates a prior UAT pass — re-open the gate so
    // "done" can't outlive the scope it was verified against.
    let _ = repo::reopen_verification_if_passed(&state.db, &goal_id);
    Ok(item)
}

#[tauri::command]
pub fn dev_tools_update_goal_item(
    state: State<'_, Arc<AppState>>,
    id: String,
    title: Option<String>,
    done: Option<bool>,
) -> Result<DevGoalItem, AppError> {
    require_auth_sync(&state)?;
    // A browser-test UAT gate is ticked only by a passing test — never by a
    // manual checkbox. Block a done-toggle on a verification item so the gate
    // can't be hand-waved closed.
    if done.is_some() {
        if let Ok(existing) = repo::get_goal_item_by_id(&state.db, &id) {
            if existing.verify_kind.is_some() {
                return Err(AppError::Validation(
                    "This is a browser UAT gate — it's ticked by a passing test, not manually. Use 'Verify now'.".into(),
                ));
            }
        }
    }
    let updated = repo::update_goal_item(&state.db, &id, title.as_deref(), done)?;
    // Un-completing a to-do re-introduces incomplete work → re-open a passed
    // UAT gate (the goal must be re-verified before it's done again).
    if done == Some(false) && updated.verify_kind.is_none() {
        let _ = repo::reopen_verification_if_passed(&state.db, &updated.goal_id);
    }
    Ok(updated)
}

#[tauri::command]
pub fn dev_tools_delete_goal_item(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    repo::delete_goal_item(&state.db, &id)
}

#[tauri::command]
pub fn dev_tools_reorder_goal_items(
    state: State<'_, Arc<AppState>>,
    ids: Vec<String>,
) -> Result<(), AppError> {
    require_auth_sync(&state)?;
    repo::reorder_goal_items(&state.db, &ids)
}

// ── Goal-UAT browser-test gate ───────────────────────────────────────────────

/// Attach (or replace) a goal's browser-test UAT gate — a verification item
/// only a passing live browser test can tick, which keeps the goal under 100%
/// until then. Web projects only (react/nodejs/combined).
#[tauri::command]
pub fn dev_tools_set_goal_verification(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
    scenario: String,
    url: Option<String>,
) -> Result<DevGoalItem, AppError> {
    require_auth_sync(&state)?;
    if scenario.trim().is_empty() {
        return Err(AppError::Validation("Scenario cannot be empty".into()));
    }
    let goal = repo::get_goal_by_id(&state.db, &goal_id)?;
    let project = repo::get_project_by_id(&state.db, &goal.project_id)?;
    if !repo::project_type_is_web(project.tech_stack.as_deref()) {
        return Err(AppError::Validation(
            "Browser UAT is only available for web projects (React / NodeJS / Combined).".into(),
        ));
    }
    repo::set_goal_verification(&state.db, &goal_id, scenario.trim(), url.as_deref())
}

/// Remove a goal's browser-test UAT gate.
#[tauri::command]
pub fn dev_tools_clear_goal_verification(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    let removed = match repo::goal_verification_item(&state.db, &goal_id)? {
        Some(item) => repo::delete_goal_item(&state.db, &item.id)?,
        None => false,
    };
    if removed {
        let _ = repo::apply_resolved_goal_progress(&state.db, &goal_id);
    }
    Ok(removed)
}

/// Run the goal's browser-test UAT now. Requires: a web project, a configured
/// gate, all other to-dos complete (UAT is the final acceptance step), and a
/// resolvable target URL (the gate's `url`, else the project's `test_env_url`).
/// Spawns the same `browser_test` proactive turn `run_browser_test` uses, with
/// the goal_id threaded so a clean pass closes the gate.
#[tauri::command]
pub fn dev_tools_run_goal_uat(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    goal_id: String,
) -> Result<String, AppError> {
    require_auth_sync(&state)?;
    let goal = repo::get_goal_by_id(&state.db, &goal_id)?;
    let project = repo::get_project_by_id(&state.db, &goal.project_id)?;
    if !repo::project_type_is_web(project.tech_stack.as_deref()) {
        return Err(AppError::Validation(
            "Browser UAT is only available for web projects.".into(),
        ));
    }
    let gate = repo::goal_verification_item(&state.db, &goal_id)?
        .ok_or_else(|| AppError::Validation("No browser UAT gate on this goal.".into()))?;
    if !repo::goal_todos_all_complete(&state.db, &goal_id)? {
        return Err(AppError::Validation(
            "Complete the goal's other to-dos before running the UAT — the browser test is the final acceptance step.".into(),
        ));
    }
    // Resolve scenario + target URL from the gate config, falling back to the
    // project's configured test-environment URL.
    let cfg: serde_json::Value = match serde_json::from_str(
        gate.verify_config.as_deref().unwrap_or("{}"),
    ) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(goal_id = %goal_id, error = %e, "unparseable verify_config on browser UAT gate");
            return Err(AppError::Validation(format!(
                "This goal's UAT gate configuration is corrupted and could not be parsed: {e}"
            )));
        }
    };
    let scenario = cfg
        .get("scenario")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let url = cfg
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| project.test_env_url.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        .ok_or_else(|| AppError::Validation(
            "No target URL — set a test-environment URL on the project or a url on the UAT gate.".into(),
        ))?;

    crate::commands::companion::approvals::spawn_browser_test_turn(
        &state,
        &app,
        &url,
        Some(&project.name),
        &scenario,
        Some(&goal_id),
    );
    Ok(format!(
        "Browser UAT started for \"{}\" against {url}.",
        goal.title
    ))
}

/// Close a goal's browser-test UAT gate (ticks the verification item and
/// recomputes progress). Called by the browser-test report card on a clean
/// pass; returns the goal's new progress.
#[tauri::command]
pub fn dev_tools_complete_goal_uat(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
) -> Result<i32, AppError> {
    require_auth_sync(&state)?;
    repo::complete_goal_verification(&state.db, &goal_id)
}

#[tauri::command]
pub fn dev_tools_list_child_goals(
    state: State<'_, Arc<AppState>>,
    parent_goal_id: String,
) -> Result<Vec<DevGoal>, AppError> {
    require_auth_sync(&state)?;
    repo::list_child_goals(&state.db, &parent_goal_id)
}

/// Hybrid progress: composes the goal's ad-hoc checklist items, its sub-goals,
/// its linked team-assignment steps **and its linked delivery tasks** into a
/// single suggested progress %.
/// Read-only — never writes; the UI/Athena surface this as an accept/edit nudge.
///
/// Delegates to `repo::resolve_goal_progress`, which is the same composition
/// `apply_resolved_goal_progress` writes from. Hand-rolling the tally here is
/// what made the suggestion disagree with the written value: this command
/// counted items + sub-goals + steps only, and never the `dev_tasks` the
/// delivery loop links by `goal_id`.
#[tauri::command]
pub fn dev_tools_resolve_goal_progress(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
) -> Result<GoalProgressSuggestion, AppError> {
    require_auth_sync(&state)?;
    repo::resolve_goal_progress(&state.db, &goal_id)
}

// ---- Goals v2: cross-project surfaces (Portfolio / Attention / Timeline / Map) ----

/// Every goal across all projects — backs the Portfolio + Timeline surfaces.
/// Optional completed-history window: omit both args for the unbounded dump
/// (old callers); Board/Progress pass a live slice.
#[tauri::command]
pub fn dev_tools_list_all_goals(
    state: State<'_, Arc<AppState>>,
    include_completed: Option<bool>,
    completed_within_days: Option<i64>,
) -> Result<Vec<DevGoal>, AppError> {
    require_auth_sync(&state)?;
    repo::list_all_goals_filtered(
        &state.db,
        include_completed.unwrap_or(true),
        completed_within_days,
    )
}

/// Goals in the human-acceptance queue (`awaiting_acceptance`), enriched with
/// project + owning team + served KPI for the Goal Acceptance view.
#[tauri::command]
pub fn dev_tools_list_pending_acceptance(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<crate::db::models::PendingAcceptanceGoal>, AppError> {
    require_auth_sync(&state)?;
    repo::list_pending_acceptance(&state.db)
}

/// Count of goals awaiting acceptance — backs the goals board's own readout.
#[tauri::command]
pub fn dev_tools_count_pending_acceptance(
    state: State<'_, Arc<AppState>>,
) -> Result<i64, AppError> {
    require_auth_sync(&state)?;
    repo::count_pending_acceptance(&state.db)
}

/// Every human-decision queue's pending count in ONE round-trip — backs the
/// title-bar review badge. See `repo::PendingCounts` for why it is one query and
/// why build questions are not in it.
///
/// Companion approvals are folded in HERE, not in the repo: they live in the
/// companion database (`state.user_db`), and the count must be exactly what
/// `companion_list_pending_approvals` lists, so it reuses that command's own
/// read (`pending_approval_rows`: pending, fresh, well-formed, list-capped).
#[tauri::command]
pub fn dev_tools_pending_counts(
    state: State<'_, Arc<AppState>>,
) -> Result<repo::PendingCounts, AppError> {
    require_auth_sync(&state)?;
    let counts = repo::pending_counts(&state.db)?;
    let approvals =
        crate::commands::companion::approvals::pending_approval_rows(&state.user_db)?.len();
    Ok(counts.with_companion_approvals(u32::try_from(approvals).unwrap_or(u32::MAX)))
}

/// Accept (→ `done`, off-board) or reject (→ `in-progress`, with a comment) a
/// pending-acceptance goal. `decision` is `accept` | `reject`.
///
/// `expected_status` is optional: when given, the verdict is a compare-and-swap
/// that loses (with the shared "already decided … by a concurrent action"
/// conflict error) if the goal is no longer in that status. Omitted = the
/// previous behaviour.
#[tauri::command]
pub fn dev_tools_resolve_goal_acceptance(
    state: State<'_, Arc<AppState>>,
    goal_id: String,
    decision: String,
    comment: Option<String>,
    expected_status: Option<String>,
) -> Result<DevGoal, AppError> {
    require_auth_sync(&state)?;
    let accept = match decision.as_str() {
        "accept" => true,
        "reject" => false,
        other => {
            return Err(AppError::Validation(format!(
                "unknown acceptance decision `{other}` (expected accept|reject)"
            )))
        }
    };
    repo::resolve_goal_acceptance(
        &state.db,
        &goal_id,
        accept,
        comment.as_deref(),
        expected_status.as_deref(),
    )
}

/// All dependency edges for one project's goals (single query; Map edges).
#[tauri::command]
pub fn dev_tools_list_goal_dependencies_for_project(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<Vec<DevGoalDependency>, AppError> {
    require_auth_sync(&state)?;
    repo::list_goal_dependencies_for_project(&state.db, &project_id)
}

/// All checklist items for one project's goals (single query; Board card todos).
#[tauri::command]
pub fn dev_tools_list_goal_items_for_project(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<Vec<DevGoalItem>, AppError> {
    require_auth_sync(&state)?;
    repo::list_goal_items_for_project(&state.db, &project_id)
}

/// Cross-project "needs you" queue over goals, ideas AND tasks: awaiting-review
/// / overdue / stalled / unstaffed goals, undispatched accepted ideas, stuck
/// running tasks, stale queued tasks.
///
/// Every threshold is optional and falls back to `AttentionThresholds::default()`
/// — the caller states the ones it has an opinion about, and the queue echoes
/// back the set it actually used so the UI never has to guess.
#[tauri::command]
pub fn dev_tools_attention_queue(
    state: State<'_, Arc<AppState>>,
    stale_goal_days: Option<u32>,
    idea_dispatch_days: Option<u32>,
    task_running_hours: Option<u32>,
    task_queued_hours: Option<u32>,
) -> Result<AttentionQueue, AppError> {
    require_auth_sync(&state)?;
    let d = AttentionThresholds::default();
    // A zero threshold would report every live row as stale, which is noise
    // rather than a signal — treat it as "no opinion" and use the default.
    let or_default = |v: Option<u32>, fallback: u32| v.filter(|n| *n > 0).unwrap_or(fallback);
    repo::attention_queue(
        &state.db,
        AttentionThresholds {
            stale_goal_days: or_default(stale_goal_days, d.stale_goal_days),
            idea_dispatch_days: or_default(idea_dispatch_days, d.idea_dispatch_days),
            task_running_hours: or_default(task_running_hours, d.task_running_hours),
            task_queued_hours: or_default(task_queued_hours, d.task_queued_hours),
        },
    )
}

/// Every `accepted` idea that never became a task — the headline "invisible
/// work" signal. Unfiltered by age; each row carries its own `ageHours` so the
/// caller decides what counts as forgotten. `limit` defaults to 200.
#[tauri::command]
pub fn dev_tools_undispatched_ideas(
    state: State<'_, Arc<AppState>>,
    project_id: Option<String>,
    limit: Option<u32>,
) -> Result<Vec<UndispatchedIdea>, AppError> {
    require_auth_sync(&state)?;
    repo::list_undispatched_ideas(&state.db, project_id.as_deref(), limit)
}

/// `(goal_id, team_name)` pairs for every goal a team_assignment is advancing —
/// powers the "advancing team" badge on the goal Map (O4).
#[tauri::command]
pub fn dev_tools_goal_advancing_teams(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<(String, String)>, AppError> {
    require_auth_sync(&state)?;
    repo::goal_advancing_teams(&state.db)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The door the UI's "Stop the team" uses writes one row that the goal's
    /// own signal list then returns.
    #[test]
    fn record_goal_signal_inserts_one_row_the_list_returns() {
        let pool = crate::db::init_test_db().expect("test db");
        let project = repo::create_project(
            &pool,
            "sig-demo",
            "/tmp/sig-demo",
            None,
            None,
            None,
            None,
            None,
        )
        .expect("project");
        let goal = repo::create_goal(&pool, &project.id, "Ship it", None, None, None, None, None)
            .expect("goal");

        let sig = record_goal_signal(
            &pool,
            &goal.id,
            "team_aborted",
            Some(-5),
            Some("Team work stopped by the user."),
            Some("assignment-1"),
        )
        .expect("record");
        assert!(!sig.id.is_empty());

        let rows = repo::list_goal_signals(&pool, &goal.id, None).expect("list");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.id, sig.id);
        assert_eq!(row.signal_type, "team_aborted");
        assert_eq!(row.delta, Some(-5));
        assert_eq!(
            row.message.as_deref(),
            Some("Team work stopped by the user.")
        );
        assert_eq!(row.source_id.as_deref(), Some("assignment-1"));
    }

    #[test]
    fn record_goal_signal_refuses_a_blank_type() {
        let pool = crate::db::init_test_db().expect("test db");
        let err = record_goal_signal(&pool, "g", "  ", None, None, None).expect_err("blank");
        assert!(matches!(err, AppError::Validation(_)), "{err}");
    }
}
