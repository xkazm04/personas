// Distance-to-target pace math, shared by the KPI overview model and the
// estate's next-move ranking. (The per-KPI row model and the recharts bar
// renderer that used to live here served only the retired KpiSignalBoard.)
import type { DevKpi } from '@/lib/bindings/DevKpi';
import { kpiProgressPct } from './kpiMath';

/** Progress toward target as 0–115% (overshoot visible), direction-aware. */
export function distancePct(kpi: DevKpi): number | null {
  const pct = kpiProgressPct(kpi);
  if (pct != null) return Math.min(115, pct);
  // No baseline: simple ratio against the target.
  const { current_value: cur, target_value: target } = kpi;
  if (cur == null || target == null || target === 0) return null;
  const ratio = kpi.direction === 'down' ? target / Math.max(cur, 1e-9) : cur / target;
  return Math.min(115, Math.round(ratio * 100));
}
