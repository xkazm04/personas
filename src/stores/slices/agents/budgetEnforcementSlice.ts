import type { StateCreator } from "zustand";
import type { AgentStore } from "../../storeTypes";
import type { PersonaMonthlySpend } from "@/lib/bindings/PersonaMonthlySpend";
import { getAllMonthlySpend } from "@/api/overview/observability";
import { deduplicateFetch } from "@/lib/utils/deduplicateFetch";
import { createLogger } from "@/lib/log";

const logger = createLogger("budget");

// -- Budget enforcement lifecycle ---------------------------------------
//
// Budget enforcement connects the spend-tracking system to the execution
// pipeline so exceeding a budget has real consequences:
//
//   spend / max_budget_usd >= 1.0  ->  persona is "budget-paused"
//     - The Run button is disabled; the only way forward is raising the
//       budget (or waiting for the monthly reset)
//     - A warning badge appears in the UI
//
//   spend / max_budget_usd >= 0.8  ->  "budget-warning"
//     - Warning indicators appear but execution continues
//
// The backend enforces the same cap: `execute_persona` refuses a run whose
// monthly spend has reached the budget, using the shared
// MONTHLY_SPEND_PREDICATE this slice's feed also reads, and it takes no
// override. That is why there is no "run anyway" for an exceeded budget:
// a client-side override could only unblock a button whose press the
// backend then refuses. This slice mirrors the gate so the refusal is
// shown before the press, not after.
//
// Stale data (fetch failed or older than BUDGET_TTL_MS) is a different
// case: the client cannot tell whether the cap is reached, so it blocks
// fail-closed but lets the user override for the session. That override
// does not contradict the backend - the run still reaches the server gate,
// which decides on fresh numbers.

/** How long cached budget data is considered fresh (ms). */
export const BUDGET_TTL_MS = 60_000; // 1 minute

export type BudgetStatus = 'ok' | 'warning' | 'exceeded' | 'stale';

export interface PersonaBudgetState {
  personaId: string;
  name: string;
  spend: number;
  maxBudget: number | null;
  ratio: number;
  status: BudgetStatus;
}

export interface BudgetEnforcementSlice {
  // State
  budgetSpendMap: Map<string, PersonaBudgetState>;
  budgetEnforcementLoading: boolean;
  budgetStale: boolean;
  /** Epoch-ms when budget data was last successfully fetched. */
  budgetLastFetchedAt: number | null;
  /** Set of persona IDs where user explicitly overrode stale-budget blocking (session-scoped) */
  budgetStaleOverrides: Set<string>;

  // Actions
  fetchBudgetSpend: () => Promise<void>;
  /** Check if a persona is budget-gated. Returns the status. */
  getBudgetStatus: (personaId: string) => BudgetStatus;
  /** Returns true if execution should be blocked (exceeded, or stale without a stale override) */
  isBudgetBlocked: (personaId: string) => boolean;
  /** User explicitly overrides stale-budget blocking for this persona (session-scoped) */
  overrideStaleBudget: (personaId: string) => void;
  /** Clear all overrides (e.g. on budget refresh) */
  clearBudgetOverrides: () => void;
  /** Invalidate cached budget data, triggering a re-fetch. Data is marked stale (fail-closed) until refresh completes. */
  invalidateBudgetCache: (personaId?: string) => void;
}

function deriveStatus(spend: number, maxBudget: number | null): { ratio: number; status: BudgetStatus } {
  if (!maxBudget || maxBudget <= 0) return { ratio: 0, status: 'ok' };
  const ratio = spend / maxBudget;
  if (ratio >= 1.0) return { ratio, status: 'exceeded' };
  if (ratio >= 0.8) return { ratio, status: 'warning' };
  return { ratio, status: 'ok' };
}

function buildMap(rows: PersonaMonthlySpend[]): Map<string, PersonaBudgetState> {
  const map = new Map<string, PersonaBudgetState>();
  for (const row of rows) {
    const { ratio, status } = deriveStatus(row.spend, row.max_budget_usd);
    map.set(row.id, {
      personaId: row.id,
      name: row.name,
      spend: row.spend,
      maxBudget: row.max_budget_usd,
      ratio,
      status,
    });
  }
  return map;
}

export const createBudgetEnforcementSlice: StateCreator<AgentStore, [], [], BudgetEnforcementSlice> = (set, get) => ({
  budgetSpendMap: new Map(),
  budgetEnforcementLoading: false,
  budgetStale: false,
  budgetLastFetchedAt: null,
  budgetStaleOverrides: new Set(),

  fetchBudgetSpend: deduplicateFetch('budgetSpend', async () => {
    set({ budgetEnforcementLoading: true });
    try {
      const result = await getAllMonthlySpend();
      set({ budgetSpendMap: buildMap(result.items), budgetEnforcementLoading: false, budgetStale: false, budgetLastFetchedAt: Date.now() });
    } catch (err) {
      logger.warn("fetchBudgetSpend failed — budget enforcement active (fail-closed)", { error: String(err) });
      set({ budgetEnforcementLoading: false, budgetStale: true });
    }
  }),

  getBudgetStatus: (personaId: string) => {
    // Pure read: never mutate the store here — see budgetEnforcementLoading
    // side-effect note above `deduplicateFetch`. Passive refresh on
    // staleness/TTL-expiry is handled out-of-band by the sidebar's 30s
    // poller (useBadgeCounts -> fetchBudgetSpend), not by this getter, so
    // components can call it safely from a render-time selector.
    const state = get();
    if (state.budgetStale) return 'stale';
    // Treat cache as stale if it's older than the TTL
    if (state.budgetLastFetchedAt !== null && Date.now() - state.budgetLastFetchedAt > BUDGET_TTL_MS) {
      return 'stale';
    }
    const entry = state.budgetSpendMap.get(personaId);
    // Fail-closed: if budget data has been fetched before but this persona
    // has no entry, treat as stale rather than ok to prevent a fail-open window
    // (e.g. during cache invalidation re-fetch).
    if (!entry && state.budgetLastFetchedAt !== null) return 'stale';
    return entry?.status ?? 'ok';
  },

  isBudgetBlocked: (personaId: string) => {
    // Pure read — see getBudgetStatus comment above.
    const state = get();
    // Fail closed: if budget data is stale, block unless user explicitly overrode
    if (state.budgetStale) {
      return !state.budgetStaleOverrides.has(personaId);
    }
    if (state.budgetLastFetchedAt !== null && Date.now() - state.budgetLastFetchedAt > BUDGET_TTL_MS) {
      return !state.budgetStaleOverrides.has(personaId);
    }
    const entry = state.budgetSpendMap.get(personaId);
    // Fail-closed: missing entry after initial fetch means data is in-flight
    // (e.g. during invalidation re-fetch) — block unless user overrode stale
    if (!entry) {
      if (state.budgetLastFetchedAt !== null) return !state.budgetStaleOverrides.has(personaId);
      return false;
    }
    // Exceeded is not overridable: the backend gate refuses the run (see header).
    return entry.status === 'exceeded';
  },

  overrideStaleBudget: (personaId: string) => {
    set((state) => {
      const next = new Set(state.budgetStaleOverrides);
      next.add(personaId);
      return { budgetStaleOverrides: next };
    });
  },

  clearBudgetOverrides: () => {
    set({ budgetStaleOverrides: new Set() });
  },

  invalidateBudgetCache: (_personaId?: string) => {
    // Mark data as stale but preserve existing entries so enforcement
    // remains fail-closed until the re-fetch completes.
    set({ budgetStale: true });
    // Fire-and-forget re-fetch so fresh data arrives quickly
    void get().fetchBudgetSpend();
  },
});
