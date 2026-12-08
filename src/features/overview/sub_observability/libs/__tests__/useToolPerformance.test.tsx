/**
 * The Tools card grades health from the read this hook makes. The read asked
 * for the 8 busiest tools only, so a rarely used tool failing every run never
 * entered it: the card counted 8 tools and stayed green.
 */
import { renderHook, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { ToolPerformanceSummary } from '@/lib/bindings/ToolPerformanceSummary';

const tool = (name: string, runs: number, errors: number) => ({
  tool_name: name, tool_type: 'mcp', total_runs: runs, error_runs: errors,
  avg_duration_ms: 10, max_duration_ms: 20,
}) as unknown as ToolPerformanceSummary;

// Nine tools in the window; the least-run one fails every time. The backend
// ranks by run count and applies the requested limit, as this fake does.
const WINDOW = [
  ...Array.from({ length: 8 }, (_, i) => tool(`busy-${i}`, 100 - i, 0)),
  tool('rare', 5, 5),
];
const getToolPerformanceSummary = vi.fn(async (_since: string, _p?: string, limit = 50) => WINDOW.slice(0, limit));
vi.mock('@/api/agents/tools', () => ({
  getToolPerformanceSummary: (since: string, p?: string, limit?: number) => getToolPerformanceSummary(since, p, limit),
}));

import { isToolReadCapped, TOOL_PERFORMANCE_LIMIT, useToolPerformance, worstErrorRate } from '../useToolPerformance';

describe('useToolPerformance', () => {
  it('reads past the busiest 8, so a rarely used failing tool sets the worst error rate', async () => {
    const { result } = renderHook(() => useToolPerformance('2026-12-01T00:00:00Z'));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.rows).toHaveLength(9);
    expect(worstErrorRate(result.current.rows)).toBe(1);
    expect(getToolPerformanceSummary.mock.calls[0]![2]).toBe(TOOL_PERFORMANCE_LIMIT);
  });

  it('says a read is capped only when it came back full', () => {
    expect(isToolReadCapped(WINDOW)).toBe(false);
    expect(isToolReadCapped(Array.from({ length: TOOL_PERFORMANCE_LIMIT }))).toBe(true);
  });
});
