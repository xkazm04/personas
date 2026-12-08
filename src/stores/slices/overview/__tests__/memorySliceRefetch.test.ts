/**
 * A follow-up read keeps the filters on screen. Resolving a conflict, running a
 * review and delete-all each re-read the list with an argument-less
 * `fetchMemories()`, which replaced the filtered rows with the default first
 * page (no search, no agent, default tier) while the filter chips stayed set.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const listMemoriesWithStats = vi.fn();
const reviewMemoriesWithCli = vi.fn();

vi.mock('@/api/overview/memories', () => ({
  listMemoriesWithStats: (...a: unknown[]) => listMemoriesWithStats(...a),
  reviewMemoriesWithCli: (...a: unknown[]) => reviewMemoriesWithCli(...a),
  reflectMemoriesWithCli: vi.fn(),
  createMemory: vi.fn(),
  deleteMemory: vi.fn(),
  mergeMemoriesAtomic: vi.fn(),
  updateMemoryTier: vi.fn(),
}));

import { create } from 'zustand';
import { createMemorySlice } from '../memorySlice';
import type { OverviewStore } from '../../../storeTypes';

function makeStore() {
  return create<OverviewStore>()((...a) => ({
    error: null,
    errorKind: null,
    ...createMemorySlice(...a),
  }) as OverviewStore);
}

const page = (ids: string[]) => ({
  memories: ids.map((id) => ({ id })),
  total: ids.length,
  stats: { total: ids.length, avg_importance: 0, category_counts: [], agent_counts: [] },
});

// listMemoriesWithStats(persona, category, search, tier, limit, offset, sortCol, sortDir)
const FILTERED_CALL = ['p1', undefined, 'x', '!archive', 40, 0, 'importance', 'desc'];

beforeEach(() => {
  listMemoriesWithStats.mockReset();
  reviewMemoriesWithCli.mockReset();
  listMemoriesWithStats.mockResolvedValue(page(['a']));
});

describe('memorySlice refetchMemories', () => {
  it('replays the last non-append filters from offset 0', async () => {
    const store = makeStore();
    await store.getState().fetchMemories({ persona_id: 'p1', search: 'x', sort_column: 'importance', sort_direction: 'desc' });
    // A load-more page must not become the remembered view.
    await store.getState().fetchMemories({ persona_id: 'p1', search: 'x', sort_column: 'importance', sort_direction: 'desc', offset: 40, append: true });
    listMemoriesWithStats.mockClear();

    await store.getState().refetchMemories();
    expect(listMemoriesWithStats).toHaveBeenCalledTimes(1);
    expect(listMemoriesWithStats).toHaveBeenCalledWith(...FILTERED_CALL);
  });

  it('a review refreshes the list under the same filters', async () => {
    reviewMemoriesWithCli.mockResolvedValue({ details: [] });
    const store = makeStore();
    await store.getState().fetchMemories({ persona_id: 'p1', search: 'x', sort_column: 'importance', sort_direction: 'desc' });
    listMemoriesWithStats.mockClear();

    await store.getState().reviewMemories('p1');
    expect(listMemoriesWithStats).toHaveBeenCalledWith(...FILTERED_CALL);
  });

  it('the latest-wins guard still drops a stale read the refetch overtakes', async () => {
    const store = makeStore();
    let releaseSlow: (v: unknown) => void = () => undefined;
    listMemoriesWithStats.mockImplementationOnce(() => new Promise((r) => { releaseSlow = r; }));
    const slow = store.getState().fetchMemories({ persona_id: 'p1' });
    listMemoriesWithStats.mockResolvedValueOnce(page(['fresh']));
    await store.getState().refetchMemories();
    releaseSlow(page(['stale']));
    await slow;
    expect(store.getState().memories.map((m) => m.id)).toEqual(['fresh']);
  });
});
