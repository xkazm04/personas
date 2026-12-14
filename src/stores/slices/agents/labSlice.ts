import type { StateCreator } from "zustand";
import type { AgentStore } from "../../storeTypes";
import { reportError } from "../../storeTypes";
import { createLogger } from "@/lib/log";
import type { LabArenaRun } from "@/lib/bindings/LabArenaRun";
import type { LabArenaResult } from "@/lib/bindings/LabArenaResult";
import type { LabAbRun } from "@/lib/bindings/LabAbRun";
import type { LabAbResult } from "@/lib/bindings/LabAbResult";
import type { LabMatrixRun } from "@/lib/bindings/LabMatrixRun";
import type { LabMatrixResult } from "@/lib/bindings/LabMatrixResult";
import type { LabEvalRun } from "@/lib/bindings/LabEvalRun";
import type { LabEvalResult } from "@/lib/bindings/LabEvalResult";
import type { LabUserRating } from "@/lib/bindings/LabUserRating";
import type { LabVersionRating } from "@/lib/bindings/LabVersionRating";
import type { LabVersionEconomics } from "@/lib/bindings/LabVersionEconomics";
import type { PersonaPromptVersion } from "@/lib/bindings/PersonaPromptVersion";
import type { LabRunStatus } from "@/lib/bindings/LabRunStatus";
import type { ModelTestConfig } from "@/api/agents/tests";
import * as api from "@/api/agents/lab";
import { createRunLifecycle } from "./runLifecycle";
import { useToastStore } from "@/stores/toastStore";
import { getActiveTranslations } from "@/i18n/useTranslation";
import * as Sentry from "@sentry/react";
import { createLatestWins } from "../../util/latestWins";

const logger = createLogger("lab-slice");

// Each mode owns its OWN lifecycle instance so concurrent runs don't clobber
// each other's running flag / progress. (Previously ab + eval reused the matrix
// lifecycle, so cancelling/finishing one mode flipped isMatrixRunning while
// another mode was still live, and progress events overwrote a shared field.)
const arenaLifecycle = createRunLifecycle('isArenaRunning', 'arenaProgress');
const abLifecycle = createRunLifecycle('isAbRunning', 'abProgress');
const matrixLifecycle = createRunLifecycle('isMatrixRunning', 'matrixProgress');
const evalLifecycle = createRunLifecycle('isEvalRunning', 'evalProgress');
// Legacy alias — panels that still check isLabRunning will see true if ANY mode is running
const labLifecycle = createRunLifecycle('isLabRunning', 'labProgress');

const RUN_HISTORY_LIMIT = 20;
const MAX_CACHED_RUN_RESULTS = 10;

export type LabMode = "arena" | "ab" | "matrix" | "eval" | "versions" | "breed" | "evolve" | "regression";

// -- Baseline Pinning (localStorage persistence) ----------------------

const BASELINE_STORAGE_KEY = 'dac-lab-baselines';

export interface BaselinePin {
  versionId: string;
  versionNumber: number;
  runId: string;
  pinnedAt: string;
}

/**
 * Load the per-persona baseline-pin map from localStorage, defending
 * against corrupted writes from outside this store. We require a plain
 * object record — anything else (array, string, number, null) is
 * treated as missing so the user never sees garbage "champion" fields.
 */
function loadBaselines(): Record<string, BaselinePin> {
  try {
    const raw = localStorage.getItem(BASELINE_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (
      parsed === null ||
      typeof parsed !== 'object' ||
      Array.isArray(parsed)
    ) {
      logger.warn(`Discarding corrupted baselines value (not a plain object)`, { type: typeof parsed });
      return {};
    }
    return parsed as Record<string, BaselinePin>;
  } catch { return {}; }
}

/**
 * Persist the baseline map. Returns `true` on success, `false` if the
 * write failed (typically `QuotaExceededError` on Safari private mode,
 * disk full, or another feature filling the quota). Caller is expected
 * to surface a toast and roll back any optimistic in-memory state on
 * `false` so the UI doesn't claim "pinned" while disk has nothing.
 */
function saveBaselines(baselines: Record<string, BaselinePin>): boolean {
  try {
    localStorage.setItem(BASELINE_STORAGE_KEY, JSON.stringify(baselines));
    return true;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    logger.warn(`Failed to persist baselines to localStorage: ${msg}`);
    Sentry.addBreadcrumb({
      category: 'lab.baseline',
      message: `saveBaselines failed: ${msg}`,
      level: 'warning',
    });
    return false;
  }
}

export interface LabRunProgress {
  runId?: string;
  mode: LabMode;
  phase: string;
  scenariosCount?: number;
  current?: number;
  total?: number;
  modelId?: string;
  scenarioName?: string;
  status?: LabRunStatus;
  scores?: { tool_accuracy?: number; output_quality?: number; protocol_compliance?: number };
  summary?: Record<string, unknown>;
  error?: string;
  elapsedMs?: number;
}

// -- CRUD Factory -------------------------------------------------
// Eliminates duplicated fetchRuns/cancel/fetchResults/deleteRun/startRun
// patterns across arena, ab, matrix, and eval modes.

type StoreSetter = Parameters<StateCreator<AgentStore, [], [], LabSlice>>[0];

interface LabCrudApi<TRun, TResult> {
  list: (personaId: string, limit?: number) => Promise<TRun[]>;
  results: (runId: string) => Promise<TResult[]>;
  remove: (id: string) => Promise<unknown>;
  cancel: (id: string) => Promise<unknown>;
}

interface LabCrudActions<TRun> {
  fetchRuns: (personaId: string) => Promise<void>;
  cancelRun: (runId: string) => Promise<void>;
  fetchResults: (runId: string) => Promise<void>;
  deleteRun: (runId: string) => Promise<void>;
  /** Wrap any start API call with lifecycle management. */
  wrapStart: <T extends unknown[]>(fn: (...args: T) => Promise<TRun>, ...args: T) => Promise<string | null>;
  /** The persona whose run this mode is tracking (for the sidebar orbit dot), or null. */
  owner: () => string | null;
  /** Record the persona a recovered run belongs to. */
  adoptOwner: (personaId: string) => void;
  /** Forget and answer the tracked persona: the run ended. */
  releaseOwner: () => string | null;
}

const TERMINAL_STATUSES: Set<LabRunStatus> = new Set(["completed", "failed", "cancelled"]);

// Run ids (keyed `${label}:${runId}`) whose results were fetched while the run
// was ALREADY terminal — i.e. genuinely final. Only these may be served from
// cache without a re-fetch; caching mid-run partial results and short-circuiting
// the moment the status flipped served stale/incomplete results forever.
const finalizedResultIds = new Set<string>();

function createLabCrud<TRun extends { id: string; status: LabRunStatus }, TResult>(
  runsKey: keyof AgentStore,
  resultsMapKey: keyof AgentStore,
  label: string,
  calls: LabCrudApi<TRun, TResult>,
  set: StoreSetter,
  getState: () => AgentStore,
  lifecycle?: ReturnType<typeof createRunLifecycle>,
): LabCrudActions<TRun> {
  const lc = lifecycle ?? labLifecycle;
  // Only the latest in-flight `fetchRuns` call for THIS mode is allowed to
  // write `runsKey` — see createLatestWins() for why. Without this, switching
  // the selected persona twice in quick succession can let the first
  // persona's slower response resolve after the second's, showing another
  // persona's run history.
  const fetchRunsLatestWins = createLatestWins();
  // The persona this mode's run belongs to. Each mode runs one at a time (its
  // own lifecycle), so one slot per mode is the whole truth - and it is the
  // persona to drop from `labRunningPersonaIds` when the run ends, which is
  // NOT the selected persona once the operator has navigated away.
  let ownerPersonaId: string | null = null;
  const fetchRuns = async (personaId: string) => {
    const token = fetchRunsLatestWins.next();
    try {
      const runs = await calls.list(personaId, RUN_HISTORY_LIMIT);
      if (!fetchRunsLatestWins.isCurrent(token)) return;
      set({ [runsKey]: runs } as Partial<AgentStore>);
    } catch (err) {
      if (!fetchRunsLatestWins.isCurrent(token)) return;
      reportError(err, `Failed to fetch ${label} runs`, set, { action: `lab.${label}.fetchRuns` });
    }
  };
  return {
    owner: () => ownerPersonaId,
    adoptOwner: (personaId) => { ownerPersonaId = personaId; },
    releaseOwner: () => {
      const id = ownerPersonaId;
      ownerPersonaId = null;
      return id;
    },
    fetchRuns,
    cancelRun: async (runId) => {
      // Use the per-mode lifecycle (`lc`), not the legacy `labLifecycle`.
      // arena, ab, matrix, eval each pass their own RunLifecycle instance
      // with mode-specific state keys (isArenaRunning, isMatrixRunning, …).
      // Calling `labLifecycle.markCancelled` here only resets the legacy
      // `isLabRunning` flag and leaves the per-mode flag stuck `true` —
      // the cancel button stays visible, the launch button stays disabled,
      // and the persona orbit dot never clears until app restart.
      try {
        await calls.cancel(runId);
      } catch (err) {
        reportError(err, `Failed to cancel ${label} test`, set, { action: `lab.${label}.cancelRun` });
        // A failed cancel does not mean the run stopped: the worker may still
        // be running and spending. Re-read the run and mark it stopped only if
        // its row is terminal; otherwise keep it running so the operator cannot
        // launch a second run on top of one they believe is dead. The
        // lifecycle's safety timeout stays the backstop for a stuck flag.
        if (ownerPersonaId) await fetchRuns(ownerPersonaId);
        // `runsKey` holds this mode's TRun[] by construction (createLabCrud's caller pairs them).
        const row = (getState()[runsKey] as unknown as TRun[]).find((r) => r.id === runId);
        if (row && TERMINAL_STATUSES.has(row.status)) lc.markCancelled(set);
        return;
      }
      lc.markCancelled(set);
    },
    fetchResults: async (runId) => {
      try {
        const finalKey = `${label}:${runId}`;
        // Short-circuit ONLY when we have results that were fetched in a terminal
        // state (recorded below). A plain cache+terminal check would serve the
        // mid-run partial cache as if it were final the instant the status flipped.
        const state = getState();
        const cachedResults = (state[resultsMapKey] as unknown as Record<string, unknown[]>)[runId];
        if (cachedResults && finalizedResultIds.has(finalKey)) return;

        const results = await calls.results(runId);
        // If the run is terminal now, this fetch IS the final one — record it so
        // subsequent fetches can safely skip.
        const runNow = (getState()[runsKey] as unknown as TRun[]).find((r) => r.id === runId);
        if (runNow && TERMINAL_STATUSES.has(runNow.status)) {
          finalizedResultIds.add(finalKey);
        } else {
          finalizedResultIds.delete(finalKey);
        }
        set((state) => {
          const existing = state[resultsMapKey] as unknown as Record<string, unknown[]>;
          const updated = { ...existing, [runId]: results };
          // Evict oldest cached results when exceeding limit
          const keys = Object.keys(updated);
          if (keys.length > MAX_CACHED_RUN_RESULTS) {
            const toEvict = keys.slice(0, keys.length - MAX_CACHED_RUN_RESULTS);
            for (const k of toEvict) {
              if (k !== runId) {
                delete updated[k];
                finalizedResultIds.delete(`${label}:${k}`);
              }
            }
          }
          return { [resultsMapKey]: updated } as Partial<AgentStore>;
        });
      } catch (err) {
        reportError(err, `Failed to fetch ${label} results`, set, { action: `lab.${label}.fetchResults` });
      }
    },
    deleteRun: async (runId) => {
      try {
        await calls.remove(runId);
        finalizedResultIds.delete(`${label}:${runId}`);
        set((state) => {
          const resultsMap = state[resultsMapKey] as unknown as Record<string, unknown[]>;
          const { [runId]: _, ...rest } = resultsMap;
          const runs = state[runsKey] as unknown as TRun[];
          return {
            [runsKey]: runs.filter((r) => r.id !== runId),
            [resultsMapKey]: rest,
          } as Partial<AgentStore>;
        });
      } catch (err) {
        reportError(err, `Failed to delete ${label} run`, set, { action: `lab.${label}.deleteRun` });
      }
    },
    wrapStart: async (fn, ...args) => {
      // First arg of every lab start API is the personaId. Track it on the
      // running set so the sidebar orbit dots can show one orange dot per
      // persona with an active lab run.
      const personaId = typeof args[0] === 'string' ? (args[0] as string) : null;
      lc.markStarted(set);
      ownerPersonaId = personaId;
      if (personaId) {
        set((state) => {
          const next = Array.from(new Set([...(state as unknown as { labRunningPersonaIds?: string[] }).labRunningPersonaIds ?? [], personaId]));
          return { labRunningPersonaIds: next } as Partial<AgentStore>;
        });
      }
      try {
        const run = await fn(...args);
        return run.id;
      } catch (err) {
        lc.markFailed(set);
        if (ownerPersonaId === personaId) ownerPersonaId = null;
        if (personaId) {
          set((state) => {
            const ids = (state as unknown as { labRunningPersonaIds?: string[] }).labRunningPersonaIds ?? [];
            return { labRunningPersonaIds: ids.filter((id) => id !== personaId) } as Partial<AgentStore>;
          });
        }
        reportError(err, `Failed to start ${label} test`, set, { action: `lab.${label}.startRun` });
        return null;
      }
    },
  };
}

// -- Slice Interface ----------------------------------------------

export interface LabSlice {
  // Mode
  labMode: LabMode;
  setLabMode: (mode: LabMode) => void;

  // A/B pre-selection (for deep-linking from compare views)
  abPreselectedA: string | null;
  abPreselectedB: string | null;
  setAbPreselect: (a: string | null, b: string | null) => void;

  // Per-mode running state (allows concurrent runs)
  isArenaRunning: boolean;
  arenaProgress: LabRunProgress | null;
  isAbRunning: boolean;
  abProgress: LabRunProgress | null;
  isMatrixRunning: boolean;
  matrixProgress: LabRunProgress | null;
  isEvalRunning: boolean;
  evalProgress: LabRunProgress | null;
  // Legacy shared state (true if ANY mode is running)
  isLabRunning: boolean;
  labProgress: LabRunProgress | null;
  setLabProgress: (p: LabRunProgress | null) => void;
  finishLabRun: (mode?: LabMode) => void;
  /** personaIds with at least one active lab run. Feeds sidebar orbit dots. */
  labRunningPersonaIds: string[];

  // Arena
  arenaRuns: LabArenaRun[];
  arenaResultsMap: Record<string, LabArenaResult[]>;
  fetchArenaRuns: (personaId: string) => Promise<void>;
  /** `versionId` scopes the arena to a specific prompt version (consolidated
   *  "Versions & Ratings" table); omit it to measure the current prompt. */
  startArena: (personaId: string, models: ModelTestConfig[], useCaseFilter?: string, versionId?: string) => Promise<string | null>;
  cancelArena: (runId: string) => Promise<void>;
  fetchArenaResults: (runId: string) => Promise<void>;
  deleteArenaRun: (runId: string) => Promise<void>;

  // A/B
  abRuns: LabAbRun[];
  abResultsMap: Record<string, LabAbResult[]>;
  fetchAbRuns: (personaId: string) => Promise<void>;
  startAb: (personaId: string, versionAId: string, versionBId: string, models: ModelTestConfig[], useCaseFilter?: string, testInput?: string) => Promise<string | null>;
  cancelAb: (runId: string) => Promise<void>;
  fetchAbResults: (runId: string) => Promise<void>;
  deleteAbRun: (runId: string) => Promise<void>;

  // Matrix
  matrixRuns: LabMatrixRun[];
  matrixResultsMap: Record<string, LabMatrixResult[]>;
  fetchMatrixRuns: (personaId: string) => Promise<void>;
  startMatrix: (personaId: string, instruction: string, models: ModelTestConfig[], useCaseFilter?: string) => Promise<string | null>;
  cancelMatrix: (runId: string) => Promise<void>;
  fetchMatrixResults: (runId: string) => Promise<void>;
  deleteMatrixRun: (runId: string) => Promise<void>;
  acceptDraft: (runId: string) => Promise<void>;

  // Eval
  evalRuns: LabEvalRun[];
  evalResultsMap: Record<string, LabEvalResult[]>;
  fetchEvalRuns: (personaId: string) => Promise<void>;
  startEval: (personaId: string, versionIds: string[], models: ModelTestConfig[], useCaseFilter?: string, testInput?: string) => Promise<string | null>;
  cancelEval: (runId: string) => Promise<void>;
  fetchEvalResults: (runId: string) => Promise<void>;
  deleteEvalRun: (runId: string) => Promise<void>;

  // User Ratings
  userRatings: Record<string, LabUserRating[]>;
  fetchUserRatings: (runId: string) => Promise<void>;
  /** Resolves true only when the rating was persisted; false when the write failed (already reported). */
  rateResult: (runId: string, resultId: string | null, scenarioName: string, rating: number, feedback?: string) => Promise<boolean>;

  // Versions
  promptVersions: PersonaPromptVersion[];
  fetchVersions: (personaId: string) => Promise<void>;
  /**
   * Run the REAL improvement engine for a completed lab run: the backend
   * (`lab_improve_prompt` -> `generate_targeted_improvements`) grounds an LLM
   * rewrite in the full current prompt + per-scenario judge rationale/suggestions
   * + this run's user ratings, and persists the result as a new `experimental`
   * version. Returns the created version (or null on failure). The binding
   * existed with zero callers, so "Improve" only ever seeded a chat box and the
   * judge's own diagnosis was dropped (UAT 2026-07-20).
   */
  improvePromptVersion: (
    personaId: string,
    runId: string,
    mode: 'arena' | 'ab' | 'eval' | 'matrix',
    /**
     * One key per user gesture. Reuse it when retrying the SAME gesture so the
     * backend returns the version the first attempt created instead of minting
     * a second one; mint a fresh key for a fresh gesture.
     */
    idempotencyKey?: string,
  ) => Promise<PersonaPromptVersion | null>;
  tagVersion: (id: string, tag: string) => Promise<void>;
  rollbackVersion: (versionId: string) => Promise<void>;
  healthErrorRate: number | null;
  fetchHealthRate: (personaId: string) => Promise<void>;

  // Version × Model ratings (consolidated "Versions & Ratings" table)
  versionRatings: LabVersionRating[];
  fetchVersionRatings: (personaId: string) => Promise<void>;
  // Version × Model eval economics (F21: attempted/resolved + cost-per-success)
  versionEconomics: LabVersionEconomics[];
  fetchVersionEconomics: (personaId: string) => Promise<void>;
  /** Make (version, model) the persona's live config: roll the version's prompt
   *  in + tag it production, then switch the active model. */
  /** Returns true when the activation committed; false when it failed (error already reported/toasted). */
  activateVersion: (personaId: string, versionId: string, modelId: string, provider: string) => Promise<boolean>;

  // Active progress hydration (restores progress after page refresh)
  hydrateActiveProgress: (personaId: string) => Promise<void>;

  // Baseline Pinning (regression testing)
  baselinePin: BaselinePin | null;
  pinBaseline: (personaId: string, versionId: string, versionNumber: number, runId: string) => void;
  unpinBaseline: (personaId: string) => void;
  loadBaseline: (personaId: string) => void;
}

// -- Slice Creator ------------------------------------------------

export const createLabSlice: StateCreator<AgentStore, [], [], LabSlice> = (set, get) => {
  // Instantiate CRUD factories -- one line per mode
  const arena  = createLabCrud<LabArenaRun, LabArenaResult>('arenaRuns', 'arenaResultsMap', 'arena', { list: api.labListArenaRuns, results: api.labGetArenaResults, remove: api.labDeleteArenaRun, cancel: api.labCancelArena }, set, get, arenaLifecycle);
  const ab     = createLabCrud<LabAbRun, LabAbResult>('abRuns', 'abResultsMap', 'A/B', { list: api.labListAbRuns, results: api.labGetAbResults, remove: api.labDeleteAbRun, cancel: api.labCancelAb }, set, get, abLifecycle);
  const matrix = createLabCrud<LabMatrixRun, LabMatrixResult>('matrixRuns', 'matrixResultsMap', 'matrix', { list: api.labListMatrixRuns, results: api.labGetMatrixResults, remove: api.labDeleteMatrixRun, cancel: api.labCancelMatrix }, set, get, matrixLifecycle);
  const eval_  = createLabCrud<LabEvalRun, LabEvalResult>('evalRuns', 'evalResultsMap', 'eval', { list: api.labListEvalRuns, results: api.labGetEvalResults, remove: api.labDeleteEvalRun, cancel: api.labCancelEval }, set, get, evalLifecycle);
  // `promptVersions` / `versionRatings` are one global slot shared by every
  // persona. Only the latest fetch may write them, so a slow reply for the
  // persona the user just left cannot overwrite the one they switched to.
  const versionsLatestWins = createLatestWins();
  const ratingsLatestWins = createLatestWins();
  /** Drop a scoped error entry so it describes only the latest request. */
  const clearActionError = (action: string) => {
    if (!get().sliceErrors?.[action]) return;
    set((state) => {
      const { [action]: _cleared, ...rest } = state.sliceErrors ?? {};
      return { sliceErrors: rest };
    });
  };

  return {
    // Mode
    labMode: "arena",
    setLabMode: (mode) => set({ labMode: mode }),

    // A/B pre-selection
    abPreselectedA: null,
    abPreselectedB: null,
    setAbPreselect: (a, b) => set({ abPreselectedA: a, abPreselectedB: b }),

    // Per-mode running state
    isArenaRunning: false,
    arenaProgress: null,
    isAbRunning: false,
    abProgress: null,
    isMatrixRunning: false,
    matrixProgress: null,
    isEvalRunning: false,
    evalProgress: null,
    // Legacy shared
    isLabRunning: false,
    labProgress: null,
    // Per-persona lab activity (drives sidebar orbit dots)
    labRunningPersonaIds: [],
    setLabProgress: (p) => set({ labProgress: p }),
    finishLabRun: (mode) => {
      // Finish ONLY the mode-specific lifecycle — each mode owns its own flag,
      // so finishing A/B must not flip Matrix's/Eval's running state.
      if (mode === 'arena') arenaLifecycle.markFinished(set);
      else if (mode === 'ab') abLifecycle.markFinished(set);
      else if (mode === 'matrix') matrixLifecycle.markFinished(set);
      else if (mode === 'eval') evalLifecycle.markFinished(set);
      labLifecycle.markFinished(set);
      const personaId = get().selectedPersona?.id;
      // Drop the persona that OWNS the ended run from the running set. Using
      // the selected persona instead left the owner's orbit dot lit forever
      // whenever the operator had navigated to another persona meanwhile.
      // Falls back to the selected persona only when no owner was tracked.
      const crudByMode: Partial<Record<LabMode, Pick<LabCrudActions<unknown>, 'owner' | 'releaseOwner'>>> = {
        arena, ab, matrix, eval: eval_,
      };
      const ended = (mode ? crudByMode[mode]?.releaseOwner() : null) ?? personaId ?? null;
      if (ended) {
        const stillRunning = Object.values(crudByMode).some((c) => c?.owner() === ended);
        if (!stillRunning) {
          set((state) => ({
            labRunningPersonaIds: state.labRunningPersonaIds.filter((id) => id !== ended),
          }));
        }
      }
      if (!personaId) return;
      const fetchByMode: Record<string, () => Promise<void>> = {
        arena: () => arena.fetchRuns(personaId),
        ab: () => ab.fetchRuns(personaId),
        matrix: () => matrix.fetchRuns(personaId),
        eval: () => eval_.fetchRuns(personaId),
      };
      if (mode && fetchByMode[mode]) {
        fetchByMode[mode]();
      } else {
        // All callers (useLabEvents) provide mode — log if we ever hit this
        logger.warn("finishLabRun called without mode; refreshing active labMode only", { labMode: get().labMode });
        const fallbackMode = get().labMode;
        if (fetchByMode[fallbackMode]) {
          fetchByMode[fallbackMode]();
        }
      }
    },

    // Arena
    arenaRuns: [],
    arenaResultsMap: {},
    fetchArenaRuns: arena.fetchRuns,
    startArena: (personaId, models, useCaseFilter, versionId) =>
      arena.wrapStart(api.labStartArena, personaId, models, useCaseFilter, versionId),
    cancelArena: arena.cancelRun,
    fetchArenaResults: arena.fetchResults,
    deleteArenaRun: arena.deleteRun,

    // A/B
    abRuns: [],
    abResultsMap: {},
    fetchAbRuns: ab.fetchRuns,
    startAb: (personaId, versionAId, versionBId, models, useCaseFilter, testInput) =>
      ab.wrapStart(api.labStartAb, personaId, versionAId, versionBId, models, useCaseFilter, testInput),
    cancelAb: ab.cancelRun,
    fetchAbResults: ab.fetchResults,
    deleteAbRun: ab.deleteRun,

    // Matrix
    matrixRuns: [],
    matrixResultsMap: {},
    fetchMatrixRuns: matrix.fetchRuns,
    startMatrix: (personaId, instruction, models, useCaseFilter) =>
      matrix.wrapStart(api.labStartMatrix, personaId, instruction, models, useCaseFilter),
    cancelMatrix: matrix.cancelRun,
    fetchMatrixResults: matrix.fetchResults,
    deleteMatrixRun: matrix.deleteRun,
    acceptDraft: async (runId) => {
      try {
        const persona = await api.labAcceptDraft(runId);
        const personaId = persona.id;
        get().selectPersona(personaId);
        matrix.fetchRuns(personaId);
        get().fetchVersions(personaId);
      } catch (err) {
        reportError(err, "Failed to accept draft", set, { action: "lab.acceptDraft" });
      }
    },

    // Eval
    evalRuns: [],
    evalResultsMap: {},
    fetchEvalRuns: eval_.fetchRuns,
    startEval: (personaId, versionIds, models, useCaseFilter, testInput) =>
      eval_.wrapStart(api.labStartEval, personaId, versionIds, models, useCaseFilter, testInput),
    cancelEval: eval_.cancelRun,
    fetchEvalResults: eval_.fetchResults,
    deleteEvalRun: eval_.deleteRun,

    // User Ratings
    userRatings: {},
    fetchUserRatings: async (runId) => {
      try {
        const ratings = await api.labGetRatings(runId);
        set((state) => ({
          userRatings: { ...state.userRatings, [runId]: ratings },
        }));
      } catch (err) {
        reportError(err, "Failed to fetch user ratings", set, { action: "lab.fetchUserRatings" });
      }
    },
    rateResult: async (runId, resultId, scenarioName, rating, feedback) => {
      try {
        const created = await api.labRateResult(runId, resultId, scenarioName, rating, feedback);
        set((state) => {
          const existing = state.userRatings[runId] ?? [];
          // Replace existing rating for same scenario+result, or add new
          const filtered = existing.filter(
            (r) => !(r.scenarioName === scenarioName && r.resultId === resultId),
          );
          return {
            userRatings: { ...state.userRatings, [runId]: [...filtered, created] },
          };
        });
        return true;
      } catch (err) {
        reportError(err, "Failed to rate result", set, { action: "lab.rateResult" });
        return false;
      }
    },

    // Versions
    promptVersions: [],
    fetchVersions: async (personaId) => {
      const token = versionsLatestWins.next();
      clearActionError("lab.fetchVersions");
      try {
        const versions = await api.labGetVersions(personaId);
        if (!versionsLatestWins.isCurrent(token)) return;
        set({ promptVersions: versions });
      } catch (err) {
        if (!versionsLatestWins.isCurrent(token)) return;
        reportError(err, "Failed to fetch prompt versions", set, { action: "lab.fetchVersions" });
      }
    },
    improvePromptVersion: async (personaId, runId, mode, idempotencyKey) => {
      try {
        const version = await api.labImprovePrompt(personaId, runId, mode, idempotencyKey);
        // A fresh experimental version now exists — surface it in the table so
        // the user can measure it against the baseline immediately.
        get().fetchVersions(personaId);
        return version;
      } catch (err) {
        reportError(err, "Failed to generate an improved version", set, {
          action: "lab.improvePromptVersion",
        });
        return null;
      }
    },
    tagVersion: async (id, tag) => {
      try {
        await api.labTagVersion(id, tag);
        const personaId = get().selectedPersona?.id;
        if (personaId) get().fetchVersions(personaId);
      } catch (err) {
        reportError(err, "Failed to tag version", set, { action: "lab.tagVersion" });
      }
    },
    rollbackVersion: async (versionId) => {
      try {
        await api.labRollbackVersion(versionId);
        const personaId = get().selectedPersona?.id;
        if (personaId) {
          get().fetchVersions(personaId);
          get().selectPersona(personaId);
        }
      } catch (err) {
        reportError(err, "Failed to rollback version", set, { action: "lab.rollbackVersion" });
      }
    },
    healthErrorRate: null,
    fetchHealthRate: async (personaId) => {
      try {
        const rate = await api.labGetErrorRate(personaId);
        set({ healthErrorRate: rate });
      } catch (err) {
        reportError(err, "Failed to fetch error rate", set, { action: "lab.fetchHealthRate" });
      }
    },

    // Version × Model ratings
    versionRatings: [],
    fetchVersionRatings: async (personaId) => {
      const token = ratingsLatestWins.next();
      clearActionError("lab.fetchVersionRatings");
      try {
        const ratings = await api.labGetVersionRatings(personaId);
        if (!ratingsLatestWins.isCurrent(token)) return;
        set({ versionRatings: ratings });
      } catch (err) {
        if (!ratingsLatestWins.isCurrent(token)) return;
        reportError(err, "Failed to fetch version ratings", set, { action: "lab.fetchVersionRatings" });
      }
    },

    versionEconomics: [],
    fetchVersionEconomics: async (personaId) => {
      try {
        const economics = await api.labGetVersionEconomics(personaId);
        set({ versionEconomics: economics });
      } catch (err) {
        reportError(err, "Failed to fetch version economics", set, { action: "lab.fetchVersionEconomics" });
      }
    },
    activateVersion: async (personaId, versionId, modelId, provider) => {
      // Single atomic backend IPC: the version's prompt rollback (tagged
      // production) AND the model_profile switch happen in ONE DB transaction
      // server-side (lab_activate_version). On any failure the persona is left
      // fully unchanged — no partial-activation window, so no TS-side
      // compensating rollback is needed. See src-tauri/.../commands/execution/lab.rs.
      try {
        await api.labActivateVersion(personaId, versionId, modelId, provider || "anthropic");
        // Refresh derived state so the table re-marks the active (version, model) row.
        await get().selectPersona(personaId);
        get().fetchVersions(personaId);
        get().fetchVersionRatings(personaId);
        return true;
      } catch (err) {
        // Nothing was applied (transaction rolled back) — surface normally.
        reportError(err, "Failed to activate version", set, { action: "lab.activateVersion" });
        return false;
      }
    },

    // Active progress hydration — restores all active run progress after page refresh
    hydrateActiveProgress: async (personaId) => {
      try {
        const entries = await api.labGetActiveProgress(personaId);
        if (!entries || entries.length === 0) return;
        // Apply each active run's progress to the store
        for (const entry of entries) {
          const mode = entry.mode as LabMode;
          const progress = entry.progress as Record<string, unknown>;
          const mapped: LabRunProgress = {
            runId: entry.runId,
            mode,
            phase: (progress.phase as string) ?? "running",
            current: progress.current as number | undefined,
            total: progress.total as number | undefined,
            scenariosCount: progress.scenariosCount as number | undefined,
            modelId: progress.modelId as string | undefined,
            scenarioName: progress.scenarioName as string | undefined,
          };
          // Set the shared labProgress to the most recent entry (first in array)
          if (entry === entries[0]) {
            set({ labProgress: mapped, isLabRunning: true });
          }
          // Set mode-specific running state — restore each mode's own flag +
          // progress so a refresh mid-run doesn't fold ab/matrix/eval onto one.
          // The recovered run belongs to `personaId`: track it so the orbit
          // dot lights after a refresh and clears when the run ends.
          const owned = mode === "arena" ? arena : mode === "ab" ? ab : mode === "matrix" ? matrix : mode === "eval" ? eval_ : null;
          if (owned) {
            owned.adoptOwner(personaId);
            set((state) => ({
              labRunningPersonaIds: state.labRunningPersonaIds.includes(personaId)
                ? state.labRunningPersonaIds
                : [...state.labRunningPersonaIds, personaId],
            }));
          }
          if (mode === "arena") {
            arenaLifecycle.markStarted(set);
            set({ arenaProgress: mapped });
          } else if (mode === "ab") {
            abLifecycle.markStarted(set);
            set({ abProgress: mapped });
          } else if (mode === "matrix") {
            matrixLifecycle.markStarted(set);
            set({ matrixProgress: mapped });
          } else if (mode === "eval") {
            evalLifecycle.markStarted(set);
            set({ evalProgress: mapped });
          }
        }
      } catch (err) {
        reportError(err, "Failed to hydrate active lab progress", set, { action: "lab.hydrateActiveProgress" });
      }
    },

    // Baseline Pinning
    baselinePin: null,
    pinBaseline: (personaId, versionId, versionNumber, runId) => {
      const pin: BaselinePin = { versionId, versionNumber, runId, pinnedAt: new Date().toISOString() };
      const all = loadBaselines();
      const prior = all[personaId];
      all[personaId] = pin;
      // Persist FIRST. If it fails (Safari private, quota exceeded, etc.) we
      // must NOT flash the in-memory "pinned" state — the user would see a
      // success badge that disappears on next reload.
      if (!saveBaselines(all)) {
        useToastStore.getState().addToast(
          getActiveTranslations().agents.lab.baseline_pin_save_failed,
          'error',
          5000,
        );
        return;
      }
      set({ baselinePin: pin });
      logger.info(`Pinned baseline for ${personaId}: v${versionNumber} (run ${runId})`);
      // Silence the unused `prior` lint hint. Kept for readability — makes
      // it obvious that the previous value is shadowed only after a
      // successful disk write.
      void prior;
    },
    unpinBaseline: (personaId) => {
      const all = loadBaselines();
      const prior = all[personaId] ?? null;
      delete all[personaId];
      if (!saveBaselines(all)) {
        useToastStore.getState().addToast(
          getActiveTranslations().agents.lab.baseline_unpin_save_failed,
          'error',
          5000,
        );
        return;
      }
      set({ baselinePin: null });
      logger.info(`Unpinned baseline for ${personaId}`);
      void prior;
    },
    loadBaseline: (personaId) => {
      const all = loadBaselines();
      set({ baselinePin: all[personaId] ?? null });
    },
  };
};
