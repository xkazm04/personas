//! `approval_lifecycle` — part of the approval module family (split from the
//! former approvals.rs god file, 2026-07-24). Shared imports, status
//! consts and the Tauri-facing types live in `mod.rs`; siblings are
//! reachable through the parent's glob re-exports.

#[allow(unused_imports)]
use super::*;

// ── Tauri commands ──────────────────────────────────────────────────────

/// One pending, fresh, well-formed approval row — the shared read behind the
/// inbox command and the operator API's list (`GET /api/approvals`), so the
/// two can never disagree about what is actionable.
#[derive(Debug, Clone)]
pub(crate) struct PendingApprovalRow {
    pub(crate) id: String,
    pub(crate) action: String,
    pub(crate) rationale: String,
    pub(crate) params: serde_json::Value,
    pub(crate) human_review_id: Option<String>,
    /// SQLite `datetime('now')` text, UTC.
    pub(crate) created_at: String,
    /// The `external_api_keys.id` that queued it (HTTP-originated rows only).
    pub(crate) requested_by_key_id: Option<String>,
    /// Set when boot recovery found this row `running`: the app stopped
    /// while the approved action was executing, so it may already have
    /// taken effect. Approving it again is a re-run, and every surface that
    /// lists the row must say so. SQLite `datetime('now')` text, UTC.
    pub(crate) interrupted_at: Option<String>,
}

/// The payload key boot recovery stamps on a row it found `running`.
pub(crate) const INTERRUPTED_AT_KEY: &str = "interruptedAt";

pub(crate) fn pending_approval_rows(
    user_db: &crate::db::UserDbPool,
) -> Result<Vec<PendingApprovalRow>, AppError> {
    let conn = user_db.get()?;
    // Only surface approvals within the consent-freshness window — a pending
    // approval older than this is stale and must not be presented as actionable.
    let mut stmt = conn.prepare(
        "SELECT id, payload, human_review_id, created_at, requested_by_key_id
         FROM companion_approval
         WHERE status = 'pending' AND created_at >= datetime('now', ?1)
         ORDER BY created_at DESC
         LIMIT 50",
    )?;
    let rows = stmt
        .query_map(params![APPROVAL_FRESHNESS_WINDOW], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (id, payload, human_review_id, created_at, requested_by_key_id) in rows {
        // Skip corrupt/empty payloads instead of unwrap_or_default()-ing them
        // into a card with a blank action — that rendered an *actionable*
        // approval (the user can click Approve) whose action is "", a consent
        // surface showing a no-op as if it were a real decision.
        let v: serde_json::Value = match serde_json::from_str(&payload) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(approval_id = %id, error = %e, "skipping approval with unparseable payload");
                continue;
            }
        };
        let action = v
            .get("action")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim();
        if action.is_empty() {
            tracing::warn!(approval_id = %id, "skipping approval with no action (would render a blank actionable card)");
            continue;
        }
        out.push(PendingApprovalRow {
            id,
            action: action.to_string(),
            rationale: v
                .get("rationale")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .into(),
            params: v
                .get("params")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
            human_review_id,
            created_at,
            requested_by_key_id,
            interrupted_at: v
                .get(INTERRUPTED_AT_KEY)
                .and_then(|x| x.as_str())
                .map(String::from),
        });
    }
    Ok(out)
}

#[tauri::command]
pub fn companion_list_pending_approvals(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<PendingApproval>, AppError> {
    ipc_auth::require_auth_sync(&state)?;
    Ok(pending_approval_rows(&state.user_db)?
        .into_iter()
        .map(|r| PendingApproval {
            id: r.id,
            action: r.action,
            rationale: r.rationale,
            params_json: r.params.to_string(),
            human_review_id: r.human_review_id,
            created_at: r.created_at,
            interrupted_at: r.interrupted_at,
        })
        .collect())
}

#[tauri::command]
pub async fn companion_approve_action(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    approval_id: String,
) -> Result<ApprovalOutcome, AppError> {
    ipc_auth::require_auth(&state).await?;
    let (action, params) = load_pending(&state, &approval_id)?;
    approve_claimed(&state, &app, approval_id, &action, &params).await
}

/// Everything the Approve click does AFTER the row was claimed
/// (`pending` → `running`): run the action through the one executor table,
/// finalize the row, log the episode, and spawn Athena's reaction. Shared by
/// the Tauri command above and the operator API
/// (`approval_operator::operator_approve`) so the two cannot diverge.
pub(crate) async fn approve_claimed(
    state: &State<'_, Arc<AppState>>,
    app: &tauri::AppHandle,
    approval_id: String,
    action: &str,
    params: &serde_json::Value,
) -> Result<ApprovalOutcome, AppError> {
    let outcome = execute_claimed(state, app, approval_id, action, params).await?;

    // The reported gap: after a manual Approve the action ran and a flat outcome
    // line was appended, but Athena never reacted — the user had to send a NEW
    // message to get any response. Spawn ONE brief system-initiated reaction turn
    // so she responds automatically. Success only: a failed action keeps its
    // inline error on the still-open card (the frontend doesn't resolve it), and
    // the skip filter keeps fleet / navigation-only actions quiet.
    //
    // NOTE (auto-approve path): `auto_resolve_if_allowed` deliberately does NOT
    // call this. That path is autonomous-mode-only and fires when Athena's own
    // reasoning turn just proposed the action — her originating reply already
    // spoke to the user, so a second "I saved that" turn would be redundant
    // chatter, exactly what autonomous mode's restraint design avoids. The manual
    // path is the genuine silence gap. Documented follow-up if that changes.
    // The gig persona policy (`approval_policy`) does not call it either: nobody
    // clicked, and a reaction turn per auto-approved gig hire is a hundred
    // Athena turns that each say "I hired that".
    if outcome.status == APPROVAL_STATUS_APPROVED {
        spawn_action_reaction(
            app,
            state,
            action,
            &outcome.message,
            outcome.client_action.as_ref(),
        );
    }
    Ok(outcome)
}

/// The decision half of [`approve_claimed`], without Athena's reaction turn:
/// run the claimed row's action through the one executor table, finalize the
/// row (`approved` / `approved_failed`) and log the episode. The standing
/// policy path (`approval_policy::policy_approve_kp_hire`) runs exactly this,
/// so a policy approval executes what an Approve click executes.
pub(crate) async fn execute_claimed(
    state: &State<'_, Arc<AppState>>,
    app: &tauri::AppHandle,
    approval_id: String,
    action: &str,
    params: &serde_json::Value,
) -> Result<ApprovalOutcome, AppError> {
    let (action, params) = (action.to_string(), params);
    let exec_result =
        execute_approval_action(state.clone(), app.clone(), &approval_id, &action, params).await;

    // Both the outcome shown on the approval card (`message`) and the persisted
    // chat episode (`embedder_log`) carry the plain, humanized result — no
    // `[Athena action ...] <op>` machine prefix, no raw op name. Developer detail
    // (op name, error) goes to the trace, not to the user.
    let (status_text, message, client_action, embedder_log) = match exec_result {
        Ok(r) => {
            let m = r.message;
            (APPROVAL_STATUS_APPROVED, m.clone(), r.client_action, m)
        }
        Err(e) => {
            tracing::warn!(action = %action, error = %e, "companion: approved action failed");
            let m = format!("Sorry, I couldn't finish that. ({e})");
            (APPROVAL_STATUS_APPROVED_FAILED, m.clone(), None, m)
        }
    };

    // The executor has already run, so a finalize failure must not discard
    // its outcome: returning `Err` here showed the operator an error for an
    // action that DID take effect, inviting a second Approve. The row stays
    // `running`; the next boot's recovery re-lists it marked interrupted,
    // which is the honest state for "ran, but the decision was not recorded".
    if let Err(e) = finalize_approval(state, &approval_id, status_text) {
        tracing::error!(
            approval_id = %approval_id,
            action = %action,
            status = status_text,
            error = %e,
            "companion: approved action ran but its approval row could not be finalized"
        );
    }
    log_action_episode(state, &action, &embedder_log).await;

    Ok(ApprovalOutcome {
        id: approval_id,
        status: status_text.into(),
        message,
        client_action,
    })
}

/// Run ONE approval's action. The single executor table for both consent
/// paths — the manual click above and the autonomous auto-fire in
/// `approval_autopilot::auto_resolve_if_allowed`. Keeping one table is the
/// point: autonomous mode changes *whether* a human clicks, never *what*
/// an action does, so neither path can drift into a different capability set.
///
/// Returns the executor's `ExecuteResult` (message + optional client action);
/// status transitions, episode logging and event emission belong to the caller.
pub(crate) async fn execute_approval_action(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    approval_id: &str,
    action: &str,
    params: &serde_json::Value,
) -> Result<ExecuteResult, AppError> {
    match action {
        "run_persona" => execute_run_persona(&state, &app, params).await,
        "resolve_human_review" => execute_resolve_human_review(&state, &app, params).await,
        "update_identity" => execute_update_identity(params),
        "write_fact" => execute_write_fact(&state, params).await,
        "delete_fact" => execute_delete_fact(&state, params),
        // Phase D
        "write_procedural" => execute_write_procedural(&state, params).await,
        "delete_procedural" => execute_delete_procedural(&state, params),
        "write_goal" => execute_write_goal(&state, params),
        "update_goal_status" => execute_update_goal_status(&state, params),
        "delete_goal" => execute_delete_goal(&state, params),
        "write_ritual" => execute_write_ritual(&state, params),
        "set_ritual_active" => execute_set_ritual_active(&state, params),
        "delete_ritual" => execute_delete_ritual(&state, params),
        // Layered voice — a reflection-originated register change (the chat
        // op of the same name auto-fires in the dispatcher instead).
        "adjust_register" => execute_adjust_register(&state, params),
        "write_backlog_item" => execute_write_backlog_item(&state, params),
        "resolve_backlog_item" => execute_resolve_backlog_item(&state, params),
        // Phase F — advanced UI control.
        "prefill_persona_create" => execute_prefill_persona_create(params),
        // 2026-05-06 — autonomous build shortcut. Same ClientAction shape as
        // prefill_persona_create but defaults `auto_launch=true` and
        // `mode="one_shot"` so the prompt vocabulary cleanly separates the
        // "let me edit it first" path from the "decide everything for me"
        // path. Behavior is otherwise identical — the frontend's
        // UnifiedMatrixEntry consumes both via the same prefill slot.
        "build_oneshot" => execute_build_oneshot(&state, &app, params).await,
        // KP bridge (WP3) — an external hiring app's persona hire request,
        // inserted by `POST /api/kp/persona-requests` (management_api), not by
        // Athena's grammar. Modeled on build_oneshot; NOT autopilot-eligible.
        // The approval id is passed so the executor reads the submitting key
        // off THIS row (not off a params field) when it grants execute rights.
        "kp_hire_request" => execute_kp_hire_request(&state, &app, approval_id, params).await,
        "run_arena" => execute_run_arena(&state, &app, params).await,
        "companion_breed_personas" => execute_companion_breed_personas(&state, &app, params).await,
        "companion_evolve_persona" => execute_companion_evolve_persona(&state, &app, params).await,
        // `compose_dashboard` is now auto-fire (no approval card) —
        // handled by the dispatcher + session.rs. The executor below
        // is kept as a fallback in case an old approval row from
        // before the change still resolves through here.
        "compose_dashboard" => execute_compose_dashboard(&state, params),
        // `use_connector` for read-only capabilities auto-fires through
        // the dispatcher → background-job worker. For write capabilities
        // (`requires_approval: true` on `ConnectorCapability`) the
        // dispatcher routes here instead, so destructive / external-
        // visible actions land behind an approval card. Athena
        // spontaneously requested this gate during the 2026-05-27
        // connector audit.
        "use_connector" => execute_use_connector(&state, params).await,
        // Cross-device link (WP3). The mode-conditional consent rule runs
        // INSIDE the executor, so this manual path enforces it too: a card
        // filed while autonomous mode was on and clicked after it was turned
        // off is refused at fire time, naming the reason.
        "remote_instruct" => execute_remote_instruct(&state, params).await,
        // Two machines, one operator: a whole fleet session sent to a paired
        // device, through the same device rule and the same dispatch path as
        // the "Run on" picker.
        "remote_fleet_dispatch" => execute_remote_fleet_dispatch(&state, params).await,
        // The device mesh: a paired device's agent switch, and moving one of
        // this device's queued entries there. Same device rule, inside each.
        "mesh_set_agent_enabled" => execute_mesh_set_agent_enabled(&state, params).await,
        "mesh_queue_move" => execute_mesh_queue_move(&state, &app, params).await,
        // Ship layer — act on a milestone that already exists. The CREATE path
        // is the editable `show_ship_milestone` chat card, not an approval.
        "set_ship_scope" => execute_set_ship_scope(&state, params),
        "ship_milestone_lifecycle" => execute_ship_milestone_lifecycle(&state, &app, params),
        // Phase G — project registry + background jobs.
        "register_project" => execute_register_project(&state, &app, params),
        "enqueue_dev_job" => execute_enqueue_dev_job(&state, &app, params),
        "enqueue_runner_task" => execute_enqueue_runner_task(&state, params),
        "open_test_env" => execute_open_test_env(&state, &app, params),
        "update_dev_goal" => execute_update_dev_goal(&state, params),
        // A revoked credential is re-consented in the operator's own browser,
        // so this executor writes nothing — it returns the client action that
        // opens the Vault with the credential focused and the reconnect armed.
        "reconnect_credential" => execute_reconnect_credential(&state, params),
        // Workstream 2 — apply one batch of Athena backlog verdicts. Created by
        // `dev_tools_athena_triage_batch`, not by Athena's own grammar; this arm
        // is the plain-Approvals door (the Backlog verdict card uses
        // `dev_tools_apply_triage_verdicts` for per-item overrides).
        "backlog_apply_triage" => execute_backlog_apply_triage(&state, params),
        // KPI layer — outcome steering on the user's behalf.
        "calibrate_kpi" => execute_calibrate_kpi(&state, params),
        "evaluate_kpi" => execute_evaluate_kpi(&state, params).await,
        "scan_kpis" => execute_scan_kpis(&state, &app, params),
        "propose_kpi" => execute_propose_kpi(&state, &app, params),
        "schedule_proactive" => execute_schedule_proactive(&state, params),
        // Phase J — Fleet integration.
        "fleet_send_input" => execute_fleet_send_input(&app, params),
        "fleet_broadcast" => execute_fleet_broadcast(params),
        "fleet_kill" => execute_fleet_kill(&app, params),
        "fleet_spawn" => execute_fleet_spawn(&app, params),
        "fleet_dispatch" => execute_fleet_dispatch(&app, params),
        // WP2 — Mastermind canvas actions. Thin slug-resolving wrappers over
        // the two executors above (plus the idea scanner); see
        // approval_exec_canvas.rs for why they are wrappers and not new
        // capability.
        "canvas_dispatch" => execute_canvas_dispatch(&state, &app, params),
        "canvas_group_dispatch" => execute_canvas_group_dispatch(&state, &app, params),
        "canvas_run_idea_scan" => execute_canvas_run_idea_scan(&state, &app, params).await,
        "fleet_intervene" => execute_fleet_intervene(&app, params),
        "fleet_redirect_op" => execute_fleet_redirect_op(&app, params),
        "fleet_wake" => execute_fleet_wake(&app, params).await,
        "fleet_resume" => execute_fleet_resume(&app, params).await,
        // DEV MODE — self-development loop. Gated on dev mode + a debug build
        // inside the executor itself (see approval_exec_dev.rs), which is what
        // bounds it on BOTH consent paths.
        "dev_improve" => {
            // `git worktree add` inside this executor is a blocking full
            // checkout; running it on the async dispatch thread froze the UI
            // on click. Offload to a blocking thread so approve returns fast.
            let app_bg = app.clone();
            let state_bg = state.inner().clone();
            let params_bg = (*params).clone();
            match tauri::async_runtime::spawn_blocking(move || {
                execute_dev_improve(&state_bg, &app_bg, &params_bg)
            })
            .await
            {
                Ok(r) => r,
                Err(e) => Err(AppError::Internal(format!(
                    "dev_improve: worktree task join failed: {e}"
                ))),
            }
        }
        "dev_merge" => execute_dev_merge(&state, params),
        // Phase C3 — Team assignment dispatch.
        "assign_team" => execute_assign_team(&state, &app, params).await,
        "analyze_fleet" => execute_analyze_fleet(&state, &app, params).await,
        "run_browser_test" => execute_run_browser_test(&state, &app, params),
        // Browser control (spark browser-control, WP3). Three ops behind ONE
        // rule: every write on a page is the operator's decision, and the
        // model never sees a credential value. `browser_act` performs one
        // gated page write through the same `policy::*` order `mcp.rs::gate`
        // walks; `browser_login` is executed BY Rust with the vault value;
        // `browser_request_site` is how an agent unblocks itself THROUGH the
        // operator rather than around them. See approval_exec_browser.rs.
        "browser_act" => execute_browser_act(&state, &app, approval_id, params).await,
        "browser_login" => execute_browser_login(&state, &app, params).await,
        "browser_request_site" => execute_browser_request_site(&state, params),
        // Team-channel orchestration (C2) — Athena posts into a team channel.
        "post_team_message" => execute_post_team_message(&state, params),
        // Night Shift's plan card, retired with its planning half (spark
        // app-standup). A card filed before the update still resolves, with a
        // message saying where the night is planned now; it starts nothing.
        "night_shift_execute_plan" => Ok(ExecuteResult::message(
            "Night Shift plans are retired, so this card starts nothing. Plan the night on the              Standup page (Companions > Athena > Standup): an armed standup queues night work              for tonight's start."
                .to_string(),
        )),
        // Skills op (approval_exec_knowledge.rs). `skill_sync` is pure file
        // ops between the workspace library and project copies; the read half
        // is the `describe_skill_fleet` READ_OP in the dispatcher.
        "skill_sync" => execute_skill_sync(&state, params),
        other => Err(AppError::Internal(format!(
            "approval `{approval_id}`: unknown action `{other}`"
        ))),
    }
}

#[tauri::command]
pub async fn companion_reject_action(
    state: State<'_, Arc<AppState>>,
    approval_id: String,
    reason: Option<String>,
) -> Result<ApprovalOutcome, AppError> {
    ipc_auth::require_auth(&state).await?;
    let (action, params) = load_pending(&state, &approval_id)?;
    reject_claimed(&state, approval_id, &action, &params, reason).await
}

/// Everything the Reject click does AFTER the row was claimed. Shared by the
/// Tauri command above and `approval_operator::operator_reject`.
pub(crate) async fn reject_claimed(
    state: &State<'_, Arc<AppState>>,
    approval_id: String,
    action: &str,
    params: &serde_json::Value,
    reason: Option<String>,
) -> Result<ApprovalOutcome, AppError> {
    finalize_approval(state, &approval_id, APPROVAL_STATUS_REJECTED)?;
    let reason = reason.unwrap_or_else(|| "no reason given".into());
    // KP bridge (WP3): tell the originating KP app its hire request was turned
    // down. Best-effort fire-and-forget — a dead KP app never blocks the reject.
    if action == "kp_hire_request" {
        notify_kp_lifecycle(params, "rejected", Some(reason.clone()), None);
    }
    let log = format!("[Athena action rejected] {action}\n\nReason: {reason}");
    log_action_episode(state, action, &log).await;
    Ok(ApprovalOutcome {
        id: approval_id,
        status: APPROVAL_STATUS_REJECTED.into(),
        message: reason,
        client_action: None,
    })
}

// ── helpers ─────────────────────────────────────────────────────────────

/// Why a row could not be claimed. Typed so the operator API can answer 404 /
/// 409 without reading error prose; [`load_pending`] maps it back onto the
/// exact errors the inbox has always shown.
#[derive(Debug)]
pub(crate) enum ClaimError {
    NotFound,
    /// Already decided or in flight — carries the row's current status.
    NotPending(String),
    /// Pending, but beyond the consent-freshness window.
    Expired,
    Corrupt(String),
    Store(AppError),
}

impl From<rusqlite::Error> for ClaimError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(e.into())
    }
}

/// Claim a pending approval: the atomic `pending` → `running` compare-and-swap
/// every decision path goes through (UI click, headless bridge, operator API).
/// Exactly one caller can win it; the loser gets `NotPending`.
pub(crate) fn claim_pending(
    user_db: &crate::db::UserDbPool,
    approval_id: &str,
) -> Result<(String, serde_json::Value), ClaimError> {
    let conn = user_db.get().map_err(|e| ClaimError::Store(e.into()))?;
    let row: Option<(String, String, bool)> = conn
        .query_row(
            "SELECT status, payload, created_at >= datetime('now', ?2)
             FROM companion_approval WHERE id = ?1",
            params![approval_id, APPROVAL_FRESHNESS_WINDOW],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? != 0,
                ))
            },
        )
        .optional()?;
    let (status, payload, fresh) = row.ok_or(ClaimError::NotFound)?;
    if status != "pending" {
        return Err(ClaimError::NotPending(status));
    }
    // Consent freshness: refuse to act on a stale approval whose target may no
    // longer exist. The user must re-issue the request.
    if !fresh {
        return Err(ClaimError::Expired);
    }
    let v: serde_json::Value = serde_json::from_str(&payload)
        .map_err(|e| ClaimError::Corrupt(format!("payload parse: {e}")))?;
    let action = v
        .get("action")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ClaimError::Corrupt("payload missing `action`".into()))?
        .to_string();
    let params = v.get("params").cloned().unwrap_or(serde_json::json!({}));
    let changed = conn.execute(
        "UPDATE companion_approval
         SET status = ?1
         WHERE id = ?2 AND status = 'pending'",
        params![APPROVAL_STATUS_RUNNING, approval_id],
    )?;
    if changed == 0 {
        let latest = conn
            .query_row(
                "SELECT status FROM companion_approval WHERE id = ?1",
                params![approval_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_else(|| "missing".to_string());
        return Err(ClaimError::NotPending(latest));
    }
    Ok((action, params))
}

pub(crate) fn load_pending(
    state: &State<'_, Arc<AppState>>,
    approval_id: &str,
) -> Result<(String, serde_json::Value), AppError> {
    claim_pending(&state.user_db, approval_id).map_err(|e| match e {
        ClaimError::NotFound => AppError::Internal(format!("approval `{approval_id}` not found")),
        ClaimError::NotPending(status) => AppError::Internal(format!(
            "approval `{approval_id}` is `{status}`, not pending"
        )),
        ClaimError::Expired => AppError::Validation(format!(
            "Approval `{approval_id}` has expired (pending beyond the consent-freshness window). Dismiss it and re-issue the request."
        )),
        ClaimError::Corrupt(m) => AppError::Internal(m),
        ClaimError::Store(e) => e,
    })
}

/// The `{decidedBy, decidedAt, decisionNote?}` merge patch a resolution writes
/// into the row's payload.
fn decision_patch(decider: &str, reason: Option<&str>) -> String {
    let mut patch = serde_json::json!({
        "decidedBy": decider,
        "decidedAt": chrono::Utc::now().to_rfc3339(),
    });
    if let (Some(r), Some(obj)) = (
        reason.filter(|r| !r.trim().is_empty()),
        patch.as_object_mut(),
    ) {
        obj.insert("decisionNote".into(), serde_json::Value::String(r.into()));
    }
    patch.to_string()
}

/// Resolve one row `from` -> `to`, stamping who decided and why. The compare
/// on `from` keeps it a CAS. An actor already recorded on the row (the
/// operator API, the headless bridge, the gig policy stamp theirs BEFORE they
/// finalize) is never overwritten, and an unparseable payload is left as is.
/// Returns the rows changed.
pub(crate) fn resolve_row(
    conn: &rusqlite::Connection,
    approval_id: &str,
    from: &str,
    to: &str,
    decider: &str,
    reason: Option<&str>,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE companion_approval
         SET status = ?1,
             resolved_at = datetime('now'),
             payload = CASE WHEN json_valid(payload)
                             AND json_extract(payload, '$.decidedBy') IS NULL
                            THEN json_patch(payload, ?5)
                            ELSE payload END
         WHERE id = ?2 AND status = ?3",
        params![
            to,
            approval_id,
            from,
            decider,
            decision_patch(decider, reason)
        ],
    )
}

/// Machine-side resolution of a still-`pending` row (a supersede or a GC): one
/// logged write, carrying the decider, the reason and `resolved_at`. Returns
/// whether the write landed.
pub(crate) fn resolve_pending_logged(
    pool: &crate::db::UserDbPool,
    what: &str,
    approval_id: &str,
    to: &str,
    decider: &str,
    reason: &str,
) -> bool {
    match pool.get().map_err(|e| e.to_string()).and_then(|conn| {
        resolve_row(
            &conn,
            approval_id,
            APPROVAL_STATUS_PENDING,
            to,
            decider,
            Some(reason),
        )
        .map_err(|e| e.to_string())
    }) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(
                approval_id = %approval_id,
                error = %e,
                "companion_approval write failed ({what}); row may stay pending"
            );
            false
        }
    }
}

/// Finalize a claimed row as a human click: the decider is `operator` unless
/// the path already stamped its own (operator API, headless bridge, policy).
pub(crate) fn finalize_approval(
    state: &State<'_, Arc<AppState>>,
    approval_id: &str,
    status: &str,
) -> Result<(), AppError> {
    finalize_approval_as(state, approval_id, status, DECIDER_OPERATOR)
}

pub(crate) fn finalize_approval_as(
    state: &State<'_, Arc<AppState>>,
    approval_id: &str,
    status: &str,
    decider: &str,
) -> Result<(), AppError> {
    let conn = state.user_db.get()?;
    let changed = resolve_row(
        &conn,
        approval_id,
        APPROVAL_STATUS_RUNNING,
        status,
        decider,
        None,
    )?;
    if changed == 0 {
        let latest = conn
            .query_row(
                "SELECT status FROM companion_approval WHERE id = ?1",
                params![approval_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_else(|| "missing".to_string());
        return Err(AppError::Internal(format!(
            "approval `{approval_id}` could not finalize from `{latest}` to `{status}`"
        )));
    }
    Ok(())
}

/// Recover approvals left `running` by an unclean shutdown.
///
/// `companion_approve_action` flips the row `pending` → `running` before it
/// awaits the executor; a crash / force-quit / kill (or an error between load
/// and finalize) between there and `finalize_approval` leaves it stuck at
/// `running` forever. `companion_list_pending_approvals` only shows `pending`,
/// so the user's consent decision silently vanishes with no card and no way to
/// retry — and no zombie sweep existed for this table (unlike executions/jobs).
///
/// Reset such rows back to `pending` so the decision resurfaces, and stamp
/// `interruptedAt` into the payload. A `running` row means the executor was
/// started: its side effect (a session spawned, a message sent, a hire made)
/// may already have happened, so the row must NOT come back as a clean
/// request. The stamp rides through [`pending_approval_rows`] to every list,
/// and the cards warn that approving again re-runs the action. The
/// consent-freshness window still gates whether it can be acted on. The
/// status stays `pending` (no new status value) so `claim_pending`'s
/// compare-and-swap and every existing reader stay untouched. A payload that
/// is not valid JSON is left as it is; the list already skips those rows.
/// Called once at startup. Returns the number of rows reset.
pub fn recover_interrupted_approvals(user_db: &crate::db::UserDbPool) -> Result<usize, AppError> {
    let conn = user_db.get()?;
    let reset = conn.execute(
        "UPDATE companion_approval
         SET status = ?1,
             payload = CASE WHEN json_valid(payload)
                            THEN json_set(payload, '$.' || ?3, datetime('now'))
                            ELSE payload END
         WHERE status = ?2",
        params![
            APPROVAL_STATUS_PENDING,
            APPROVAL_STATUS_RUNNING,
            INTERRUPTED_AT_KEY
        ],
    )?;
    // Same once-per-process call site: rows past the freshness window are
    // refused at act-time and hidden from the list, so they say so in the
    // table instead of staying `pending` forever. A failed sweep never fails
    // recovery.
    match expire_stale_approvals(&conn) {
        Ok(n) if n > 0 => tracing::info!(expired = n, "approvals: expired stale pending rows"),
        Err(e) => tracing::warn!(error = %e, "approvals: expiry sweep failed"),
        _ => {}
    }
    Ok(reset)
}

/// Write `expired` (decider `sweep`, with a reason and `resolved_at`) on every
/// `pending` row older than the consent-freshness window. Idempotent: an
/// already-expired row is not `pending`, so a second run changes nothing.
/// Existing resolved rows are never touched. Returns the rows expired.
pub fn expire_stale_approvals(conn: &rusqlite::Connection) -> Result<usize, AppError> {
    let patch = decision_patch(
        DECIDER_SWEEP,
        Some("pending beyond the consent-freshness window"),
    );
    let n = conn.execute(
        "UPDATE companion_approval
         SET status = ?1,
             resolved_at = datetime('now'),
             payload = CASE WHEN json_valid(payload)
                             AND json_extract(payload, '$.decidedBy') IS NULL
                            THEN json_patch(payload, ?4)
                            ELSE payload END
         WHERE status = ?2 AND created_at < datetime('now', ?3)",
        params![
            APPROVAL_STATUS_EXPIRED,
            APPROVAL_STATUS_PENDING,
            APPROVAL_FRESHNESS_WINDOW,
            patch
        ],
    )?;
    Ok(n)
}

/// Persist an action outcome as a system-role episode so future turns'
/// system prompt sees what happened. Best-effort — failures here just
/// mean the conversation transcript doesn't carry the action record.
pub(crate) async fn log_action_episode(
    state: &State<'_, Arc<AppState>>,
    action: &str,
    content: &str,
) {
    // Fleet actions (fleet_send_input / _broadcast / _kill / _intervene / …) are
    // operational keystrokes into a CLI the user is already watching on the grid —
    // their "approved & executed / failed" result is noise in the companion chat,
    // not a conversational turn. Trace for debugging; do NOT persist as a visible
    // episode. (User report: the Athena chat was overflowing with these.)
    if action.starts_with("fleet_") {
        tracing::debug!(
            action,
            "fleet action result not persisted to companion chat"
        );
        return;
    }
    let pool = &state.user_db;
    let log_result = {
        #[cfg(feature = "ml")]
        {
            match state.embedding_manager.as_ref() {
                Some(emb) => {
                    episodic::append_episode_and_embed(
                        pool,
                        emb,
                        DEFAULT_SESSION_ID,
                        EpisodeRole::System,
                        content,
                    )
                    .await
                }
                None => {
                    episodic::append_episode(pool, DEFAULT_SESSION_ID, EpisodeRole::System, content)
                }
            }
        }
        #[cfg(not(feature = "ml"))]
        {
            episodic::append_episode(pool, DEFAULT_SESSION_ID, EpisodeRole::System, content)
        }
    };
    if let Err(e) = log_result {
        tracing::warn!(error = %e, "companion: failed to log action episode");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(pool: &crate::db::UserDbPool, id: &str) -> Result<(), AppError> {
        crate::engine::management_api::insert_kp_hire_approval(
            pool,
            id,
            &serde_json::json!({"spec": {"name": "Gig specialist"}, "requestId": id}),
            "KP job 'x' requests an AI hire",
            None,
        )
    }

    fn listed(
        pool: &crate::db::UserDbPool,
        id: &str,
    ) -> Result<Option<PendingApprovalRow>, AppError> {
        Ok(pending_approval_rows(pool)?
            .into_iter()
            .find(|r| r.id == id))
    }

    /// The consent defect: a row left `running` by a crash came back as a
    /// clean pending card, and a second Approve ran the action again with no
    /// warning. It must come back marked interrupted.
    #[test]
    fn a_row_left_running_at_boot_is_listed_as_interrupted() -> Result<(), AppError> {
        let pool = crate::db::init_test_user_db()?;
        insert(&pool, "appr_crash")?;
        insert(&pool, "appr_clean")?;
        // The Approve click's claim: `pending` -> `running`, then the app dies.
        assert!(claim_pending(&pool, "appr_crash").is_ok(), "claimed");
        assert!(
            listed(&pool, "appr_crash")?.is_none(),
            "running is not listed"
        );

        let reset = recover_interrupted_approvals(&pool)?;
        assert_eq!(reset, 1, "only the running row is recovered");

        let crashed = listed(&pool, "appr_crash")?.expect("re-listed after recovery");
        assert!(
            crashed.interrupted_at.is_some(),
            "an interrupted row must carry its interrupted marker"
        );
        assert_eq!(
            crashed.action, "kp_hire_request",
            "payload survives the stamp"
        );
        assert_eq!(crashed.params["spec"]["name"], "Gig specialist");

        let clean = listed(&pool, "appr_clean")?.expect("clean row listed");
        assert!(
            clean.interrupted_at.is_none(),
            "a clean pending row is not marked"
        );

        // Approve still works on it: the operator decides, deliberately.
        assert!(
            claim_pending(&pool, "appr_crash").is_ok(),
            "re-run is claimable"
        );
        // A second boot with nothing running changes nothing.
        finalize_approval_for_test(&pool, "appr_crash")?;
        assert_eq!(recover_interrupted_approvals(&pool)?, 0);
        Ok(())
    }

    fn row(pool: &crate::db::UserDbPool, id: &str) -> (String, Option<String>, serde_json::Value) {
        let read = || -> Result<_, AppError> {
            Ok(pool.get()?.query_row(
                "SELECT status, resolved_at, payload FROM companion_approval WHERE id = ?1",
                params![id],
                |r| {
                    let payload: String = r.get(2)?;
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        serde_json::from_str(&payload).unwrap(),
                    ))
                },
            )?)
        };
        read().unwrap()
    }

    fn age(pool: &crate::db::UserDbPool, id: &str, modifier: &str) {
        let write = || -> Result<usize, AppError> {
            Ok(pool.get()?.execute(
                "UPDATE companion_approval SET created_at = datetime('now', ?2) WHERE id = ?1",
                params![id, modifier],
            )?)
        };
        write().unwrap();
    }

    #[test]
    fn a_click_finalize_records_the_operator_and_keeps_an_earlier_actor() -> Result<(), AppError> {
        let pool = crate::db::init_test_user_db()?;
        insert(&pool, "appr_click")?;
        insert(&pool, "appr_api")?;
        claim_pending(&pool, "appr_click").expect("claimed");
        claim_pending(&pool, "appr_api").expect("claimed");
        // The operator API stamps its own actor right after the claim.
        stamp_decision(&pool, "appr_api", "operator-api:key-1", None)?;
        for id in ["appr_click", "appr_api"] {
            let n = resolve_row(
                &*pool.get()?,
                id,
                APPROVAL_STATUS_RUNNING,
                APPROVAL_STATUS_APPROVED,
                DECIDER_OPERATOR,
                None,
            )?;
            assert_eq!(n, 1);
        }
        let (status, resolved_at, payload) = row(&pool, "appr_click");
        assert_eq!(status, "approved");
        assert!(resolved_at.is_some());
        assert_eq!(payload["decidedBy"], DECIDER_OPERATOR);
        assert!(payload["decidedAt"].is_string());
        assert_eq!(payload["action"], "kp_hire_request", "payload survives");
        let (_, _, api) = row(&pool, "appr_api");
        assert_eq!(api["decidedBy"], "operator-api:key-1", "never overwritten");
        Ok(())
    }

    #[test]
    fn a_machine_supersede_carries_decider_reason_and_resolved_at() -> Result<(), AppError> {
        let pool = crate::db::init_test_user_db()?;
        insert(&pool, "appr_sup")?;
        assert!(resolve_pending_logged(
            &pool,
            "test",
            "appr_sup",
            APPROVAL_STATUS_REJECTED,
            DECIDER_AUTOPILOT,
            "superseded: screen changed",
        ));
        let (status, resolved_at, payload) = row(&pool, "appr_sup");
        assert_eq!(status, "rejected");
        assert!(resolved_at.is_some(), "resolved_at is written");
        assert_eq!(payload["decidedBy"], DECIDER_AUTOPILOT);
        assert_eq!(payload["decisionNote"], "superseded: screen changed");
        Ok(())
    }

    #[test]
    fn the_sweep_expires_only_stale_pending_rows_and_is_idempotent() -> Result<(), AppError> {
        let pool = crate::db::init_test_user_db()?;
        insert(&pool, "appr_stale")?;
        insert(&pool, "appr_fresh")?;
        insert(&pool, "appr_done")?;
        age(&pool, "appr_stale", "-30 hours");
        claim_pending(&pool, "appr_done").expect("claimed");
        age(&pool, "appr_done", "-30 hours");
        resolve_row(
            &*pool.get()?,
            "appr_done",
            APPROVAL_STATUS_RUNNING,
            APPROVAL_STATUS_APPROVED,
            DECIDER_OPERATOR,
            None,
        )?;
        let before_done = row(&pool, "appr_done");

        assert_eq!(expire_stale_approvals(&*pool.get()?)?, 1);
        let (status, resolved_at, payload) = row(&pool, "appr_stale");
        assert_eq!(status, "expired");
        assert!(resolved_at.is_some());
        assert_eq!(payload["decidedBy"], DECIDER_SWEEP);
        assert!(payload["decisionNote"].is_string());
        assert_eq!(row(&pool, "appr_fresh").0, "pending", "fresh row untouched");
        assert_eq!(
            row(&pool, "appr_done"),
            before_done,
            "a resolved row is never rewritten"
        );

        // Second run: nothing left to expire, and the expired row is stable.
        let again = row(&pool, "appr_stale");
        assert_eq!(expire_stale_approvals(&*pool.get()?)?, 0);
        assert_eq!(row(&pool, "appr_stale"), again);
        // An expired row is not listed and cannot be claimed.
        assert!(listed(&pool, "appr_stale")?.is_none());
        assert!(matches!(
            claim_pending(&pool, "appr_stale"),
            Err(ClaimError::NotPending(s)) if s == "expired"
        ));
        Ok(())
    }

    #[test]
    fn boot_recovery_runs_the_sweep() -> Result<(), AppError> {
        let pool = crate::db::init_test_user_db()?;
        insert(&pool, "appr_old")?;
        age(&pool, "appr_old", "-2 days");
        assert_eq!(recover_interrupted_approvals(&pool)?, 0);
        assert_eq!(row(&pool, "appr_old").0, "expired");
        Ok(())
    }

    fn finalize_approval_for_test(pool: &crate::db::UserDbPool, id: &str) -> Result<(), AppError> {
        let conn = pool.get()?;
        let changed = conn.execute(
            "UPDATE companion_approval SET status = ?1 WHERE id = ?2 AND status = ?3",
            params![APPROVAL_STATUS_APPROVED, id, APPROVAL_STATUS_RUNNING],
        )?;
        assert_eq!(changed, 1, "the re-run row finalizes");
        Ok(())
    }
}
