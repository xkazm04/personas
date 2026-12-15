//! Resource-aware admission governor.
//!
//! Periodically samples host CPU/memory load and pauses the
//! [`crate::engine::queue::ConcurrencyTracker`]'s admission when load is high
//! (with hysteresis), so the engine doesn't pile new executions onto an
//! already-stressed host and risk an OOM kill. It mirrors the tracker's existing
//! `quota_cooldown` admission gate, but driven by **system load** instead of the
//! AI provider's rate limit.
//!
//! Running executions are NEVER interrupted — only NEW admissions defer to the
//! per-persona queues, draining as load recovers.
//!
//! Rationale for asymmetric thresholds: 70%+ used RAM is often normal idle (the
//! kernel keeps caches warm), whereas the OOM kill happens near ~95% — so
//! memory's bar is higher than CPU's. CPU spikes are transient, so a moderate
//! bar with hysteresis avoids flapping admission on/off.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use crate::commands::infrastructure::system_metrics::SystemMetricsSampler;
use crate::engine::queue::ConcurrencyTracker;

/// Pause new admissions when global CPU usage ≥ this percent.
const CPU_PAUSE_PCT: f32 = 70.0;
/// Resume admitting once CPU drops below this (hysteresis vs `CPU_PAUSE_PCT`).
const CPU_RESUME_PCT: f32 = 55.0;
/// Pause new admissions when used RAM ≥ this percent.
const MEM_PAUSE_PCT: f32 = 90.0;
/// Resume admitting once used RAM drops below this (hysteresis vs `MEM_PAUSE_PCT`).
const MEM_RESUME_PCT: f32 = 88.0;
/// How often to sample host load. Cheap (no process enumeration).
const SAMPLE_INTERVAL: Duration = Duration::from_secs(3);

// One soft budget for both queues, on top of the existing machine guard.
// Enforced on new admissions only. Running jobs can exceed this budget.
static WORKER_PRESSURE: AtomicBool = AtomicBool::new(false);

pub(crate) fn worker_pressure() -> bool {
    WORKER_PRESSURE.load(Ordering::Relaxed)
}

fn worker_hold(held: bool, used_mib: f64, budget_mib: u64) -> bool {
    if held {
        used_mib > budget_mib as f64 * 0.9
    } else {
        used_mib >= budget_mib as f64
    }
}

/// Run the governor loop forever, updating the tracker's resource gate. Spawned
/// once at engine startup (real-app context only; headless/test skips it).
pub async fn run(tracker: Arc<Mutex<ConcurrencyTracker>>) {
    let mut sampler = SystemMetricsSampler::new();
    let mut throttled = false;
    let budget_mib = std::env::var("PERSONAS_ECO_WORKER_MIB")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1536);
    loop {
        tokio::time::sleep(SAMPLE_INTERVAL).await;
        // The MCP pool must age out even when no further tool call arrives.
        super::mcp_tools::reap_idle_stdio();
        let m = sampler.sample();
        // The first sample has no valid CPU delta — skip it so we don't act on a
        // bogus 0% CPU reading.
        if !m.sample_valid {
            continue;
        }
        if crate::eco::PROFILE.enabled {
            let used_mib = super::resources::live_ram_share() * m.mem_total_mb as f64;
            let previous = worker_pressure();
            let held = worker_hold(previous, used_mib, budget_mib);
            if previous != held {
                WORKER_PRESSURE.store(held, Ordering::Relaxed);
                tracing::info!(
                    held,
                    used_mib,
                    budget_mib,
                    "Eco worker memory pressure changed"
                );
            }
        }
        let next = worker_pressure()
            || if throttled {
                // Resume only when BOTH metrics fall below their resume watermark.
                !(m.cpu_percent < CPU_RESUME_PCT && m.mem_used_percent < MEM_RESUME_PCT)
            } else {
                // Pause when EITHER metric exceeds its pause watermark.
                m.cpu_percent >= CPU_PAUSE_PCT || m.mem_used_percent >= MEM_PAUSE_PCT
            };
        if next != throttled {
            throttled = next;
            tracker.lock().await.set_resource_throttled(throttled);
            tracing::info!(
                cpu_percent = m.cpu_percent,
                mem_used_percent = m.mem_used_percent,
                throttled,
                "Resource governor: admission {}",
                if throttled {
                    "PAUSED (high system load)"
                } else {
                    "resumed (load recovered)"
                }
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eco_worker_budget_has_headroom_and_recovers_on_empty_samples() {
        assert!(!worker_hold(false, 999.0, 1000));
        assert!(worker_hold(false, 1000.0, 1000));
        assert!(worker_hold(true, 901.0, 1000));
        assert!(!worker_hold(true, 900.0, 1000));
        assert!(!worker_hold(true, 0.0, 1000));
    }
}
