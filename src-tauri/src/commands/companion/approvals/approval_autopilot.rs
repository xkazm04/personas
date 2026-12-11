//! `approval_autopilot` — part of the approval module family (split from the
//! former approvals.rs god file, 2026-07-24). Shared imports, status
//! consts and the Tauri-facing types live in `mod.rs`; siblings are
//! reachable through the parent's glob re-exports.

#[allow(unused_imports)]
use super::*;

// ── Autonomous mode: autoapprove ────────────────────────────────────────

/// Historical note (2026-08-10 — operator's explicit call, risk accepted).
///
/// This module used to carry `AUTOAPPROVE_ALLOWLIST`, a flat set of action
/// names that were allowed to auto-resolve under autonomous mode; everything
/// else parked as an approval card waiting for a click. That list is GONE.
///
/// The reasoning: autonomous mode IS the standing consent. A mode whose whole
/// promise is "act without asking me" that then files a card for two thirds of
/// what Athena proposes is not autonomous — it is a slower manual mode with
/// extra steps, and the operator ends up clicking a queue of cards for actions
/// he already blanket-authorised by flipping the toggle. So under autonomous
/// mode EVERY proposed action now fires. With the mode off, nothing here runs
/// at all (`session.rs` only calls into this path behind `if autonomous_mode`),
/// so the manual card flow is completely unchanged.
///
/// What still bounds an auto-fire — none of it may be weakened:
///   1. **The dispatcher's `ALLOWED_ACTIONS`** — an op Athena has no grammar
///      for never becomes an approval row in the first place. That, not this
///      module, is the capability boundary.
///   2. **`validate_fleet_cwd`** — every spawned process is confined to a
///      REGISTERED DEV PROJECT directory.
///   3. **The boldness dial** (`fleet_action_auto_fires`) plus the screen
///      re-check and the Athena-owned/resting guard on `fleet_kill` — kept
///      below verbatim. These gate actions that type into a LIVE terminal the
///      operator may be using, which is a different question from consent.
///   4. **Per-executor gates** — `dev_improve` still requires dev mode + a
///      debug build, `remote_instruct` still enforces its home-device rule
///      (its own arm below), write-capability connector calls still run the
///      connector's own checks.
///   5. **The editable in-chat plan card** (`show_fleet_plan`) remains the
///      correction path for anything beyond a one-liner.
///
/// Two consequences worth stating plainly rather than discovering later:
/// `backlog_apply_triage` can now apply up to 30 backlog verdicts (including
/// the reject arm's durable `constraint` memories) without a click, and
/// `use_connector` write capabilities (send an email, post a message) become
/// externally-visible actions with no human in between. Both were previously
/// held back on purpose. Turning autonomous mode OFF is the way to get those
/// clicks back.
///
/// ---
///
/// Resolve `approval` immediately — executes the action and transitions status
/// exactly the way `companion_approve_action` does on a user click, through the
/// same shared executor table (`execute_approval_action`). Returns `Ok(true)`
/// when the approval was auto-resolved (success OR failure), `Ok(false)` when
/// it was deliberately left pending for the user — which now happens only for
/// the fleet gates and the `remote_instruct` device rule below, never because
/// of an action's name.
///
/// Caller contract: only call this when autonomous mode is on (the
/// reviewer / autonomous chain already gated on the toggle; this helper
/// does NOT re-check it, so manual flows can't accidentally invoke
/// autoapprove behavior). Best-effort: a DB / executor failure surfaces
/// as an Err and the approval is left in 'running' status; the caller
/// can log + continue. Mirrors `companion_approve_action`'s structure
/// to keep the manual + auto paths in lockstep.
pub async fn auto_resolve_if_allowed(
    app: &tauri::AppHandle,
    approval: &crate::companion::dispatcher::CreatedApproval,
) -> Result<bool, AppError> {
    // Standup away rules (spark app-standup, WP3). While a standup is ARMED
    // the operator is away and the plan's away rules are his standing answer:
    // a parked class (money / data / schema / secrets / a push to a target he
    // did not name) never auto-fires here - it stays a pending card and the
    // gate records an `ask_parked` event the standup report lists with its
    // options. A delegated class records `ask_delegated` and falls through to
    // every rule below, unchanged. With no armed standup the gate writes
    // nothing and answers `NotArmed`, so this function is what it was. Runs
    // FIRST so no other arm (the device rule included) can fire around it.
    // Fail-closed: if the gate cannot tell whether a standup is armed, the
    // approval waits for a click rather than firing past a park check.
    {
        let gate_state = app.state::<Arc<AppState>>();
        let gate = crate::companion::standup::away_rules::gate_autopilot(
            &gate_state.user_db,
            &gate_state.db,
            &approval.id,
            &approval.action,
            &approval.params_json,
            &approval.rationale,
            chrono::Utc::now().timestamp_millis(),
        );
        // A parked or delegated gate wrote an event to the armed standup's
        // ledger: tell an open Standup page so the ask shows without a reload.
        if matches!(
            gate,
            Ok(crate::companion::standup::away_rules::ApprovalGate::Parked
                | crate::companion::standup::away_rules::ApprovalGate::Delegated)
        ) {
            crate::companion::standup::supervisor::notify_armed(app, &gate_state.user_db);
        }
        match gate {
            Ok(crate::companion::standup::away_rules::ApprovalGate::Parked) => return Ok(false),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    approval_id = %approval.id,
                    action = %approval.action,
                    error = %e,
                    "autonomous autoapprove deferred: standup away-rule check failed - left pending for a user click"
                );
                return Ok(false);
            }
        }
    }
    // The device ops (`remote_instruct`, `remote_fleet_dispatch`) carry a rule
    // the generic path cannot express: with the mode off they reach only the
    // HOME device, and refuse otherwise. Their own arm runs that rule and
    // returns before the generic path is reached. (Each executor re-checks it
    // too, so the manual click path is bound by the same rule.)
    if is_device_gated(&approval.action) {
        return auto_resolve_remote_instruct(app, approval).await;
    }
    // Browser page writes (spark browser-control, design decision Q4,
    // 2026-09-15): the operator chose "operator via orb, per action" over a
    // per-origin autonomy dial, so a click / fill / submit / page-tool call /
    // login / whitelist request on a real web app is NEVER auto-fired, not even
    // under autonomous mode. `Ok(false)` leaves the card pending on the orb.
    // Reads and in-Whitelist navigation are not approvals at all and never
    // reach this function. Revisit here, and only here, if a v2 autonomy dial
    // lands on `browser_sites`.
    if matches!(
        approval.action.as_str(),
        "browser_act" | "browser_login" | "browser_request_site"
    ) {
        return Ok(false);
    }
    // Re-authorizing a credential is never autonomous, for a reason that is not
    // the browser rule above but lands in the same place: the act itself is the
    // OPERATOR's. Approving `reconnect_credential` throws a provider consent
    // screen at whoever is in front of the machine, and under autonomous mode
    // that is frequently nobody — an auto-fired card would pop a browser window
    // at an empty chair, and a consent screen nobody answers is worse than a
    // card that waits. `Ok(false)` leaves it pending on the orb.
    if approval.action == "reconnect_credential" {
        return Ok(false);
    }
    // Athena-owned PTY guard — RELAXED (user policy, 2026-06-25). Previously a
    // `fleet_send_input` auto-fire was scoped to sessions Athena spawned herself,
    // so on a USER's CLI even a high-confidence answer was left pending. The user
    // explicitly wants autonomous Athena to ACT on their own fleet CLIs ("if
    // confident enough she should act"). Autonomous mode (this whole path only
    // runs under it) is the standing human consent, and the confidence gate below
    // keeps auto-fire to the genuinely-unambiguous; anything less still surfaces
    // as an orb consult. Targeting a dead/hallucinated session can't write
    // anything — `execute_fleet_send_input` fails closed when the PTY writer is
    // gone — so dropping the owner check doesn't widen real blast radius.
    // Cautious confidence gate (user policy "auto vs consult" = Cautious):
    // autonomous Athena only AUTO-fires a fleet_send_input she is highly
    // confident about. Medium / low / absent confidence is left PENDING
    // (`Ok(false)`) so the queued approval surfaces on the orb as a *consult*
    // and the user makes the call. Confidence is self-reported by Athena in the
    // proposal params (`confidence: "high" | "medium" | "low"` — see the
    // orchestration directive in `fleet_bridge::orchestrate_on_awaiting`);
    // anything other than an explicit "high" fails safe toward consulting — so
    // with the owner guard relaxed, confidence is now the sole gate on what
    // auto-fires vs. what surfaces as an orb consult.
    let state = app.state::<Arc<AppState>>();
    // ── The Athena grant (spark `monitor-companions`) ────────────────────
    //
    // Autonomous mode is no longer a GLOBAL switch over the whole fleet: it is
    // a grant scoped to the sessions the operator marked as Athena's — or that
    // she dispatched herself. The seven FLEET-SESSION actions in
    // `GRANT_SCOPED_FLEET_ACTIONS` additionally require that grant on their
    // target session. Every other action is untouched: browser ops, device
    // ops, `reconnect_credential`, `update_identity`, memory writes and the
    // connector calls all keep exactly the behaviour they had.
    //
    // The scoping rule has ONE definition — `FleetSessionInner::athena_flag_resolved`
    // (`commands::fleet::registry`) — reached here only through
    // `fleet_bridge::athena_grant_holds_for`. Nothing in this file compares an
    // origin token.
    //
    // Shape: this ANSWERS at the checkpoint (a withheld grant is a `deferred`
    // ledger row the operator can read back and a card still waiting on the
    // orb), it does not skip the checkpoint.
    let mut grant_decider: Option<&'static str> = None;
    if GRANT_SCOPED_FLEET_ACTIONS.contains(&approval.action.as_str()) {
        match fleet_target_session(&approval.params_json) {
            // Three of the seven name no session, because each is about to
            // CREATE the row: `fleet_spawn` and `fleet_dispatch` carry
            // `cwd`/`args`/`role_specs`, and `fleet_resume` carries `pid` +
            // `cwd` (it adopts an orphaned process). There is no row that
            // could hold a grant yet, so there is nothing here to ask. What
            // scopes the sessions they create is the persona-level
            // `athena_auto_flag`, stamped at session birth in
            // `commands::fleet::queue::stamp_athena_auto_flag`.
            FleetTarget::Unnamed => {}
            // Fail-closed, like every other fleet guard here: an id nothing in
            // the registry answers to holds no grant.
            FleetTarget::Named { resolved } => {
                let granted = resolved
                    .as_deref()
                    .is_some_and(crate::commands::companion::fleet_bridge::athena_grant_holds_for);
                if !granted {
                    tracing::info!(
                        approval_id = %approval.id,
                        action = %approval.action,
                        "autonomous autoapprove deferred: Athena holds no grant on the target session — left pending for a user click"
                    );
                    record_fleet_decision(
                        &state.db,
                        &approval.action,
                        &approval.params_json,
                        "deferred",
                        Some(GRANT_WITHHELD_REASON),
                    );
                    return Ok(false);
                }
                grant_decider = Some(ATHENA_GRANT_DECIDER);
            }
        }
    }
    // The four kinds the seven above did not cover (2026-12-11 security fix):
    // `fleet_broadcast` and `fleet_redirect_op` write into SEVERAL sessions at
    // once and name them only indirectly (a target class / an operation), so
    // the grant must hold for EVERY session they will write into; one
    // ungranted target defers the whole action, the same way a withheld grant
    // defers the seven. `canvas_dispatch` / `canvas_group_dispatch` wrap
    // `execute_fleet_spawn` / `execute_fleet_dispatch`: they CREATE their
    // sessions (nothing to grant yet; the wrapped executors stamp the Athena
    // origin at birth) and so go through the same boldness bar as the kinds
    // they wrap, below. The rule is not restated: `athena_grant_holds_in` is
    // the one definition, fed by the live registry snapshot.
    if MULTI_TARGET_FLEET_ACTIONS.contains(&approval.action.as_str()) {
        let params_value: serde_json::Value = serde_json::from_str(&approval.params_json)
            .unwrap_or_else(|e| {
                tracing::warn!(
                    action = %approval.action,
                    error = %e,
                    "autopilot: multi-target params_json is not valid JSON; grant check sees null"
                );
                serde_json::Value::Null
            });
        let sessions = crate::commands::fleet::registry::registry().list_dto();
        if multi_target_grant_withheld(&approval.action, &params_value, &sessions, &|op_id| {
            crate::companion::orchestration::operative_memory::memory().op_active_sessions(op_id)
        }) {
            tracing::info!(
                approval_id = %approval.id,
                action = %approval.action,
                "autonomous autoapprove deferred: Athena holds no grant on every target session — left pending for a user click"
            );
            record_fleet_decision(
                &state.db,
                &approval.action,
                &approval.params_json,
                "deferred",
                Some(GRANT_WITHHELD_REASON),
            );
            return Ok(false);
        }
        grant_decider = Some(ATHENA_GRANT_DECIDER);
    }
    // Both the screen-driving fleet actions share the confidence gate: they carry
    // `session_id` / `confidence` / `decision_class` and type into a live PTY, so
    // the boldness dial + execution-time screen re-check apply identically.
    // `fleet_send_input` (answer an AwaitingInput prompt) and `fleet_intervene`
    // (Phase 3b — unblock a stuck session) go through the same bar.
    if matches!(
        approval.action.as_str(),
        "fleet_send_input" | "fleet_intervene"
    ) {
        // Phase 2: the boldness dial + Athena's `decision_class` + `confidence`
        // together decide auto-fire vs orb consult (was: high-confidence only).
        let boldness = crate::commands::companion::chat::fleet_boldness(&state.db);
        if !fleet_action_auto_fires(&approval.params_json, boldness) {
            tracing::info!(
                approval_id = %approval.id,
                action = %approval.action,
                boldness = boldness.as_str(),
                "autonomous autoapprove deferred: fleet action below the boldness × class × confidence bar — left pending as an orb consult"
            );
            record_fleet_decision(
                &state.db,
                &approval.action,
                &approval.params_json,
                "deferred",
                Some("below_confidence_bar"),
            );
            escalate_fleet_consult(app, &approval.params_json);
            return Ok(false);
        }
        // Phase 2.4 execution-time re-check: `confidence` is uncalibrated and a
        // live CLI screen can move between reasoning and firing. If the session's
        // screen changed since Athena reasoned on it, defer rather than type into
        // a now-different prompt. Runs BEFORE the pending→running transition below,
        // so a deferred row stays a pending consult on the orb.
        if let Some(sid) = serde_json::from_str::<serde_json::Value>(&approval.params_json)
            .ok()
            .as_ref()
            .and_then(|v| v.get("session_id"))
            .and_then(|v| v.as_str())
        {
            if crate::commands::companion::fleet_bridge::screen_matches_last_decision(sid)
                == Some(false)
            {
                // The prompt she reasoned about is GONE — typing her answer
                // into whatever replaced it would be wrong, but parking the
                // proposal as a consult stranded sessions "awaiting input"
                // under autonomous mode. Supersede the stale proposal and
                // reassess the FRESH screen instead: reject this approval,
                // clear the throttle/dedupe, and wake her again right now.
                tracing::info!(
                    approval_id = %approval.id,
                    session_id = %sid,
                    "autonomous autoapprove: screen changed since Athena reasoned — superseding the proposal and reassessing the fresh screen"
                );
                record_fleet_decision(
                    &state.db,
                    &approval.action,
                    &approval.params_json,
                    "deferred",
                    Some("screen_changed"),
                );
                resolve_pending_logged(
                    &state.user_db,
                    "supersede stale-screen proposal",
                    &approval.id,
                    APPROVAL_STATUS_REJECTED,
                    DECIDER_AUTOPILOT,
                    "superseded: the screen changed since Athena reasoned",
                );
                crate::commands::companion::fleet_bridge::force_reassess(app, &state, sid);
                return Ok(true);
            }
        }
    } else if approval.action.as_str() == "fleet_kill" {
        // Autonomous close-out of a session that is NOT actively working.
        // Two-part gate:
        // (1) the same boldness × class × confidence bar as the other fleet
        //     actions (a bare `fleet_kill` carries no confidence, so under
        //     Cautious/Balanced it always defers to a consult; Bold fires);
        // (2) a HARD structural guard the dial can't relax — the target must
        //     resolve (either id form) and be resting in a
        //     not-actively-working state (`fleet_kill_state_is_closable`:
        //     Finished / Idle / Stale / Hibernated — which also covers
        //     rehydrated dead tombstones, restored as Stale). Never auto-kill
        //     a Running / AwaitingInput / Spawning session.
        //
        // OWNERSHIP MOVED, 2026-10-04 (spark `monitor-companions`). This arm
        // used to add `registry.is_athena_owned(fid)` — a NAME-prefix sentinel
        // ("does the visible name start with `athena`?"). It answered the same
        // question the grant now answers, worse: a user can rename any session
        // `athena-mine` and pass it, while a session the operator deliberately
        // handed Athena fails it. The grant gate above is the one owner of
        // "may Athena act on this session", it is strictly stronger for every
        // session Athena spawned herself (both spawn paths stamp
        // `DispatchOrigin::Athena`, whose token the resolver folds in), and it
        // runs on EVERY grant-scoped fleet action rather than on this one.
        // `is_athena_owned` survives for its two other, genuinely different
        // callers (`persist`, the completion-policy read in `fleet_bridge`);
        // it is no longer an authorization gate here.
        let boldness = crate::commands::companion::chat::fleet_boldness(&state.db);
        if !fleet_action_auto_fires(&approval.params_json, boldness) {
            record_fleet_decision(
                &state.db,
                &approval.action,
                &approval.params_json,
                "deferred",
                Some("below_confidence_bar"),
            );
            return Ok(false);
        }
        let registry = crate::commands::fleet::registry::registry();
        let resolved = serde_json::from_str::<serde_json::Value>(&approval.params_json)
            .ok()
            .as_ref()
            .and_then(|v| v.get("session_id"))
            .and_then(|v| v.as_str())
            .and_then(|sid| registry.resolve_session_id(sid));
        let safe_to_close = resolved
            .as_deref()
            .is_some_and(|fid| fleet_kill_state_is_closable(registry.session_state(fid)));
        if !safe_to_close {
            tracing::info!(
                approval_id = %approval.id,
                "autonomous autoapprove deferred: fleet_kill target is not a resting (Finished/Idle/Stale/Hibernated) session — left pending for a user click"
            );
            record_fleet_decision(
                &state.db,
                &approval.action,
                &approval.params_json,
                "deferred",
                Some("kill_target_not_done"),
            );
            return Ok(false);
        }
    } else if BOLDNESS_BAR_ONLY_ACTIONS.contains(&approval.action.as_str()) {
        // Recovery actions (Phase 4) and the session-STARTING actions (WP2:
        // `fleet_spawn` / `fleet_dispatch`): same boldness × class × confidence
        // bar, but NO screen re-check — there is no live prompt that could have
        // drifted (the target is hibernated, orphaned, or does not exist yet).
        let boldness = crate::commands::companion::chat::fleet_boldness(&state.db);
        if !fleet_action_auto_fires(&approval.params_json, boldness) {
            tracing::info!(
                approval_id = %approval.id,
                action = %approval.action,
                boldness = boldness.as_str(),
                "autonomous autoapprove deferred: recovery action below the boldness × class × confidence bar — left pending as an orb consult"
            );
            record_fleet_decision(
                &state.db,
                &approval.action,
                &approval.params_json,
                "deferred",
                Some("below_confidence_bar"),
            );
            return Ok(false);
        }
    }
    // Same atomic pending→running transition the manual path uses.
    let (action, params) = load_pending(&state, &approval.id)?;
    // ONE executor table, shared with the manual click path — autonomous mode
    // decides WHETHER a human approves, never WHAT an action is allowed to do.
    // (Owner re-check removed with the propose-time guard above — autonomous +
    // high-confidence may now drive a user's own CLI. `execute_fleet_send_input`
    // still fails closed if the target session id doesn't resolve to a live PTY
    // writer, so a hallucinated/stale id writes nothing. The fleet spawn/dispatch
    // executors run `validate_fleet_cwd` on every cwd before any process starts,
    // so an auto-fire still cannot leave the registered projects.)
    let exec_result =
        execute_approval_action(state.clone(), app.clone(), &approval.id, &action, &params).await;
    // The persisted episode is what renders in the companion chat, so it carries
    // the plain, humanized result on its own — no `[... conservative policy] <op>`
    // machine prefix, no raw op name. Developer detail (op name, error) goes to the
    // trace below, not to the user.
    let (status_text, embedder_log, client_action) = match exec_result {
        Ok(r) => (APPROVAL_STATUS_APPROVED, r.message, r.client_action),
        Err(e) => {
            tracing::warn!(action = %action, error = %e, "companion: auto-approved action failed");
            (
                APPROVAL_STATUS_APPROVED_FAILED,
                format!("Sorry, I couldn't finish that automatically. ({e})"),
                None,
            )
        }
    };
    finalize_approval_as(&state, &approval.id, status_text, DECIDER_AUTOPILOT)?;
    log_action_episode(&state, &action, &embedder_log).await;

    // With no card there is no `companion_approve_action` return value for the
    // frontend to read the follow-up off, so a UI-side `ClientAction` (route
    // switch, persona prefill, open a test env) would be silently dropped —
    // the action would "succeed" and nothing would happen on screen. Emit it
    // instead; `useAthenaChatNavigation` applies the identical dispatch.
    if let Some(ca) = client_action.as_ref() {
        if let Err(e) = app.emit(crate::companion::session::CLIENT_ACTION_EVENT, ca) {
            tracing::warn!(error = %e, "companion: client-action event emit failed");
        }
    }

    // Phase 5a — stamp the durable decision ledger for fleet actions (audit + the
    // cross-restart auto-fire dedupe read by `orchestrate_session`). Guarded to
    // `fleet_` so non-fleet auto-approvals (write_fact, …) don't land in it.
    if action.starts_with("fleet_") {
        let outcome = if status_text == APPROVAL_STATUS_APPROVED {
            "auto_fired"
        } else {
            "auto_failed"
        };
        // "Ungated is not unrecorded": when the grant is what let this action
        // through without a click, the ledger row NAMES it as the decider.
        record_fleet_decision_with_decider(
            &state.db,
            &action,
            &approval.params_json,
            outcome,
            None,
            grant_decider,
        );
        // Her assessment RESOLVED (typed or failed to type) — drop the
        // "Athena's on it" window now instead of letting it lapse; the typed
        // input's own hooks (UserPromptSubmit → Running) drive the state next.
        if let Some(sid) = serde_json::from_str::<serde_json::Value>(&approval.params_json)
            .ok()
            .as_ref()
            .and_then(|v| v.get("session_id"))
            .and_then(|v| v.as_str())
        {
            crate::commands::companion::fleet_bridge::resolve_athena_assessment(app, sid, None);
        }
    }

    // Notify-only orb indicator (user policy "safety net" = Notify only): when a
    // fleet action auto-fired successfully, tell the orb what Athena just did so
    // the user sees the hands-off action without having to watch the grid. Purely
    // informational — no undo (the user opted out of an undo window).
    if matches!(action.as_str(), "fleet_send_input" | "fleet_intervene")
        && status_text == APPROVAL_STATUS_APPROVED
    {
        emit_fleet_auto_decided(app, &params);
    }
    Ok(true)
}

/// Phase 5a — stamp the durable fleet-decision ledger for a fleet action.
/// Best-effort: a ledger miss never affects the decision. Pulls session_id /
/// confidence / decision_class / rationale from the approval params, and the
/// screen-hash + stable conversation id from `fleet_bridge` / the registry.
/// `outcome` is `"auto_fired"` | `"auto_failed"` | `"deferred"`; `defer_reason`
/// explains a defer.
/// A fleet PTY-write proposal was left pending as a consult — make the TARGET
/// SESSION say so. The orb bubble alone was missable; the session is what the
/// operator watches, so it escalates to a visible `AwaitingInput` with the
/// proposal in the reason (which also clears the masking "Athena's on it"
/// window). Recovery actions (`fleet_wake`/`fleet_resume`) don't come through
/// here — their targets are hibernated/orphaned rows with nothing to escalate.
pub(crate) fn escalate_fleet_consult(app: &tauri::AppHandle, params_json: &str) {
    let v: serde_json::Value = serde_json::from_str(params_json).unwrap_or(serde_json::Value::Null);
    let Some(sid) = v.get("session_id").and_then(|x| x.as_str()) else {
        return;
    };
    let proposal = v
        .get("text")
        .or_else(|| v.get("message"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let capped: String = proposal.chars().take(120).collect();
    let reason = if capped.is_empty() {
        "Athena needs your review — approve or reject her proposal on the tile".to_string()
    } else {
        format!(
            "Athena needs your review — she proposes: {capped}{}",
            if proposal.chars().count() > 120 {
                "…"
            } else {
                ""
            }
        )
    };
    crate::commands::companion::fleet_bridge::resolve_athena_assessment(app, sid, Some(&reason));
}

/// The fleet-session actions the Athena grant scopes. Everything NOT on this
/// list keeps the behaviour it had before the grant existed.
pub(crate) const GRANT_SCOPED_FLEET_ACTIONS: &[&str] = &[
    "fleet_send_input",
    "fleet_intervene",
    "fleet_kill",
    "fleet_wake",
    "fleet_resume",
    "fleet_spawn",
    "fleet_dispatch",
];

/// Fleet actions that write into several sessions chosen indirectly: the grant
/// must hold for every one of them before autonomous mode may fire.
pub(crate) const MULTI_TARGET_FLEET_ACTIONS: &[&str] = &["fleet_broadcast", "fleet_redirect_op"];

/// Actions that pass only the boldness x class x confidence bar (no screen
/// re-check: there is no single live prompt that could drift). The recovery
/// and session-creating fleet kinds, plus the canvas dispatches that wrap
/// `execute_fleet_spawn` / `execute_fleet_dispatch`, and the two multi-target
/// writers once their grant check has passed.
pub(crate) const BOLDNESS_BAR_ONLY_ACTIONS: &[&str] = &[
    "fleet_wake",
    "fleet_resume",
    "fleet_spawn",
    "fleet_dispatch",
    "fleet_broadcast",
    "fleet_redirect_op",
    "canvas_dispatch",
    "canvas_group_dispatch",
];

/// True when `action` (a [`MULTI_TARGET_FLEET_ACTIONS`] kind) would write into
/// at least one session the Athena grant does not cover. Targets are resolved
/// exactly as the executor resolves them (`broadcast_target_ids` for a
/// broadcast, the operation's active sessions for a redirect). FAIL CLOSED: a
/// broadcast whose targets cannot be resolved, or a redirect with no usable
/// `op_id`, is withheld (deferred to the operator); only an op that genuinely
/// has zero active sessions passes, since it writes nowhere. Pure over its
/// inputs so the verdict is testable without a registry.
pub(crate) fn multi_target_grant_withheld(
    action: &str,
    params: &serde_json::Value,
    sessions: &[crate::commands::fleet::types::FleetSession],
    op_sessions: &dyn Fn(&str) -> Vec<String>,
) -> bool {
    let targets: Vec<String> = match action {
        "fleet_broadcast" => match broadcast_target_ids(params, sessions) {
            Ok(t) => t,
            Err(_) => return true,
        },
        "fleet_redirect_op" => match params
            .get("op_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(op_id) => op_sessions(op_id),
            None => return true,
        },
        _ => Vec::new(),
    };
    targets
        .iter()
        .any(|id| !crate::commands::companion::fleet_bridge::athena_grant_holds_in(sessions, id))
}

/// What the ledger row calls the decider when the grant is what let an action
/// fire with no click. Recorded in `rationale`, the same column
/// `commands::fleet::companion_api::audit` uses to name a remote device as the
/// decider of a remote act — one existing convention, not a second one.
pub(crate) const ATHENA_GRANT_DECIDER: &str = "athena_flag grant";

/// `defer_reason` for an action withheld because Athena holds no grant on its
/// target session.
pub(crate) const GRANT_WITHHELD_REASON: &str = "session_not_athena_flagged";

/// What an approval's params say about its target fleet session.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FleetTarget {
    /// No `session_id` in the params. The action is about to CREATE its
    /// session (`fleet_spawn` / `fleet_dispatch`), so no row holds a grant.
    Unnamed,
    /// A `session_id` was named; `resolved` is the registry's own id for it
    /// (callers may pass either id form), `None` when nothing answers to it.
    Named { resolved: Option<String> },
}

/// The `session_id` an approval's params name, if any. Pure — split out from
/// the registry lookup so the parse itself is testable.
pub(crate) fn named_session_id(params_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(params_json).ok()?;
    let raw = v.get("session_id")?.as_str()?.trim();
    (!raw.is_empty()).then(|| raw.to_string())
}

/// Resolve an approval's target session against the live registry.
fn fleet_target_session(params_json: &str) -> FleetTarget {
    match named_session_id(params_json) {
        None => FleetTarget::Unnamed,
        Some(raw) => FleetTarget::Named {
            resolved: crate::commands::fleet::registry::registry().resolve_session_id(&raw),
        },
    }
}

pub(crate) fn record_fleet_decision(
    db: &crate::db::DbPool,
    action: &str,
    params_json: &str,
    outcome: &str,
    defer_reason: Option<&str>,
) {
    record_fleet_decision_with_decider(db, action, params_json, outcome, defer_reason, None);
}

/// As [`record_fleet_decision`], plus the name of the POLICY that decided —
/// for an action nobody clicked. `decider` is folded into the row's
/// `rationale` (`"<decider>: <Athena's own rationale>"`), which is where this
/// ledger already records a non-human decider.
pub(crate) fn record_fleet_decision_with_decider(
    db: &crate::db::DbPool,
    action: &str,
    params_json: &str,
    outcome: &str,
    defer_reason: Option<&str>,
    decider: Option<&str>,
) {
    let v: serde_json::Value = serde_json::from_str(params_json).unwrap_or(serde_json::Value::Null);
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let session_id = get("session_id").unwrap_or_default();

    // Debug-log tap. This fn is the single choke point every fleet verdict
    // passes through — auto-fired, auto-failed, and both defer reasons — so one
    // tap here covers Athena's whole decision surface. Records what she decided
    // and what she typed; never the terminal screen she read (see debug_log).
    if crate::commands::fleet::debug_log::is_armed() && !session_id.is_empty() {
        let mut extra: Vec<(&str, String)> = Vec::new();
        if let Some(text) = get("text").or_else(|| get("message")) {
            extra.push(("sent", text));
        }
        if let Some(why) = get("rationale") {
            extra.push(("why", why));
        }
        crate::commands::fleet::debug_log::athena_with(
            &session_id,
            &format!("decision {}", outcome.to_uppercase()),
            &format!(
                "action={action} class={} conf={}{}",
                get("decision_class").unwrap_or_else(|| "?".into()),
                get("confidence").unwrap_or_else(|| "?".into()),
                defer_reason
                    .map(|r| format!(" reason={r}"))
                    .unwrap_or_default(),
            ),
            &extra,
        );
    }

    let screen_hash =
        crate::commands::companion::fleet_bridge::recorded_decision_hash_hex(&session_id)
            .unwrap_or_default();
    let claude_session_id =
        crate::commands::companion::fleet_bridge::claude_session_id_for(&session_id);
    crate::db::repos::fleet_decisions::record(
        db,
        &crate::db::repos::fleet_decisions::FleetDecisionInsert {
            session_id,
            claude_session_id,
            screen_hash,
            action: action.to_string(),
            outcome: outcome.to_string(),
            confidence: get("confidence"),
            decision_class: get("decision_class"),
            defer_reason: defer_reason.map(str::to_string),
            rationale: rationale_with_decider(decider, get("rationale")),
        },
    );
}

/// Compose the ledger's `rationale` so a policy-decided action names its
/// decider without losing Athena's own words.
pub(crate) fn rationale_with_decider(
    decider: Option<&str>,
    rationale: Option<String>,
) -> Option<String> {
    match (decider, rationale) {
        (Some(d), Some(r)) => Some(format!("{d}: {r}")),
        (Some(d), None) => Some(d.to_string()),
        (None, r) => r,
    }
}

/// Emit the `athena://fleet/auto-decided` event the orb listens for to flash a
/// brief "Athena → <project>: <text>" notice. Best-effort: a missing field or a
/// failed emit just means no notice. The session's project label is looked up
/// from the live registry so the notice names the project, not a raw UUID.
pub(crate) fn emit_fleet_auto_decided(app: &tauri::AppHandle, params: &serde_json::Value) {
    let session_id = params
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // `fleet_send_input` carries `text`; `fleet_intervene` carries `message` —
    // surface whichever is present so both auto-fires flash on the orb.
    let text = params
        .get("text")
        .or_else(|| params.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if session_id.is_empty() {
        return;
    }
    let project_label = crate::commands::fleet::registry::registry()
        .lookup_meta(session_id)
        .map(|(label, _cwd)| label)
        .unwrap_or_default();
    let _ = app.emit(
        crate::engine::event_registry::event_name::FLEET_AUTO_DECIDED,
        serde_json::json!({
            "sessionId": session_id,
            "projectLabel": project_label,
            "text": text,
        }),
    );
}

// ── auto-reaction after an approved action ───────────────────────────────

/// Actions whose entire effect is opening a screen / prefilling a form — a
/// spoken reaction would just be noise. `open_route` / `open_lab` are auto-fired
/// by the dispatcher and never reach this executor, but naming them documents
/// the contract; `prefill_persona_create` reaches here (the user approves it),
/// so it's listed explicitly to stay quiet.
pub(crate) const NAVIGATION_ONLY_ACTIONS: &[&str] =
    &["open_route", "open_lab", "prefill_persona_create"];

/// Actions that ALREADY spawn their OWN follow-up reasoning turn into the chat
/// (`analyze_fleet` → fleet analysis, `run_browser_test` → the browser-test
/// turn). Their `ExecuteResult` message is just a "started — I'll report back
/// here" acknowledgment; the substantive reply arrives as the turn they spawned,
/// so a canned reaction on top would double up.
pub(crate) const SELF_NARRATING_ACTIONS: &[&str] = &["analyze_fleet", "run_browser_test"];

/// Whether an approved action should get an automatic Athena reaction turn.
/// Lenient by design — the rule is "better one more message than none", so the
/// default is to react. Skips ONLY: (1) `fleet_*` — already excluded from the
/// companion chat entirely (see `log_action_episode`'s early return); (2) the
/// explicit navigation-only / prefill list (opening a screen isn't chat-worthy);
/// (3) self-narrating actions that spawn their own reply turn (reacting would
/// double up). Everything else — memory writes, `resolve_human_review`,
/// `use_connector`, `run_arena`, and actions that merely also carry a
/// `client_action` — reacts.
pub(crate) fn should_react_to_action(action: &str, client_action: Option<&ClientAction>) -> bool {
    if action.starts_with("fleet_") {
        return false;
    }
    if NAVIGATION_ONLY_ACTIONS.contains(&action) || SELF_NARRATING_ACTIONS.contains(&action) {
        return false;
    }
    // Lenient on purpose (Michal: "better one more message than none"): an action
    // that also carries a `client_action` still did real work — a run started, a
    // persona prefilled — so a brief reply beats silence. Only the explicit
    // fleet / navigation / self-narrating lists above stay quiet.
    let _ = client_action;
    true
}

/// After an approved action executes successfully, spawn ONE brief
/// system-initiated Athena turn into the MAIN chat thread so the user gets a
/// response without re-initiating (the reported gap: clicking Approve executed
/// the action + logged a flat "Saved that to memory." line, but Athena never
/// reacted). Rides the same fire-and-forget proactive-turn machinery the
/// scheduler uses — it streams into the panel via `companion://stream` and
/// persists as a hidden `[proactive: action_reaction]` System opener + one
/// assistant reply, landing right after the outcome episode in
/// `DEFAULT_SESSION_ID`.
///
/// Loop-safe: the reaction is a normal assistant turn, NOT an approval, so it
/// can't re-enter `companion_approve_action`; and if its reply proposes a new
/// action, that surfaces as a fresh approval card (a deliberate new user
/// decision), never an auto-reaction. The skip filter keeps it off fleet /
/// navigation / self-narrating actions.
pub(crate) fn spawn_action_reaction(
    app: &tauri::AppHandle,
    state: &State<'_, Arc<AppState>>,
    action: &str,
    outcome_message: &str,
    client_action: Option<&ClientAction>,
) {
    if !should_react_to_action(action, client_action) {
        return;
    }
    // Internal directive to Athena (not UI chrome) — no i18n needed.
    let directive = format!(
        "You just carried out an action the user approved: `{action}`.\n\
         Outcome: {outcome}\n\n\
         Respond with ONE short reaction (1–2 sentences), in your own voice, acknowledging what \
         just happened — and offer a next step ONLY if one is genuinely useful. Don't restate the \
         outcome verbatim, don't propose or take another action, and don't ask the user to do \
         anything unless it clearly helps. This is just so they get a reply instead of silence.",
        action = action,
        outcome = outcome_message.trim(),
    );
    crate::companion::session::spawn_proactive_turn_in(
        app.clone(),
        Arc::new(state.user_db.clone()),
        Arc::new(state.db.clone()),
        #[cfg(feature = "ml")]
        state.embedding_manager.clone(),
        "action_reaction".to_string(),
        Some(action.to_string()),
        directive,
        DEFAULT_SESSION_ID.to_string(),
    );
}

// ── Phase J — Fleet dispatcher executors ────────────────────────────
//
// All four hit the fleet's in-process registry directly; no IPC
// roundtrip. Each returns a human-readable message that lands as a
// system episode so Athena can quote it on the next turn.

/// The structural half of the autonomous `fleet_kill` gate: which session
/// states count as "not actively working" and may be auto-closed (given the
/// target is also Athena-owned). `Finished`/`Idle` are the classic done
/// states; `Stale`/`Hibernated` cover parked sessions and dead tombstones
/// rehydrated after a restart (which restore as Stale, or Hibernated if they
/// slept). A `Running`/`Spawning` session is working and an `AwaitingInput`
/// one needs the USER — neither is ever auto-killed. `None` (unknown id)
/// fails closed.
pub(crate) fn fleet_kill_state_is_closable(
    state: Option<crate::commands::fleet::types::FleetSessionState>,
) -> bool {
    use crate::commands::fleet::types::FleetSessionState;
    matches!(
        state,
        Some(
            FleetSessionState::Finished
                | FleetSessionState::Idle
                | FleetSessionState::Stale
                | FleetSessionState::Hibernated
        )
    )
}

/// Whether a screen-driving fleet proposal (`fleet_send_input` / `fleet_intervene`)
/// self-reports HIGH confidence — the strictest rung of the autonomous autoapprove
/// gate. Only an explicit `"high"` lets Athena act unsupervised at every dial;
/// `"medium"` / `"low"` / missing / unrecognized defer to the dial×class matrix or
/// a user consult. Case-insensitive and whitespace-tolerant; fails safe to `false`.
pub(crate) fn fleet_action_is_high_confidence(params_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(params_json)
        .ok()
        .as_ref()
        .and_then(|v| v.get("confidence"))
        .and_then(|c| c.as_str())
        .map(|c| c.trim().eq_ignore_ascii_case("high"))
        .unwrap_or(false)
}

/// Phase 2 gate — whether a screen-driving fleet proposal (`fleet_send_input` or,
/// since Phase 3b, `fleet_intervene`) auto-fires under the current boldness dial,
/// from its self-reported `confidence` + `decision_class`. The logic is
/// action-agnostic: both carry the same params and the same auto-fire semantics.
/// `high` always fires; `low` / missing / unknown never fire; `medium` fires
/// only for the class/dial combinations below. A missing/unknown
/// `decision_class` is treated as the stricter `choice` (fail safe → consult).
///
/// ```text
///   dial       drive_forward    choice
///   cautious   high             high
///   balanced   high|medium      high
///   bold       high|medium      high|medium
/// ```
pub(crate) fn fleet_action_auto_fires(
    params_json: &str,
    boldness: crate::commands::companion::chat::FleetBoldness,
) -> bool {
    use crate::commands::companion::chat::FleetBoldness;
    // High confidence auto-fires at every dial, both classes.
    if fleet_action_is_high_confidence(params_json) {
        return true;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(params_json) else {
        return false;
    };
    // Bold (the default) is now FULL-AUTO: in autonomous mode every proposal
    // fires, low/missing confidence included — the user's explicit call
    // (2026-07-24): loosen the boundaries even if experimental; she should
    // react in any terminal requiring her attention. A wrong keystroke into a
    // CLI is recoverable; a fleet parked on consults is not autonomous. Her
    // stated confidence still lands in the decision ledger + debug log, so the
    // policy can be re-tightened from data. Cautious/Balanced keep their
    // pre-2026-07-24 meaning for users who want the gate back.
    if matches!(boldness, FleetBoldness::Bold) {
        return true;
    }
    // Only "medium" can still qualify; low / missing / unknown → consult.
    let is_medium = v
        .get("confidence")
        .and_then(|c| c.as_str())
        .map(|c| c.trim().eq_ignore_ascii_case("medium"))
        .unwrap_or(false);
    if !is_medium {
        return false;
    }
    // decision_class missing/unknown → treated as the stricter "choice".
    let is_drive_forward = v
        .get("decision_class")
        .and_then(|c| c.as_str())
        .map(|c| c.trim().eq_ignore_ascii_case("drive_forward"))
        .unwrap_or(false);
    match boldness {
        FleetBoldness::Cautious => false,            // high-only
        FleetBoldness::Balanced => is_drive_forward, // medium only for drive_forward
        FleetBoldness::Bold => true,                 // unreachable (early return above)
    }
}

#[cfg(test)]
mod confidence_gate_tests {
    use super::fleet_action_is_high_confidence;

    #[test]
    fn only_explicit_high_passes() {
        assert!(fleet_action_is_high_confidence(
            r#"{"session_id":"s","text":"go","confidence":"high"}"#
        ));
        assert!(fleet_action_is_high_confidence(r#"{"confidence":"HIGH"}"#));
        assert!(fleet_action_is_high_confidence(
            r#"{"confidence":" High "}"#
        ));
    }

    #[test]
    fn medium_low_missing_and_garbage_defer() {
        assert!(!fleet_action_is_high_confidence(
            r#"{"confidence":"medium"}"#
        ));
        assert!(!fleet_action_is_high_confidence(r#"{"confidence":"low"}"#));
        assert!(!fleet_action_is_high_confidence(r#"{"confidence":"very"}"#));
        // Missing field, wrong type, and unparseable all fail safe.
        assert!(!fleet_action_is_high_confidence(
            r#"{"session_id":"s","text":"go"}"#
        ));
        assert!(!fleet_action_is_high_confidence(r#"{"confidence":0.9}"#));
        assert!(!fleet_action_is_high_confidence("not json"));
    }

    #[test]
    fn matrix_high_always_fires() {
        use super::fleet_action_auto_fires;
        use crate::commands::companion::chat::FleetBoldness;
        for b in [
            FleetBoldness::Cautious,
            FleetBoldness::Balanced,
            FleetBoldness::Bold,
        ] {
            assert!(fleet_action_auto_fires(
                r#"{"confidence":"high","decision_class":"choice"}"#,
                b
            ));
            assert!(fleet_action_auto_fires(
                r#"{"confidence":"high","decision_class":"drive_forward"}"#,
                b
            ));
        }
    }

    #[test]
    fn matrix_low_and_missing_never_fire() {
        use super::fleet_action_auto_fires;
        use crate::commands::companion::chat::FleetBoldness;
        // Cautious/Balanced keep the pre-2026-07-24 gate: low, missing and
        // unparseable confidence all go to consult.
        for b in [FleetBoldness::Cautious, FleetBoldness::Balanced] {
            assert!(!fleet_action_auto_fires(
                r#"{"confidence":"low","decision_class":"drive_forward"}"#,
                b
            ));
            // missing confidence + unparseable → never fire.
            assert!(!fleet_action_auto_fires(
                r#"{"decision_class":"drive_forward"}"#,
                b
            ));
            assert!(!fleet_action_auto_fires("not json", b));
        }
    }

    /// Bold is deliberately FULL-AUTO since 2026-07-24 (see the rationale on
    /// `fleet_action_auto_fires`): every proposal fires, low and missing
    /// confidence included. This test previously asserted the opposite for Bold
    /// and had simply never been run — the suite could not execute on Windows
    /// and CI's Rust job never compiled. Pinning the ratified behaviour so a
    /// future silent change to the autonomy boundary is caught.
    #[test]
    fn matrix_bold_is_full_auto() {
        use super::fleet_action_auto_fires;
        use crate::commands::companion::chat::FleetBoldness;
        let b = FleetBoldness::Bold;
        assert!(fleet_action_auto_fires(
            r#"{"confidence":"low","decision_class":"drive_forward"}"#,
            b
        ));
        assert!(fleet_action_auto_fires(
            r#"{"decision_class":"drive_forward"}"#,
            b
        ));
        // Unparseable params still never fire, at any dial.
        assert!(!fleet_action_auto_fires("not json", b));
    }

    #[test]
    fn matrix_medium_depends_on_dial_and_class() {
        use super::fleet_action_auto_fires;
        use crate::commands::companion::chat::FleetBoldness;
        let df = r#"{"confidence":"medium","decision_class":"drive_forward"}"#;
        let choice = r#"{"confidence":"medium","decision_class":"choice"}"#;
        // Cautious: medium never fires.
        assert!(!fleet_action_auto_fires(df, FleetBoldness::Cautious));
        assert!(!fleet_action_auto_fires(choice, FleetBoldness::Cautious));
        // Balanced: medium fires for drive_forward only.
        assert!(fleet_action_auto_fires(df, FleetBoldness::Balanced));
        assert!(!fleet_action_auto_fires(choice, FleetBoldness::Balanced));
        // Bold: medium fires for both classes.
        assert!(fleet_action_auto_fires(df, FleetBoldness::Bold));
        assert!(fleet_action_auto_fires(choice, FleetBoldness::Bold));
    }

    #[test]
    fn matrix_missing_or_unknown_class_treated_as_choice() {
        use super::fleet_action_auto_fires;
        use crate::commands::companion::chat::FleetBoldness;
        // medium + unknown/missing class → stricter "choice": only Bold fires.
        let no_class = r#"{"confidence":"medium"}"#;
        let bad_class = r#"{"confidence":"medium","decision_class":"whatever"}"#;
        assert!(!fleet_action_auto_fires(no_class, FleetBoldness::Balanced));
        assert!(!fleet_action_auto_fires(bad_class, FleetBoldness::Balanced));
        assert!(fleet_action_auto_fires(no_class, FleetBoldness::Bold));
        assert!(fleet_action_auto_fires(bad_class, FleetBoldness::Bold));
    }
}

#[cfg(test)]
mod fleet_kill_gate_tests {
    use super::fleet_kill_state_is_closable;
    use crate::commands::fleet::types::FleetSessionState;

    /// The broadened structural gate: any Athena-owned session that is NOT
    /// actively working may auto-close — including the stale / hibernated /
    /// rehydrated-tombstone shapes that previously parked as consult cards
    /// forever. Working and user-attention states never auto-close.
    #[test]
    fn resting_states_are_closable_working_states_never() {
        for s in [
            FleetSessionState::Finished,
            FleetSessionState::Idle,
            FleetSessionState::Stale, // incl. rehydrated dead tombstones
            FleetSessionState::Hibernated, // slept rows restored after a restart
        ] {
            assert!(
                fleet_kill_state_is_closable(Some(s)),
                "{s:?} should auto-close"
            );
        }
        for s in [
            FleetSessionState::Running,
            FleetSessionState::Spawning,
            FleetSessionState::AwaitingInput,
            FleetSessionState::Exited,
        ] {
            assert!(
                !fleet_kill_state_is_closable(Some(s)),
                "{s:?} must NOT auto-close"
            );
        }
        // Unknown / hallucinated session id fails closed.
        assert!(!fleet_kill_state_is_closable(None));
    }
}

#[cfg(test)]
mod containment_posture_tests {}

#[cfg(test)]
mod athena_grant_ledger_tests {
    //! The grant's compensating control: an action that fired with no click
    //! because the operator had flagged the session must leave a ledger row
    //! that NAMES the grant as the decider ("ungated is not unrecorded").
    use super::*;

    fn params(session_id: Option<&str>, rationale: Option<&str>) -> String {
        let mut v = serde_json::Map::new();
        if let Some(sid) = session_id {
            v.insert("session_id".into(), serde_json::json!(sid));
        }
        if let Some(r) = rationale {
            v.insert("rationale".into(), serde_json::json!(r));
        }
        serde_json::Value::Object(v).to_string()
    }

    #[test]
    fn an_auto_fired_action_on_a_flagged_session_names_the_flag_as_decider() {
        let pool = crate::db::init_test_db().expect("test db");
        record_fleet_decision_with_decider(
            &pool,
            "fleet_send_input",
            &params(Some("sess-1"), Some("the prompt wants a yes")),
            "auto_fired",
            None,
            Some(ATHENA_GRANT_DECIDER),
        );

        // Read back through the ledger's own door, which is also the surface
        // the operator's retrospective review reads.
        let rows = crate::db::repos::fleet_decisions::recent(&pool, 10).expect("ledger readable");
        assert_eq!(rows.len(), 1, "one auto-fire, one row");
        let row = &rows[0];

        assert_eq!(row.session_id, "sess-1");
        assert_eq!(row.action, "fleet_send_input");
        // The outcome token is UNCHANGED — `has_prior_autofire` matches it
        // exactly, so naming the decider must not move it.
        assert_eq!(row.outcome, "auto_fired");
        assert!(row.defer_reason.is_none(), "an auto-fire is not a defer");
        let rationale = row.rationale.as_deref().expect("the decider is recorded");
        assert!(rationale.starts_with(ATHENA_GRANT_DECIDER), "{rationale}");
        // Athena's own words survive beside it.
        assert!(rationale.contains("the prompt wants a yes"), "{rationale}");
    }

    #[test]
    fn an_action_withheld_for_want_of_a_grant_is_recorded_as_a_defer() {
        let pool = crate::db::init_test_db().expect("test db");
        record_fleet_decision(
            &pool,
            "fleet_kill",
            &params(Some("sess-2"), None),
            "deferred",
            Some(GRANT_WITHHELD_REASON),
        );

        let rows = crate::db::repos::fleet_decisions::recent(&pool, 10).expect("ledger readable");
        let row = rows
            .first()
            .expect("a withheld action is still a recorded decision");

        assert_eq!(row.outcome, "deferred");
        assert_eq!(row.defer_reason.as_deref(), Some(GRANT_WITHHELD_REASON));
        // No decider: nothing decided this, it is waiting for the operator.
        assert!(row.rationale.is_none());
    }

    #[test]
    fn a_decision_with_no_decider_keeps_the_rationale_it_had() {
        assert_eq!(
            rationale_with_decider(None, Some("because the build is red".into())),
            Some("because the build is red".to_string())
        );
        assert_eq!(rationale_with_decider(None, None), None);
        assert_eq!(
            rationale_with_decider(Some(ATHENA_GRANT_DECIDER), None),
            Some(ATHENA_GRANT_DECIDER.to_string())
        );
    }

    #[test]
    fn the_target_parse_tells_a_named_session_from_a_session_being_created() {
        // `fleet_send_input` & co. name their target...
        assert_eq!(
            named_session_id(&params(Some("sess-3"), None)).as_deref(),
            Some("sess-3")
        );
        // ...while `fleet_spawn` / `fleet_dispatch` carry no session at all:
        // there is nothing yet that could hold a grant.
        assert!(named_session_id(r#"{"cwd":"C:/repo","args":["go"]}"#).is_none());
        // A blank or absent id is NOT a target (and must never read as one).
        assert!(named_session_id(&params(Some("   "), None)).is_none());
        assert!(named_session_id("not json").is_none());
    }

    #[test]
    fn the_grant_scopes_fleet_session_actions_and_nothing_else() {
        for a in [
            "fleet_send_input",
            "fleet_intervene",
            "fleet_kill",
            "fleet_wake",
            "fleet_resume",
            "fleet_spawn",
            "fleet_dispatch",
        ] {
            assert!(
                GRANT_SCOPED_FLEET_ACTIONS.contains(&a),
                "{a} must be scoped"
            );
        }
        // Explicitly out of scope for this change — a regression here would
        // silently widen the grant past fleet-session work.
        for a in [
            "browser_act",
            "browser_login",
            "reconnect_credential",
            "update_identity",
            "remote_instruct",
            "write_fact",
            "use_connector",
        ] {
            assert!(
                !GRANT_SCOPED_FLEET_ACTIONS.contains(&a),
                "{a} must be untouched by the grant"
            );
        }
    }
}

#[cfg(test)]
mod multi_target_grant_tests {
    //! 2026-12-11: `fleet_broadcast` / `fleet_redirect_op` / the two canvas
    //! dispatches must clear the same bar as the kinds they resemble.
    use super::*;
    use crate::commands::fleet::types::{FleetSession, FleetSessionMode, FleetSessionState};

    fn session(id: &str, state: FleetSessionState, granted: bool) -> FleetSession {
        FleetSession {
            id: id.into(),
            claude_session_id: None,
            cwd: "C:/repo".into(),
            project_label: "repo".into(),
            name: None,
            title: None,
            args: Vec::new(),
            mode: FleetSessionMode::Interactive,
            state,
            last_activity_ms: 0,
            last_pty_output_ms: 0,
            last_grew_ms: 0,
            created_at_ms: 0,
            child_pid: None,
            exit_code: None,
            state_reason: None,
            athena_active: false,
            dozing: false,
            limit_reset_at_ms: None,
            stale_kind: None,
            queue_rank: None,
            queued_at_ms: None,
            not_before_ms: None,
            origin: Some("manual".into()),
            athena_flagged: granted,
            lane: None,
            reserved_band: None,
            persona_id: None,
            goal_id: None,
            cycle_index: None,
            run_label: None,
            run_id: None,
            contest_id: None,
            contest_project_id: None,
            remote_job_id: None,
            origin_peer_id: None,
        }
    }

    fn no_ops(_: &str) -> Vec<String> {
        Vec::new()
    }

    #[test]
    fn broadcast_to_ids_defers_when_any_target_is_ungranted() {
        let fleet = [
            session("a", FleetSessionState::Running, true),
            session("b", FleetSessionState::Running, false),
        ];
        let all_granted = serde_json::json!({"target":"ids","ids":["a"],"text":"go"});
        let one_ungranted = serde_json::json!({"target":"ids","ids":["a","b"],"text":"go"});
        let hallucinated = serde_json::json!({"target":"ids","ids":["zzz"],"text":"go"});
        assert!(!multi_target_grant_withheld(
            "fleet_broadcast",
            &all_granted,
            &fleet,
            &no_ops
        ));
        assert!(multi_target_grant_withheld(
            "fleet_broadcast",
            &one_ungranted,
            &fleet,
            &no_ops
        ));
        assert!(multi_target_grant_withheld(
            "fleet_broadcast",
            &hallucinated,
            &fleet,
            &no_ops
        ));
    }

    #[test]
    fn broadcast_to_all_with_one_ungranted_live_session_is_deferred() {
        let params = serde_json::json!({"target":"all","text":"stop"});
        let mut fleet = vec![
            session("a", FleetSessionState::Running, true),
            session("b", FleetSessionState::AwaitingInput, true),
            // An exited session is not a target, so it cannot defer the batch.
            session("dead", FleetSessionState::Exited, false),
        ];
        assert!(!multi_target_grant_withheld(
            "fleet_broadcast",
            &params,
            &fleet,
            &no_ops
        ));
        fleet.push(session("user-cli", FleetSessionState::Running, false));
        assert!(multi_target_grant_withheld(
            "fleet_broadcast",
            &params,
            &fleet,
            &no_ops
        ));
    }

    #[test]
    fn broadcast_all_waiting_only_looks_at_waiting_sessions() {
        let params = serde_json::json!({"target":"all_waiting","text":"y"});
        let fleet = [
            session("a", FleetSessionState::AwaitingInput, true),
            session("user-cli", FleetSessionState::Running, false),
        ];
        assert!(!multi_target_grant_withheld(
            "fleet_broadcast",
            &params,
            &fleet,
            &no_ops
        ));
    }

    #[test]
    fn redirect_op_needs_the_grant_on_every_active_session_of_the_op() {
        let fleet = [
            session("a", FleetSessionState::Running, true),
            session("b", FleetSessionState::Running, false),
        ];
        let params = serde_json::json!({"op_id":"op-1","new_intent":"x"});
        let granted_only = |_: &str| vec!["a".to_string()];
        let mixed = |_: &str| vec!["a".to_string(), "b".to_string()];
        assert!(!multi_target_grant_withheld(
            "fleet_redirect_op",
            &params,
            &fleet,
            &granted_only
        ));
        assert!(multi_target_grant_withheld(
            "fleet_redirect_op",
            &params,
            &fleet,
            &mixed
        ));
    }

    #[test]
    fn an_unresolvable_target_fails_closed_and_is_deferred() {
        let fleet = [session("u", FleetSessionState::Running, false)];
        // Unknown target class: the executor would error, but the gate must not
        // read "no targets" as "grant not withheld".
        let bad_target = serde_json::json!({"target":"everyone","text":"x"});
        assert!(multi_target_grant_withheld(
            "fleet_broadcast",
            &bad_target,
            &fleet,
            &no_ops
        ));
        // A redirect with a missing or blank op_id.
        let no_op = serde_json::json!({"new_intent":"x"});
        let blank_op = serde_json::json!({"op_id":"  ","new_intent":"x"});
        assert!(multi_target_grant_withheld(
            "fleet_redirect_op",
            &no_op,
            &fleet,
            &no_ops
        ));
        assert!(multi_target_grant_withheld(
            "fleet_redirect_op",
            &blank_op,
            &fleet,
            &no_ops
        ));
        // An op that genuinely has no active sessions writes nowhere: passes.
        let real_op = serde_json::json!({"op_id":"op-1","new_intent":"x"});
        assert!(!multi_target_grant_withheld(
            "fleet_redirect_op",
            &real_op,
            &fleet,
            &no_ops
        ));
    }

    #[test]
    fn the_four_kinds_are_on_the_bar_and_the_canvas_kinds_ride_the_spawn_bar() {
        use crate::commands::companion::chat::FleetBoldness;
        for a in [
            "fleet_broadcast",
            "fleet_redirect_op",
            "canvas_dispatch",
            "canvas_group_dispatch",
        ] {
            assert!(
                BOLDNESS_BAR_ONLY_ACTIONS.contains(&a),
                "{a} must pass the bar"
            );
        }
        for a in MULTI_TARGET_FLEET_ACTIONS {
            assert!(BOLDNESS_BAR_ONLY_ACTIONS.contains(a));
        }
        // The bar those kinds now pass: a proposal with no stated confidence
        // is a consult under Cautious, exactly as `fleet_spawn` is.
        assert!(!fleet_action_auto_fires(
            r#"{"slug":"x","task":"t"}"#,
            FleetBoldness::Cautious
        ));
        assert!(fleet_action_auto_fires(
            r#"{"slug":"x","task":"t","confidence":"high"}"#,
            FleetBoldness::Cautious
        ));
    }
}
