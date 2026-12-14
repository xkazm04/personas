//! Fleet → proactive trigger evaluators.
//!
//! Reads the live fleet registry (in-process, no DB hit) and emits
//! Nudges for sessions that warrant the user's attention. Tier-1
//! ("quiet") noise floor:
//!
//!   * `fleet_failed`   — a session exited with a non-zero code
//!     within the last `FAILURE_WINDOW`.
//!   * `fleet_stale`    — a session reached the `Stale` state (no
//!     activity for the fleet staleness cutoff: 6 min by default,
//!     operator-tunable; the message quotes the effective value).
//!
//! `AwaitingInput` sessions are deliberately NOT nudged here. In
//! autonomous mode — the only mode this evaluator runs in — they are
//! owned by `fleet_bridge::orchestrate_on_awaiting`, which reads the
//! session's *real screen* and answers or consults with a recommendation.
//! A blind "want me to peek?" nudge just shadowed that smarter path (it
//! asked permission to look at a session Athena can already read). A
//! session the event-driven path couldn't resolve is re-assessed on the
//! proactive tick by `fleet_bridge::reassess_stale_awaiting`, not surfaced
//! as an ask-only card.
//!
//! Spawning, transitions to Running/Idle, and short awaiting windows
//! are silent — they still create episodes via the bridge (so Athena
//! can talk about them on demand), but they don't push notifications.
//!
//! Dedupe: `trigger_ref` is the fleet session id, so the proactive
//! engine's existing per-ref dedupe + budget guards apply uniformly
//! with the time/state-based triggers (no separate cooldown logic
//! needed here).
//!
//! Adaptive noise (Phase A scope note): the user's autonomous-mode
//! flag is not currently persisted in user_db, so we cannot read it
//! from this synchronous evaluator. The "active mode = announce every
//! transition" variant is deferred to Phase E; for now this evaluator
//! is the quiet baseline.

use crate::commands::fleet::registry::registry;
use crate::commands::fleet::types::FleetSessionState;

use super::Nudge;

/// How recent an `Exited` failure has to be to nudge. Older failures
/// are noise (the user has likely moved on). 10 minutes covers a
/// realistic "I stepped away and came back to a failed run" window.
const FAILURE_WINDOW_MS: i64 = 10 * 60 * 1000;

pub fn fleet_attention() -> Vec<Nudge> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let dtos = registry().list_dto();
    let mut out = Vec::new();

    for s in &dtos {
        let id_prefix = &s.id[..s.id.len().min(8)];
        let label = match s.name.as_deref() {
            Some(n) => format!("{} — {}", s.project_label, n),
            None => s.project_label.clone(),
        };
        match s.state {
            FleetSessionState::Stale => {
                out.push(Nudge {
                    trigger_kind: "fleet_stale".into(),
                    trigger_ref: Some(s.id.clone()),
                    message: stale_message(
                        id_prefix,
                        &label,
                        crate::commands::fleet::stale::effective_stale_secs(),
                    ),
                });
            }
            FleetSessionState::Exited => {
                let exited_recently = (now_ms - s.last_activity_ms) <= FAILURE_WINDOW_MS;
                let bad_exit =
                    matches!(s.exit_code, Some(code) if code != 0) || s.exit_code.is_none();
                if exited_recently && bad_exit {
                    let detail = match s.exit_code {
                        Some(c) => format!("exit code {c}"),
                        None => "process died abnormally (signal or crash)".to_string(),
                    };
                    out.push(Nudge {
                        trigger_kind: "fleet_failed".into(),
                        trigger_ref: Some(s.id.clone()),
                        message: format!(
                            "Fleet session `{}` ({}) failed — {}. Want me to look at the log?",
                            id_prefix, label, detail,
                        ),
                    });
                }
            }
            // AwaitingInput is owned by orchestrate_on_awaiting /
            // reassess_stale_awaiting (see module docs) — no blind nudge.
            //
            // Finished is owned by `fleet_bridge::notify_completion`, which
            // announces per OPERATION (last one out) and bypasses the daily
            // proposal budget because the operator dispatched the work and is
            // always owed the outcome. A second nudge from here would
            // double-announce every completed run, so this arm stays silent
            // ON PURPOSE — not by oversight, which is what it looked like
            // while no completion lane existed at all.
            // Queued: nothing has happened yet — the queue's own event
            // (`fleet-queue-changed`) is the surface for a waiting dispatch.
            //
            // Expired is silent HERE for a reason, not by oversight: the row
            // never ran, so there is no log to offer and no failure to
            // diagnose, which is all this lane knows how to say. Whether a
            // retired dispatch deserves a nudge of its own is the reaper
            // package's call, and it owns the expiry event to hang it on.
            FleetSessionState::Expired
            | FleetSessionState::Queued
            | FleetSessionState::Spawning
            | FleetSessionState::Running
            | FleetSessionState::Idle
            | FleetSessionState::AwaitingInput
            | FleetSessionState::Finished
            | FleetSessionState::Hibernated => {}
        }
    }
    out
}

/// The stale nudge, quoting the cutoff the fleet actually applied (default
/// 6 minutes, operator-tunable from 1 to 60), never a number of its own.
fn stale_message(id_prefix: &str, label: &str, stale_secs: i64) -> String {
    let quiet_for = if stale_secs >= 60 {
        let mins = stale_secs / 60;
        format!("{mins}+ minute{}", if mins == 1 { "" } else { "s" })
    } else {
        // Only the env test knob reaches below a minute.
        format!("{}+ seconds", stale_secs.max(1))
    };
    format!(
        "Fleet session `{id_prefix}` ({label}) has gone stale — no activity for {quiet_for}. Pick it back up or close it out?",
    )
}

#[cfg(test)]
mod tests {
    use super::stale_message;
    use crate::commands::fleet::stale::{
        effective_stale_secs, reset_state_cutoffs, set_state_cutoffs,
    };

    #[test]
    fn stale_message_quotes_the_given_cutoff() {
        assert!(stale_message("abc", "proj", 6 * 60).contains("no activity for 6+ minutes"));
        assert!(stale_message("abc", "proj", 60).contains("no activity for 1+ minute."));
        assert!(stale_message("abc", "proj", 90).contains("no activity for 1+ minute."));
        assert!(stale_message("abc", "proj", 5).contains("no activity for 5+ seconds"));
    }

    /// The defect: the nudge said "5+ minutes" whatever the fleet used. With
    /// the operator's override at 30 minutes it must say 30, and with no
    /// override the default 6. One test, because the override is process-global.
    #[test]
    fn stale_nudge_follows_the_effective_fleet_cutoff() {
        if std::env::var("PERSONAS_FLEET_STALE_SECS").is_ok() {
            return; // the env knob outranks both; nothing to assert here
        }
        reset_state_cutoffs();
        assert!(
            stale_message("abc", "proj", effective_stale_secs()).contains("for 6+ minutes"),
            "default cutoff"
        );
        set_state_cutoffs(30 * 60, 120);
        let msg = stale_message("abc", "proj", effective_stale_secs());
        reset_state_cutoffs();
        assert!(msg.contains("for 30+ minutes"), "{msg}");
    }
}
