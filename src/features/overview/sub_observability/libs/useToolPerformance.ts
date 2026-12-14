/**
 * Tool latency and reliability over the page's window, from `get_tool_performance_summary`.
 *
 * Lifted out of `ToolPerformanceSection` on 2026-10-04 because the surface became two levels:
 * the layer-1 card shows the tool count and the worst error rate, the layer-2 section shows the
 * table, and they must not be two reads of the same command. The dashboard calls this once and
 * hands the result to both (docs/design/overview-loading.md law 6: a region retires its OWN
 * placeholder, which is about per-region settle, not about fetching the same thing twice).
 */
import { useEffect, useState } from 'react';
import { getToolPerformanceSummary } from '@/api/agents/tools';
import type { ToolPerformanceSummary } from '@/lib/bindings/ToolPerformanceSummary';
import { silentCatch } from '@/lib/silentCatch';

/**
 * The backend's own default range (`get_tool_performance_summary`, `limit.unwrap_or(50)`), ranked
 * by run count. This was 8: the layer-1 card then counted, summed and graded health over the 8
 * busiest tools only, so a rarely used tool failing every run never entered the read and the
 * Tools mark stayed green. A window with more distinct tools than this is still cut; the section
 * says so (`isToolReadCapped`) rather than adding a second query.
 */
export const TOOL_PERFORMANCE_LIMIT = 50;
const LIMIT = TOOL_PERFORMANCE_LIMIT;

/** True when the read came back full, so tools beyond the busiest LIMIT may be missing. */
export function isToolReadCapped(rows: readonly unknown[]): boolean {
  return rows.length >= TOOL_PERFORMANCE_LIMIT;
}

export interface ToolPerformance {
  rows: ToolPerformanceSummary[];
  /** In flight, nothing more: ghosts render only into emptiness. */
  loading: boolean;
  failed: boolean;
}

export function useToolPerformance(since: string, personaId?: string): ToolPerformance {
  const [rows, setRows] = useState<ToolPerformanceSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setFailed(false);
    void (async () => {
      try {
        const r = await getToolPerformanceSummary(since, personaId, LIMIT);
        if (!cancelled) setRows(r);
      } catch (err) {
        if (cancelled) return;
        silentCatch('useToolPerformance:getToolPerformanceSummary')(err);
        setFailed(true);
      } finally {
        if (!cancelled) setLoading(false);
      }
    })();
    return () => { cancelled = true; };
  }, [since, personaId]);

  return { rows, loading, failed };
}

/** Worst error rate across the tools read, 0 when none ran. */
export function worstErrorRate(rows: readonly ToolPerformanceSummary[]): number {
  return rows.reduce((worst, r) => {
    const runs = Number(r.total_runs);
    return runs > 0 ? Math.max(worst, Number(r.error_runs) / runs) : worst;
  }, 0);
}
