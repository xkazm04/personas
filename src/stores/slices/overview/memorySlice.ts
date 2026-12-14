import type { StateCreator } from "zustand";
import type { OverviewStore } from "../../storeTypes";
import { reportError } from "../../storeTypes";
import type { PersonaMemory } from "@/lib/types/types";
import type { MemoryStats, MemoryReviewResult, MemoryTier } from "@/api/overview/memories";
import type { MemoryAction } from "@/features/overview/sub_memories/libs/memoryActions";
import { extractActionsFromReview, loadActions, saveActions } from "@/features/overview/sub_memories/libs/memoryActions";
import { createMemory, deleteMemory, listMemoriesWithStats, mergeMemoriesAtomic, reflectMemoriesWithCli, reviewMemoriesWithCli, updateMemoryTier } from "@/api/overview/memories";
import { createLatestWins } from "../../util/latestWins";
import { extractMessage } from "@/lib/silentCatch";


export type MemoryFetchFilters = { persona_id?: string; category?: string; search?: string; tier?: import("@/api/overview/memories").MemoryTierFilter; sort_column?: string; sort_direction?: string; limit?: number; offset?: number; append?: boolean };

export interface MemorySlice {
  // State
  memories: PersonaMemory[];
  memoriesTotal: number;
  /** True while fetchMemories is in flight — lets the page show a skeleton
   *  instead of flashing the "no memories yet" empty state before results land. */
  memoriesLoading: boolean;
  /** Non-null when the last fetchMemories rejected — lets the page show an
   *  error + retry card instead of the misleading "no memories yet" empty state. */
  memoriesError: string | null;
  memoryStats: MemoryStats | null;
  memoryActions: MemoryAction[];

  // Background CLI review state — kept in the store so the in-flight task
  // and its result survive overview tab navigation. The Knowledge tab can
  // unmount mid-review and the user expects to come back to either an
  // in-progress spinner or the completed result, not a fresh button.
  memoryReviewRunning: boolean;
  memoryReviewResult: MemoryReviewResult | null;
  memoryReviewError: string | null;

  // Actions
  fetchMemories: (filters?: MemoryFetchFilters) => Promise<void>;
  /** Re-read the first page with the filters of the last non-append
   *  `fetchMemories`, so a follow-up read (after a conflict resolution, a
   *  review, a delete-all) never swaps the filtered list for the default one
   *  while the filter chips on screen stay as they were. */
  refetchMemories: () => Promise<void>;
  createMemory: (input: { persona_id: string; title: string; content: string; category: string; importance: number; tags: string[] }) => Promise<boolean>;
  deleteMemory: (id: string) => Promise<void>;
  mergeMemories: (
    input: { persona_id: string; title: string; content: string; category: string; importance: number; tags: string[] },
    deleteIdA: string,
    deleteIdB: string,
  ) => Promise<boolean>;
  /** Returns null (without starting a new review) if a review is already
   *  in flight and no prior result exists yet to return instead. */
  reviewMemories: (personaId?: string) => Promise<MemoryReviewResult | null>;
  /** Reflection pass (Memory Engine v2): consolidate related memories into
   *  insights with provenance. Proposal-mode only; per-persona. Shares the
   *  memoryReview* running/result/error state with reviewMemories — the UI
   *  treats both as "an LLM memory pass is in flight". Returns null under
   *  the same already-running-with-no-prior-result condition as reviewMemories. */
  reflectMemories: (personaId: string, instructions?: string) => Promise<MemoryReviewResult | null>;
  clearMemoryReviewResult: () => void;
  setMemoryTier: (id: string, tier: MemoryTier) => Promise<void>;
  dismissMemoryAction: (actionId: string) => void;
  loadMemoryActions: () => void;
}

/** Incrementally update stats after adding a memory. */
function statsAfterCreate(prev: MemoryStats | null, memory: PersonaMemory): MemoryStats {
  if (!prev) return { total: 1, avg_importance: memory.importance, category_counts: [[memory.category, 1]], agent_counts: [[memory.persona_id, 1]] };
  const newTotal = prev.total + 1;
  return {
    total: newTotal,
    avg_importance: (prev.avg_importance * prev.total + memory.importance) / newTotal,
    category_counts: incrementCountEntry(prev.category_counts, memory.category),
    agent_counts: incrementCountEntry(prev.agent_counts, memory.persona_id),
  };
}

/** Incrementally update stats after removing a memory. */
function statsAfterDelete(prev: MemoryStats | null, memory: PersonaMemory): MemoryStats | null {
  if (!prev) return null;
  const newTotal = Math.max(0, prev.total - 1);
  return {
    total: newTotal,
    avg_importance: newTotal > 0 ? (prev.avg_importance * prev.total - memory.importance) / newTotal : 0,
    category_counts: decrementCountEntry(prev.category_counts, memory.category),
    agent_counts: decrementCountEntry(prev.agent_counts, memory.persona_id),
  };
}

function incrementCountEntry(entries: Array<[string, number]>, key: string): Array<[string, number]> {
  const idx = entries.findIndex(([k]) => k === key);
  if (idx === -1) return [...entries, [key, 1]];
  return entries.map(([k, v]) => [k, k === key ? v + 1 : v] as [string, number]);
}

function decrementCountEntry(entries: Array<[string, number]>, key: string): Array<[string, number]> {
  return entries.map(([k, v]) => [k, k === key ? v - 1 : v] as [string, number]).filter(([, v]) => v > 0);
}

export const createMemorySlice: StateCreator<OverviewStore, [], [], MemorySlice> = (set, get) => {
  // Only the latest fetch writes to state. Same shape as
  // `cronAgentsSlice.fetchCronAgents`.
  const latestWins = createLatestWins();
  // The filters of the last non-append read: what the list on screen shows.
  let lastFilters: MemoryFetchFilters = {};

  return {
  memories: [],
  memoriesTotal: 0,
  memoriesLoading: false,
  memoriesError: null,
  memoryStats: null,
  memoryActions: loadActions(),
  memoryReviewRunning: false,
  memoryReviewResult: null,
  memoryReviewError: null,

  fetchMemories: async (filters?) => {
    const token = latestWins.next();
    const append = !!filters?.append;
    const offset = filters?.offset ?? 0;
    if (!append) {
      const { append: _a, offset: _o, ...rest } = filters ?? {};
      lastFilters = rest;
    }
    if (!append) set({ memoriesLoading: true, memoriesError: null });
    try {
      const limit = filters?.limit ?? 40;
      const result = await listMemoriesWithStats(
        filters?.persona_id,
        filters?.category,
        filters?.search,
        // Default the list to the non-archived view; an explicit Archived
        // filter passes "archive" to surface curated-out memories.
        filters?.tier ?? "!archive",
        limit,
        offset,
        filters?.sort_column,
        filters?.sort_direction,
      );
      // Discard stale responses — a newer fetch is already in-flight.
      if (!latestWins.isCurrent(token)) return;
      set((state) => ({
        memories: append
          ? [
              ...state.memories,
              ...result.memories.filter((m) => !state.memories.some((x) => x.id === m.id)),
            ]
          : result.memories,
        memoriesTotal: result.total,
        memoryStats: result.stats,
        memoriesLoading: false,
      }));
    } catch (err) {
      if (!latestWins.isCurrent(token)) return;
      reportError(err, "Failed to fetch memories", set);
      // extractMessage, not `instanceof Error ? .. : String(err)`: IPC rejects
      // with an AppError object, which String() turns into "[object Object]"
      // and the page's resolveErrorTranslated can only call generic.
      set({ memoriesLoading: false, memoriesError: extractMessage(err) });
    }
  },

  refetchMemories: () => get().fetchMemories({ ...lastFilters, offset: 0 }),

  createMemory: async (input) => {
    try {
      const created = await createMemory({
        persona_id: input.persona_id,
        title: input.title,
        content: input.content,
        category: input.category,
        importance: input.importance,
        tags: input.tags,
        source_execution_id: null,
        use_case_id: null,
      });
      set((state) => ({
        memories: [created, ...state.memories],
        memoriesTotal: state.memoriesTotal + 1,
        memoryStats: statsAfterCreate(state.memoryStats, created),
      }));
      return true;
    } catch (err) {
      reportError(err, "Failed to create memory", set);
      return false;
    }
  },

  deleteMemory: async (id) => {
    try {
      await deleteMemory(id);
      set((state) => {
        const deleted = state.memories.find((m) => m.id === id);
        return {
          memories: state.memories.filter((m) => m.id !== id),
          memoriesTotal: Math.max(0, state.memoriesTotal - 1),
          memoryStats: deleted ? statsAfterDelete(state.memoryStats, deleted) : state.memoryStats,
        };
      });
    } catch (err) {
      reportError(err, "Failed to delete memory", set);
    }
  },

  mergeMemories: async (input, deleteIdA, deleteIdB) => {
    try {
      const merged = await mergeMemoriesAtomic(
        {
          persona_id: input.persona_id,
          title: input.title,
          content: input.content,
          category: input.category,
          importance: input.importance,
          tags: input.tags,
          source_execution_id: null,
          use_case_id: null,
        },
        deleteIdA,
        deleteIdB,
      );
      set((state) => {
        const removedA = state.memories.find((m) => m.id === deleteIdA);
        const removedB = state.memories.find((m) => m.id === deleteIdB);
        const remaining = state.memories.filter((m) => m.id !== deleteIdA && m.id !== deleteIdB);
        let stats = state.memoryStats;
        if (removedA) stats = statsAfterDelete(stats, removedA);
        if (removedB) stats = statsAfterDelete(stats, removedB);
        stats = statsAfterCreate(stats, merged);
        const removedCount = (removedA ? 1 : 0) + (removedB ? 1 : 0);
        return {
          memories: [merged, ...remaining],
          memoriesTotal: Math.max(0, state.memoriesTotal - removedCount + 1),
          memoryStats: stats,
        };
      });
      return true;
    } catch (err) {
      reportError(err, "Failed to merge memories", set);
      return false;
    }
  },

  reviewMemories: async (personaId?) => {
    // Guard against double-clicks while a review is already running.
    if (get().memoryReviewRunning) return get().memoryReviewResult;
    set({ memoryReviewRunning: true, memoryReviewResult: null, memoryReviewError: null });
    try {
      const memoriesBefore = get().memories;
      const result = await reviewMemoriesWithCli(personaId);
      // Refresh memories list after review, under the filters on screen.
      await get().refetchMemories();

      // Extract actionable rules from high-scoring memories (8+)
      if (result.details.length > 0) {
        const newActions = extractActionsFromReview(result.details, memoriesBefore);
        if (newActions.length > 0) {
          const all = [...get().memoryActions, ...newActions];
          saveActions(all);
          set({ memoryActions: all });
        }
      }

      set({ memoryReviewRunning: false, memoryReviewResult: result });
      return result;
    } catch (err) {
      const message = extractMessage(err);
      set({ memoryReviewRunning: false, memoryReviewError: message });
      reportError(err, "Failed to review memories", set);
      throw err;
    }
  },

  reflectMemories: async (personaId, instructions?) => {
    if (get().memoryReviewRunning) return get().memoryReviewResult;
    set({ memoryReviewRunning: true, memoryReviewResult: null, memoryReviewError: null });
    try {
      const result = await reflectMemoriesWithCli(personaId, instructions);
      // Reflection never mutates live rows (proposal-mode), so no list
      // refresh is needed until the user applies the proposal.
      set({ memoryReviewRunning: false, memoryReviewResult: result });
      return result;
    } catch (err) {
      const message = extractMessage(err);
      set({ memoryReviewRunning: false, memoryReviewError: message });
      reportError(err, "Failed to reflect on memories", set);
      throw err;
    }
  },

  clearMemoryReviewResult: () => {
    set({ memoryReviewResult: null, memoryReviewError: null });
  },

  setMemoryTier: async (id, tier) => {
    try {
      await updateMemoryTier(id, tier);
      set((state) => ({
        memories: state.memories.map((m) =>
          m.id === id ? { ...m, tier } : m,
        ),
      }));
    } catch (err) {
      reportError(err, "Failed to update memory tier", set);
    }
  },

  dismissMemoryAction: (actionId) => {
    const updated = get().memoryActions.map((a) =>
      a.id === actionId ? { ...a, dismissed: true } : a,
    );
    saveActions(updated);
    set({ memoryActions: updated });
  },

  loadMemoryActions: () => {
    set({ memoryActions: loadActions() });
  },
}; };
