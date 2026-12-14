//! Incident auto-continuation (P2.3b).
//!
//! When a persona hits a real blocker it emits a `raise_incident` protocol
//! message, which `dispatch.rs` records as an `audit_incidents` row with
//! `source_table = "persona_blocker"` and `source_id = <the blocked execution
//! id>`. The execution itself finishes (incidents are non-blocking). When a
//! human or Athena later RESOLVES that incident, the blocked work should pick
//! up where it left off — that is what this module does.
//!
//! Mirrors `ExecutionEngine::requeue_persisted_executions` (the P1a restart
//! path): load the originating execution, reconstruct its persona + tools +
//! input, then admit a fresh execution through the durable queue. The new run
//! is a `create_retry` row (per the locked design: a NEW execution row, healing-
//! retry style, so the original blocked run stays terminal and the continuation
//! is a distinct, linked row) carrying a `PromptHint` continuation that tells
//! the persona the blocker was cleared.
//!
//! ## Idempotency (the safety guarantee)
//!
//! Driven by [`IncidentContinuationSubscription`], a reactive background loop.
//! Each tick selects resolved-but-uncontinued candidates
//! ([`audit_incidents::find_continuation_candidates`]) and, for each, performs
//! an ATOMIC claim ([`audit_incidents::claim_continuation`] — `UPDATE ... SET
//! continued_at = now WHERE id = ? AND continued_at IS NULL`) BEFORE doing any
//! work. Exactly one tick (or engine instance) ever wins the claim, so a given
//! incident is re-run AT MOST ONCE regardless of loop cadence, overlap, or
//! restart. A buggy or duplicated consumer therefore cannot cause runaway
//! re-runs — the worst case is that nothing re-runs (a no-op), never a storm.

use std::sync::Arc;

use tauri::AppHandle;

use crate::db::models::{AuditIncident, ContinuationOutcome, Persona, PersonaToolDefinition};
use crate::db::repos::core::personas as persona_repo;
use crate::db::repos::execution::audit_incidents as incident_repo;
use crate::db::repos::execution::executions as exec_repo;
use crate::db::repos::resources::tools as tool_repo;
use crate::db::DbPool;
use crate::engine::types::Continuation;
use crate::error::AppError;

/// cfg-gated accessor for the optional ml-feature EmbeddingManager off
/// AppState (the orchestrator's auto-resume signature needs it; lite builds
/// pass the stub None).
#[cfg(feature = "ml")]
fn embedding_manager_of(app: &AppHandle) -> Option<Arc<crate::engine::embedder::EmbeddingManager>> {
    use tauri::Manager;
    app.try_state::<Arc<crate::AppState>>()
        .and_then(|s| s.inner().embedding_manager.clone())
}
#[cfg(not(feature = "ml"))]
fn embedding_manager_of(
    _app: &AppHandle,
) -> Option<Arc<crate::engine::team_assignment_matching::EmbeddingManager>> {
    None
}
use crate::engine::ExecutionEngine;

/// Max incidents continued per tick — bounds the burst when a batch of
/// incidents is resolved at once (e.g. a bulk-resolve). The rest are picked up
/// on subsequent ticks.
const MAX_CONTINUATIONS_PER_TICK: i64 = 10;

/// Look up the ids of a parked team assignment's `status='failed'` steps.
///
/// Returns a real `Result` (NOT a swallowed empty `Vec`) so the caller can tell
/// a transient DB error (e.g. SQLITE_BUSY/lock) apart from a genuine zero-
/// failed-steps outcome. The old inline `.ok() … .unwrap_or_default()` collapsed
/// both into an empty vec, which — after the continuation claim was already
/// stamped — permanently mis-classified a transient error as "already resumed"
/// and stranded the assignment.
fn failed_assignment_steps(pool: &DbPool, assignment_id: &str) -> Result<Vec<String>, AppError> {
    let conn = pool.get()?;
    let mut stmt = conn.prepare(
        "SELECT id FROM team_assignment_steps
         WHERE assignment_id = ?1 AND status = 'failed'",
    )?;
    let rows = stmt.query_map([assignment_id], |r| r.get::<_, String>(0))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(AppError::Database)
}

/// Re-run the blocked work for every resolved-but-uncontinued persona incident.
///
/// Best-effort per incident: a candidate whose blocked execution or persona no
/// longer exists is skipped (it was already claimed, so it won't be retried —
/// the blocker is moot if the work is gone). Returns the number of
/// continuations actually started.
pub async fn continue_resolved_incidents(
    engine: &Arc<ExecutionEngine>,
    app: AppHandle,
    pool: DbPool,
) -> usize {
    let candidates =
        match incident_repo::find_continuation_candidates(&pool, MAX_CONTINUATIONS_PER_TICK) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "incident_continuation: candidate query failed");
                return 0;
            }
        };
    if candidates.is_empty() {
        return 0;
    }

    let mut started = 0usize;
    for incident in candidates {
        // For a team_assignments incident the un-park needs a fallible lookup of
        // the assignment's failed steps. Run that lookup BEFORE taking the
        // permanent claim: a transient DB error (SQLITE_BUSY/lock) must NOT be
        // misread as "zero failed steps" and then locked in by the claim. On
        // Err we skip WITHOUT claiming, so `continued_at` stays NULL and the
        // next tick retries this incident; a genuine Ok(empty) is claimed-and-
        // skipped below exactly as before (legitimately already-resumed/done).
        let team_failed_steps: Option<Vec<String>> = if incident.source_table == "team_assignments"
        {
            match failed_assignment_steps(&pool, &incident.source_id) {
                Ok(steps) => Some(steps),
                Err(e) => {
                    tracing::warn!(
                        incident_id = %incident.id,
                        assignment_id = %incident.source_id,
                        error = %e,
                        "incident_continuation: failed-steps lookup errored; leaving incident unclaimed to retry next tick"
                    );
                    continue;
                }
            }
        } else {
            None
        };

        // Atomic claim — exactly one caller wins. Losers (already claimed by a
        // racing tick/instance) and errors are skipped, never retried.
        match incident_repo::claim_continuation(&pool, &incident.id) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!(incident_id = %incident.id, error = %e, "incident_continuation: claim failed");
                continue;
            }
        }

        // Athena review-resolution incident (source_table='team_assignments'):
        // source_id is a PARKED assignment whose blocker (missing access /
        // credential) the human just resolved. Mechanically un-park it: reset
        // its failed steps + restore cascade-skipped dependents + restart the
        // tick — the same auto-resume path the orchestrator uses. Closes the
        // loop the 2026-06-10 live run exposed: an incident-parked assignment
        // had no machine path back to `running` after the fix.
        if incident.source_table == "team_assignments" {
            let assignment_id = incident.source_id.clone();
            // Computed before the claim above; a query error already `continue`d
            // (without claiming), so this only ever unwraps a successful lookup.
            let failed_steps = team_failed_steps.unwrap_or_default();
            if failed_steps.is_empty() {
                tracing::info!(
                    incident_id = %incident.id,
                    assignment_id = %assignment_id,
                    "incident_continuation: assignment has no failed steps (already resumed/done); skipping"
                );
                record_outcome(&pool, &incident.id, ContinuationOutcome::Moot, None);
                continue;
            }
            match crate::engine::team_assignment_orchestrator::auto_resume_retryable_steps(
                Arc::new(pool.clone()),
                app.clone(),
                engine.clone(),
                embedding_manager_of(&app),
                &assignment_id,
                &failed_steps,
            ) {
                Ok(()) => {
                    started += 1;
                    tracing::info!(
                        incident_id = %incident.id,
                        assignment_id = %assignment_id,
                        steps = failed_steps.len(),
                        "incident_continuation: parked assignment resumed after incident resolution"
                    );
                    record_outcome(&pool, &incident.id, ContinuationOutcome::Resumed, None);
                }
                Err(e) => {
                    tracing::warn!(
                        incident_id = %incident.id,
                        assignment_id = %assignment_id,
                        error = %e,
                        "incident_continuation: assignment resume failed"
                    );
                    record_outcome(&pool, &incident.id, ContinuationOutcome::Failed, None);
                }
            }
            continue;
        }

        // For a persona_blocker incident, source_id IS the blocked execution id.
        let PreparedContinuation {
            blocked_id,
            persona,
            tools,
            input_data,
            retry_id,
        } = match prepare_blocker_continuation(&pool, &incident) {
            Ok(p) => p,
            Err(outcome) => {
                record_outcome(&pool, &incident.id, outcome, None);
                continue;
            }
        };

        let hint = build_resume_hint(&incident.title, incident.resolution_note.as_deref());

        match engine
            .start_execution(
                app.clone(),
                pool.clone(),
                retry_id.clone(),
                persona,
                tools,
                input_data,
                Some(Continuation::PromptHint(hint)),
            )
            .await
        {
            Ok(()) => {
                started += 1;
                tracing::info!(
                    incident_id = %incident.id,
                    blocked_execution_id = %blocked_id,
                    continuation_execution_id = %retry_id,
                    "incident_continuation: re-ran blocked work after incident resolved"
                );
                record_outcome(
                    &pool,
                    &incident.id,
                    ContinuationOutcome::Resumed,
                    Some(&retry_id),
                );
            }
            Err(e) => {
                tracing::warn!(
                    incident_id = %incident.id,
                    continuation_execution_id = %retry_id,
                    error = %e,
                    "incident_continuation: start_execution failed (continuation row left queued)"
                );
                record_outcome(
                    &pool,
                    &incident.id,
                    ContinuationOutcome::Failed,
                    Some(&retry_id),
                );
            }
        }
    }

    if started > 0 {
        tracing::info!(
            count = started,
            "incident_continuation: started {started} continuation(s)"
        );
    }
    started
}

/// Record what the loop did with an incident it claimed. The claim
/// (`continued_at`) is taken before any work, so without this the "Handled
/// autonomously" lane cannot tell a resumed incident from a refused one. A
/// failed write is logged: the row then reads "outcome not recorded", which
/// is honest, never "resumed".
fn record_outcome(
    pool: &DbPool,
    incident_id: &str,
    outcome: ContinuationOutcome,
    execution_id: Option<&str>,
) {
    match incident_repo::record_continuation_outcome(pool, incident_id, outcome, execution_id) {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            incident_id,
            outcome = outcome.as_str(),
            "incident_continuation: outcome not recorded (the incident is no longer claimed)"
        ),
        Err(e) => tracing::warn!(
            incident_id,
            outcome = outcome.as_str(),
            error = %e,
            "incident_continuation: outcome could not be recorded"
        ),
    }
}

/// What a persona-blocker continuation needs to start, gathered after the claim.
struct PreparedContinuation {
    blocked_id: String,
    persona: Persona,
    tools: Vec<PersonaToolDefinition>,
    input_data: Option<serde_json::Value>,
    /// The new execution row (healing-retry style) the continuation runs as.
    retry_id: String,
}

/// Everything a persona-blocker continuation does before it starts the run,
/// pool-only so each refusal is testable. `Err` is the outcome to record:
/// `Moot` when the blocked run or its persona is gone, `Refused` for a
/// simulation origin or a missing / unreadable task context, `Failed` when the
/// retry row could not be created.
fn prepare_blocker_continuation(
    pool: &DbPool,
    incident: &AuditIncident,
) -> Result<PreparedContinuation, ContinuationOutcome> {
    let blocked_id = incident.source_id.clone();
    let blocked = match exec_repo::get_by_id(pool, &blocked_id) {
        Ok(e) => e,
        Err(_) => {
            tracing::warn!(
                incident_id = %incident.id,
                blocked_execution_id = %blocked_id,
                "incident_continuation: blocked execution no longer exists; skipping"
            );
            return Err(ContinuationOutcome::Moot);
        }
    };

    let persona = match persona_repo::get_by_id(pool, &blocked.persona_id) {
        Ok(p) => p,
        Err(_) => {
            tracing::warn!(
                incident_id = %incident.id,
                persona_id = %blocked.persona_id,
                "incident_continuation: originating persona no longer exists; skipping"
            );
            return Err(ContinuationOutcome::Moot);
        }
    };

    // Refuse to continue a simulation/lab/eval origin: a dry-run must never
    // spawn a real follow-up that could take irreversible actions. The
    // promote site already guards is_simulation; re-check it here.
    if blocked.is_simulation {
        tracing::warn!(
            incident_id = %incident.id,
            blocked_execution_id = %blocked_id,
            "incident_continuation: blocked run was a simulation; refusing continuation"
        );
        return Err(ContinuationOutcome::Refused);
    }

    let tools = tool_repo::get_tools_for_persona(pool, &blocked.persona_id).unwrap_or_default();

    // Require the original task context. Previously NULL and unparseable
    // input_data both silently collapsed to None, starting a contextless
    // re-run that fabricates work (or runs against empty input) while logging
    // a "successful continuation" — and could take real, irreversible actions
    // off a hallucinated reconstruction. Refuse instead: the outcome is
    // recorded, so the lane shows the incident as needing a human.
    let input_data = match blocked.input_data.as_deref() {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str::<serde_json::Value>(s) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(
                    incident_id = %incident.id,
                    blocked_execution_id = %blocked_id,
                    error = %e,
                    "incident_continuation: blocked run input_data is unparseable; refusing contextless continuation"
                );
                return Err(ContinuationOutcome::Refused);
            }
        },
        _ => {
            tracing::warn!(
                incident_id = %incident.id,
                blocked_execution_id = %blocked_id,
                "incident_continuation: blocked run has no input_data; refusing contextless continuation"
            );
            return Err(ContinuationOutcome::Refused);
        }
    };

    // NEW execution row (healing-retry style): the original blocked run stays
    // terminal; this is a distinct, linked continuation. create_retry copies
    // the original input_data; we also pass it explicitly to start_execution.
    let retry = match exec_repo::create_retry(
        pool,
        &blocked.persona_id,
        &blocked_id,
        blocked.retry_count + 1,
    ) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(incident_id = %incident.id, error = %e, "incident_continuation: create_retry failed");
            return Err(ContinuationOutcome::Failed);
        }
    };

    Ok(PreparedContinuation {
        blocked_id,
        persona,
        tools,
        input_data,
        retry_id: retry.id,
    })
}

/// Build the prompt hint for a resumed run. With a resolver note it is carried
/// verbatim; without one the hint says so explicitly (the resumed run must not
/// assume what changed). Either way the run is told to re-measure any quantity
/// the incident title names and to compare against that fresh reading, so a
/// false premise (e.g. a bare commit count with no stated comparison basis) is
/// detected instead of rebuilt from scratch.
fn build_resume_hint(title: &str, resolution_note: Option<&str>) -> String {
    let resolution = match resolution_note.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => format!(" Resolution note: {n}."),
        None => " The resolver supplied no note, so what was actually done or changed is unknown."
            .to_string(),
    };
    format!(
        "A blocker that stopped a previous run has been resolved, and you are being re-run to          continue that work. Incident: \"{title}\".{resolution} Before acting, re-measure any          quantity the incident names (a count, a size, a status) at its source, and check what it          was compared against; if the reading no longer supports the incident's premise, say so          rather than rebuilding context. Pick up where the blocked run left off — do not restart          from scratch if the earlier work is still valid."
    )
}

/// Drive [`continue_resolved_incidents`] from the engine handle (used by the
/// reactive subscription, which holds an `Arc<ExecutionEngine>`).
pub async fn run_tick(engine: Arc<ExecutionEngine>, app: AppHandle, pool: DbPool) {
    // G55: the resolve is consent to re-run the blocked work, not consent to
    // run it past the operator's quota or memory stop. A refused tick claims
    // nothing, so the resolved incidents are simply picked up on a later tick.
    {
        use crate::engine::subscription::autonomy_admission as admission;
        let state = admission::app_state(&app);
        let verdict = admission::admit_global(&pool, state.as_deref()).await;
        admission::log_transition(&CONTINUATION_HELD, "incident_continuation", &verdict);
        if !verdict.is_go() {
            return;
        }
    }
    let _ = continue_resolved_incidents(&engine, app, pool).await;
}

/// Once-per-transition flag for the admission hold (G55).
static CONTINUATION_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reactive background loop that re-runs blocked work when its incident is
/// resolved. Registered in `engine::background::start_loops`. Always-on: the
/// trigger is an explicit human/Athena resolve (the consent), not unsupervised
/// autonomy, so unlike `GoalAdvanceSubscription` it needs no opt-in setting.
/// Leadership-gated by default so only one instance drives it (the atomic claim
/// would make double-running safe regardless, but leadership avoids wasted work).
pub struct IncidentContinuationSubscription {
    pub pool: DbPool,
    pub app: AppHandle,
    pub engine: Arc<ExecutionEngine>,
}

#[async_trait::async_trait]
impl crate::engine::subscription::ReactiveSubscription for IncidentContinuationSubscription {
    fn name(&self) -> &'static str {
        "incident_continuation"
    }

    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(60)
    }

    fn idle_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(300)
    }

    fn initial_delay(&self) -> std::time::Duration {
        std::time::Duration::from_secs(30)
    }

    async fn tick(&self) {
        run_tick(self.engine.clone(), self.app.clone(), self.pool.clone()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::build_resume_hint;
    use super::{prepare_blocker_continuation, record_outcome};
    use crate::db::models::{ContinuationOutcome, CreateAuditIncidentInput, CreatePersonaInput};
    use crate::db::repos::core::personas as persona_repo;
    use crate::db::repos::execution::audit_incidents as incident_repo;
    use crate::db::repos::execution::executions as exec_repo;
    use crate::db::DbPool;
    use crate::error::AppError;

    /// A resolved-and-claimed persona_blocker incident over a run whose task
    /// context is `input_data`, as the loop sees it right after its claim.
    fn claimed_blocker(
        pool: &DbPool,
        input_data: Option<String>,
    ) -> Result<crate::db::models::AuditIncident, AppError> {
        let persona = persona_repo::create(
            pool,
            CreatePersonaInput {
                name: "Blocked Agent".into(),
                system_prompt: "You are a test agent.".into(),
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
        )?;
        let blocked = exec_repo::create(pool, &persona.id, None, input_data, None, None)?;
        let id = incident_repo::promote(
            pool,
            CreateAuditIncidentInput {
                source_table: "persona_blocker".into(),
                source_id: blocked.id,
                persona_id: Some(persona.id),
                persona_name: None,
                execution_id: None,
                severity: "high".into(),
                kind: "blocked_dependency".into(),
                title: "Needs the API key".into(),
                detail: None,
            },
        )?
        .ok_or_else(|| AppError::Internal("incident not promoted".into()))?;
        assert!(incident_repo::resolve(pool, &id, Some("added the key"))?);
        assert!(incident_repo::claim_continuation(pool, &id)?);
        incident_repo::get_by_id(pool, &id)
    }

    /// A claimed incident whose blocked run has no task context is refused,
    /// and the lane reads it as refused, not as handled.
    #[test]
    fn a_contextless_blocked_run_is_recorded_as_refused() -> Result<(), AppError> {
        let pool = crate::db::init_test_db()?;
        let incident = claimed_blocker(&pool, None)?;
        let outcome = prepare_blocker_continuation(&pool, &incident).err();
        assert_eq!(outcome, Some(ContinuationOutcome::Refused));
        record_outcome(&pool, &incident.id, ContinuationOutcome::Refused, None);

        let lane = incident_repo::list_handled_autonomously(&pool, 50)?;
        assert_eq!(lane.len(), 1);
        assert_eq!(lane[0].continuation_outcome.as_deref(), Some("refused"));
        assert_eq!(lane[0].continuation_execution_id, None);
        Ok(())
    }

    /// A blocked run with its task context is prepared: the continuation row
    /// exists before anything starts.
    #[test]
    fn a_blocked_run_with_context_prepares_a_continuation_row() -> Result<(), AppError> {
        let pool = crate::db::init_test_db()?;
        let incident = claimed_blocker(&pool, Some(r#"{"task":"sync"}"#.into()))?;
        let prepared = prepare_blocker_continuation(&pool, &incident)
            .map_err(|o| AppError::Internal(format!("refused: {}", o.as_str())))?;
        assert_eq!(prepared.blocked_id, incident.source_id);
        assert!(prepared.input_data.is_some());
        assert_ne!(prepared.retry_id, incident.source_id);
        assert!(exec_repo::get_by_id(&pool, &prepared.retry_id).is_ok());
        Ok(())
    }

    #[test]
    fn hint_carries_note() {
        let h = build_resume_hint("T", Some(" pushed it "));
        assert!(h.contains("Resolution note: pushed it."));
        assert!(h.contains("re-measure"));
    }

    #[test]
    fn hint_states_missing_note() {
        for n in [None, Some("  ")] {
            let h = build_resume_hint("T", n);
            assert!(h.contains("supplied no note"));
            assert!(!h.contains("Resolution note:"));
        }
    }
}
