//! Boot phase: reconcile rows an unclean shutdown left mid-flight.

use std::path::Path;

use crate::commands;
use crate::db::{self, DbPool};
use crate::engine;
use crate::startup_timing::StartupTimer;

// Reconcile the rows an unclean exit left mid-flight. Persona executions are
// CLASSIFIED (resume-pending / unproven / suspended, see
// `ExecutionEngine::classify_stale_executions`); the four sibling sweeps below
// still mark their rows failed, which is the shape this one used to have and
// the next context to fix.
//
// That premise — "their processes died" — holds only while this is the sole
// process on the DB. Since engine leadership (ADR 2026-05-26) a windowed app,
// the daemon binary and test instances can run against one local DB at once,
// and every one of them boots through here. A follower reaches this phase
// while the LEADER is mid-flight, and every pass below is a blanket sweep
// keyed on state alone: `running` rows the leader is executing right now look
// exactly like corpses from an unclean shutdown, so a follower's boot marks
// the leader's live work failed. Note the asymmetry with the loop gating this
// module already contemplates — a follower's loops merely duplicate work
// going forward, while a follower's recovery sweep destroys work already in
// flight, which makes this the one caller that cannot wait for a later phase.
//
// So: defer to a live leader. The lease is the same heartbeat lock the rest
// of the engine uses, and this runs before acquisition, so an active lease is
// necessarily another instance's. A lone process sees no lease and sweeps
// exactly as it always has — the single-instance path is byte-for-byte
// unchanged. The residual window is the protocol's own: for up to
// STALE_THRESHOLD after an unclean exit the dead instance's lease still reads
// fresh, so a fast restart skips this pass and reconciles on the next boot.
// That is the same 90s trade this lock already makes everywhere else.
pub fn recover_interrupted_work(
    app_data_dir: &Path,
    pool: &DbPool,
    user_db_pool: &db::UserDbPool,
    st: &mut StartupTimer,
) {
    if engine::leadership::another_instance_leads(app_data_dir) {
        tracing::info!(
            "Startup: another instance holds engine leadership - skipping \
             interrupted-work recovery (its rows are live, not stale)"
        );
        st.checkpoint("recovery_skipped_follower");
        return;
    }

    // A graceful quit is a fact and it is recorded (the marker `lib.rs` writes
    // last on `RunEvent::Exit`), but it no longer gates the classification.
    // The gate assumed a graceful exit leaves no run in flight; the exit path
    // drains preview servers and warm CLI sessions, not persona executions, so
    // a quit mid-run leaves the row `running` exactly as a crash does — and
    // behind the gate that row skipped the resume and the unresolved-recovery
    // surface and waited for the zombie sweep instead. Registry technique
    // `durable-agent-operations/close-is-a-controlled-crash`: a graceful path
    // that leaves different state than a crash is a second recovery path.
    // The sweep is keyed on `status = 'running'`, so a quit that drained
    // produces zero rows and nothing is manufactured. The marker is consumed
    // inside the call and only names the kind of exit in the log.
    //
    // The four sibling sweeps below still declare blind and never read the
    // marker; classifying their rows is the next context to fix.
    engine::ExecutionEngine::classify_stale_executions(app_data_dir, pool);
    st.checkpoint("stale_execution_recovery");

    // Mark n8n transform sessions interrupted by app exit as failed
    // and clear their in-memory job entries (dead cancellation tokens,
    // expired status channels) so new transforms aren't shadowed.
    match db::repos::resources::n8n_sessions::recover_interrupted_sessions(pool) {
        Ok(transform_ids) if !transform_ids.is_empty() => {
            let n8n_manager = commands::design::n8n_transform::job_state::manager();
            for tid in &transform_ids {
                let _ = n8n_manager.remove(tid);
            }
            tracing::info!(
                "Recovered {} interrupted n8n transform session(s), cleared in-memory job state",
                transform_ids.len()
            );
        }
        Err(e) => {
            tracing::warn!("Failed to recover n8n sessions: {}", e);
        }
        _ => {}
    }

    // Mark team pipeline runs left in running/awaiting_approval by an
    // unclean shutdown as failed. Without this the team is permanently
    // blocked from new pipeline runs and from deletion (both guard on the
    // stale `running` row), and cancel_pipeline can't help post-restart.
    match db::repos::resources::teams::recover_interrupted_pipeline_runs(pool) {
        Ok(n) if n > 0 => {
            tracing::info!("Startup: failed {} interrupted pipeline run(s)", n)
        }
        Err(e) => tracing::warn!("Failed to recover interrupted pipeline runs: {}", e),
        _ => {}
    }
    st.checkpoint("pipeline_run_recovery");

    // Fail lab_*_runs (arena/ab/matrix/eval) left non-terminal by a crash
    // so they stop re-hydrating as phantom active runs that pin the UI's
    // launch/cancel/orbit state.
    match db::repos::lab::recover_interrupted_lab_runs(pool) {
        Ok(n) if n > 0 => tracing::info!("Startup: failed {} interrupted lab run(s)", n),
        Err(e) => tracing::warn!("Failed to recover interrupted lab runs: {}", e),
        _ => {}
    }
    st.checkpoint("lab_run_recovery");

    // Re-surface companion approvals left `running` by a crash, marked
    // interrupted: the action may already have taken effect, so the card
    // says so and a second Approve is a visible re-run, never a fresh
    // request. Still consent-freshness gated.
    match commands::companion::approvals::recover_interrupted_approvals(user_db_pool) {
        Ok(n) if n > 0 => {
            tracing::info!(
                "Startup: re-surfaced {} interrupted approval(s), marked interrupted",
                n
            )
        }
        Err(e) => tracing::warn!("Failed to recover interrupted approvals: {}", e),
        _ => {}
    }
    st.checkpoint("approval_recovery");

    // Purge old completed/failed events to prevent unbounded table growth
    match db::repos::communication::events::cleanup(pool, Some(7)) {
        Ok(n) if n > 0 => tracing::info!("Startup: cleaned up {} old events", n),
        Err(e) => tracing::warn!("Startup event cleanup failed: {}", e),
        _ => {}
    }
    st.checkpoint("event_cleanup");
}
