import { useEffect } from 'react';
import { useOverviewStore } from '@/stores/overviewStore';
import { silentCatch } from '@/lib/silentCatch';

/**
 * App-wide alert DELIVERY. Lives in BackgroundServices (always mounted).
 *
 * It does not evaluate rules. The Rust loop
 * (src-tauri/src/commands/execution/alert_evaluator.rs) is the one evaluator:
 * it reads each rule against a 1-day window scoped to the rule's persona,
 * applies the cooldown, persists the fire, opens the incident and runs with
 * the UI closed. This loop used to evaluate the same rules a second time over
 * an 8-day fleet-wide window; it ticked at mount, 30 s before the server's
 * first pass, fired against the wrong question and its persisted row muted the
 * server's alert for the hour. Now each tick force-reads `fired_alerts` and
 * turns rows fired during this session into toasts, once
 * (`surfaceFiredAlerts`), so a server-fired alert reaches the open app within
 * one tick.
 *
 * The hook keeps its historical name so BackgroundServices does not change.
 *
 * Deliberately NOT routed through `usePolling`/pollingCoordinator visibility
 * gating (long-session hygiene pass, see BackgroundServices): a user configures
 * alerts for exactly the moment the window is minimized, so gating on
 * `document.hidden` would silently stop the toasts when the app leaves focus.
 */
const ALERT_DELIVERY_INTERVAL_MS = 60_000;

export function useGlobalAlertEvaluator(): void {
  useEffect(() => {
    let cancelled = false;
    let running = false;

    const run = async () => {
      // A slow history read must not overlap the next tick.
      if (running) return;
      running = true;
      try {
        await useOverviewStore.getState().fetchAlertHistory(true);
        if (cancelled) return;
        useOverviewStore.getState().surfaceFiredAlerts();
      } catch (err) {
        if (!cancelled) silentCatch('useGlobalAlertEvaluator')(err);
      } finally {
        running = false;
      }
    };

    void run();
    const id = setInterval(() => void run(), ALERT_DELIVERY_INTERVAL_MS);
    return () => {
      cancelled = true;
      clearInterval(id);
    };
  }, []);
}
