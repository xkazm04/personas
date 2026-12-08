import type { DevContext, MemoryCoverage } from '@/api/devTools/devTools';

export interface PipelineRow {
  context: DevContext;
  /** Matched lens KEYS for this context (agent keys, best match first). */
  lenses: string[];
  /** Fresh Memory-Ledger nodes attributed to this context (30d); 0 = uncovered,
   *  null = the coverage read failed and the count is unknown. */
  freshNodes: number | null;
}

/**
 * Rows for the Coverage pipeline, least-covered first. Counts come from
 * `dev_tools_memory_coverage().perContext`, the same windowed read as the
 * header's `covered`. With no coverage (a failed read) every count is unknown
 * and the rows keep name order: nothing is ranked as "uncovered" on no data.
 */
export function rankByCoverage(
  contexts: DevContext[],
  coverage: MemoryCoverage | null,
  lensesFor: (c: DevContext) => string[],
): PipelineRow[] {
  const fresh = new Map((coverage?.perContext ?? []).map((c) => [c.contextId, c.freshNodes]));
  return contexts
    .map((c) => ({
      context: c,
      lenses: lensesFor(c),
      freshNodes: coverage ? (fresh.get(c.id) ?? 0) : null,
    }))
    .sort((a, b) => (a.freshNodes ?? 0) - (b.freshNodes ?? 0) || a.context.name.localeCompare(b.context.name));
}
