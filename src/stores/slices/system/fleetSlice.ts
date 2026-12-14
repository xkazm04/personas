import type { StateCreator } from 'zustand';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import type { SystemStore } from '../../storeTypes';
import { reportError } from '../../storeTypes';
import type { FleetSession } from '@/lib/bindings/FleetSession';
import type { FleetSessionState } from '@/lib/bindings/FleetSessionState';
import type { FleetHookStatus } from '@/lib/bindings/FleetHookStatus';
import type { FleetQueueSnapshot } from '@/lib/bindings/FleetQueueSnapshot';
import { EventName, typedListen } from '@/lib/eventRegistry';
import * as fleetApi from '@/api/fleet/fleet';
import { fleetQueueSnapshot } from '@/api/fleet/queue';
import { ingestMemoryOutbox, listProjects, projectMemoryToVault, scanCodebase } from '@/api/devTools/devTools';
import { silentCatch } from '@/lib/silentCatch';
import { deepScanCommand, isAutoDeepScanEnabled, MAX_AUTO_DEEP_SCANS_PER_INGEST } from '@/lib/scanSweep';
import { SCAN_MATCH_RULES } from '@/features/plugins/dev-tools/constants/scanMatchRules.gen';
import { useToastStore } from '@/stores/toastStore';
import { markNoteRunning, noteIdForSessionName } from '@/features/notepad/notepadStore';

/** Normalize a path for cwd↔root matching (Windows separators, case, slash). */
const normPath = (p: string) => p.replace(/\\/g, '/').toLowerCase().replace(/\/+$/, '');

/** Memory-ledger ingest on session exit: if the exited session ran inside a
 *  registered project's root, sweep its `.personas/memory-outbox.jsonl` into
 *  the ledger (docs/plans/skill-memory-unification.md §3.2). Best-effort and
 *  silent — most sessions have no outbox and the ingest is a cheap no-op.
 *  Follow-ups on real changes: `map`-kind nodes signal structure drift → the
 *  existing DELTA context scan refreshes the context map (P2 reconciler); any
 *  change re-projects the ledger into the Obsidian vault when one is
 *  configured (P3 — no-op otherwise). */
async function ingestOutboxForCwd(cwd: string | null | undefined): Promise<void> {
  if (!cwd) return;
  const projects = await listProjects();
  const project = projects.find((p) => p.root_path && normPath(p.root_path) === normPath(cwd));
  if (!project) return;
  const r = await ingestMemoryOutbox(project.id);
  if (r.mapNodes > 0) {
    scanCodebase(project.id, project.root_path, true).catch(silentCatch('fleet memory delta scan'));
  }
  if (r.nodesInserted + r.nodesRefreshed > 0) {
    projectMemoryToVault(project.id).catch(silentCatch('fleet memory vault projection'));
  }
  // Tier 2: NEW deep-scan escalations auto-dispatch a focused single-lens
  // session — bounded, toggleable, and never silent (toast per dispatch).
  // Lens keys are validated against the generated lens registry so a
  // malformed outbox line can never shape a spawned command.
  if ((r.escalations?.length ?? 0) > 0 && isAutoDeepScanEnabled()) {
    const validLenses = new Set(SCAN_MATCH_RULES.map((rule) => rule.agentKey));
    const picks = r.escalations
      .filter((e) => validLenses.has(e.lens))
      .slice(0, MAX_AUTO_DEEP_SCANS_PER_INGEST);
    // Dynamic import: a static one closes the cycle fleetSlice → useTranslation
    // → routeSections → systemStore → fleetSlice and breaks store creation.
    const { getActiveTranslations } = await import('@/i18n/useTranslation');
    const t = getActiveTranslations();
    for (const esc of picks) {
      const cmd = deepScanCommand(esc.lens, esc.context);
      fleetApi
        .spawnSession(project.root_path, [cmd])
        .then(() => {
          useToastStore
            .getState()
            .addToast(
              t.plugins.dev_tools.sweep_auto_deep_toast
                .replace('{lens}', esc.lens)
                .replace('{context}', esc.context ?? project.name),
              'success',
            );
        })
        .catch(silentCatch('fleet auto deep scan dispatch'));
    }
  }
}

// Module-level guard so the three Tauri session listeners attach exactly once
// per app process, no matter how many surfaces (Fleet grid, Mastermind canvas,
// …) call fleetStartSessionListeners. Kept on globalThis so an HMR reload of
// this module doesn't double-register. The unlisten handles are retained only
// for completeness — the registry is process-lifetime, never torn down.
const FLEET_LISTENER_KEY = '__personasFleetSessionListeners';
type FleetListenerFlag = { started: boolean; unlisten: UnlistenFn[] };
const fleetListenerFlag = (): FleetListenerFlag => {
  const g = globalThis as unknown as Record<string, FleetListenerFlag | undefined>;
  return (g[FLEET_LISTENER_KEY] ??= { started: false, unlisten: [] });
};

/** One recorded lifecycle transition for the per-session sparkline. */
export interface FleetTransition {
  state: FleetSessionState;
  at: number;
}

/** Max transitions kept per session (in-memory; oldest dropped past this). */
const TRANSITION_CAP = 24;

/**
 * Queue reads are coalesced over a 150 ms window: a promotion fires a queue
 * event AND a session-state event for the same row within the same tick, and
 * a reorder of ten rows is one event but a burst of enqueues is ten. One
 * trailing read per window is the whole queue either way. Callers await the
 * read that actually runs, so `await fleetQueueRefresh()` still means "the
 * store now holds a snapshot at least as new as when I asked".
 */
const QUEUE_REFRESH_DEBOUNCE_MS = 150;
let queueRefreshTimer: ReturnType<typeof setTimeout> | null = null;
let queueRefreshPending: Promise<void> | null = null;
function queueRefreshCoalesced(run: () => Promise<void>): Promise<void> {
  if (queueRefreshPending) return queueRefreshPending;
  queueRefreshPending = new Promise<void>((resolve) => {
    queueRefreshTimer = setTimeout(() => {
      queueRefreshTimer = null;
      queueRefreshPending = null;
      void run().finally(resolve);
    }, QUEUE_REFRESH_DEBOUNCE_MS);
  });
  return queueRefreshPending;
}

/** Test hatch — drop a pending coalesced read between cases. */
export function _resetQueueRefreshForTests(): void {
  if (queueRefreshTimer) clearTimeout(queueRefreshTimer);
  queueRefreshTimer = null;
  queueRefreshPending = null;
}

/**
 * Boot push of the persisted Fleet policy (auto-hibernate + state cutoffs).
 *
 * Why a push is needed at all: `fleet_set_auto_hibernate` and
 * `fleet_set_state_cutoffs` only store into process-global atomics in
 * `src-tauri/src/commands/fleet/stale.rs` (AUTO_HIBERNATE_ENABLED defaults to
 * false, the cutoff overrides to 0 = built-in default). Nothing on the Rust
 * side persists them, so the frontend's persisted values must reach a fresh
 * backend process once.
 *
 * Why only once: `fleetRefresh` fires from many surfaces (bootstrap, registry
 * events, Athena's fleet bridge, Mastermind, dispatch docks), and re-sending
 * both settings on every refresh cost two IPC round trips per refresh while
 * changing nothing. After the boot push, the setters are the only writers,
 * and each pushes the new value itself.
 *
 * The latch is claimed synchronously, so concurrent boot refreshes push once.
 * Any failed push (boot or setter) releases it, so the next refresh re-sends
 * the current values: the self-heal the old push-on-every-refresh gave, paid
 * only after a failure. An HMR reload of this module resets it, which costs
 * one redundant push and nothing else.
 */
let fleetPolicyPushed = false;
/** Send one policy command; a failure releases the latch, then is recorded. */
async function pushPolicy(send: () => Promise<unknown>, tag: string): Promise<void> {
  try {
    await send();
  } catch (err) {
    fleetPolicyPushed = false;
    silentCatch(`stores/slices/system/fleetSlice:${tag}`)(err);
  }
}
function pushFleetPolicyOnce(s: Pick<FleetSlice,
  'fleetAutoHibernate' | 'fleetAutoHibernateMinutes' | 'fleetStaleMinutes' | 'fleetFrozenMinutes'>): void {
  if (fleetPolicyPushed) return;
  fleetPolicyPushed = true;
  void pushPolicy(
    () => fleetApi.setAutoHibernate(s.fleetAutoHibernate, s.fleetAutoHibernateMinutes),
    'bootSetAutoHibernate',
  );
  void pushPolicy(
    () => fleetApi.setStateCutoffs(s.fleetStaleMinutes * 60, s.fleetFrozenMinutes * 60),
    'bootSetStateCutoffs',
  );
}

/** Test hatch: forget the boot push so the next refresh pushes again. */
export function _resetFleetPolicyPushForTests(): void {
  fleetPolicyPushed = false;
}

/** Terminal color theme — `auto` tracks the app's light/dark appearance. */
export type FleetTerminalTheme = 'auto' | 'dark' | 'light';

/** Clamp bounds for the persisted terminal font zoom (mirror manager consts). */
const FONT_MIN = 9;
const FONT_MAX = 22;
const FONT_DEFAULT = 12;
const clampFont = (n: number) => Math.min(FONT_MAX, Math.max(FONT_MIN, Math.round(n)));

/**
 * State for the Fleet plugin (DEV-only Claude Code session aggregator).
 *
 * The Rust side owns the source-of-truth registry; this slice is a thin
 * client cache populated by event subscriptions (`FLEET_SESSION_STATE`,
 * `FLEET_REGISTRY_CHANGED`, `FLEET_SESSION_EXITED`) plus pull-based
 * `fleet_list_sessions()` snapshots.
 */
export interface FleetSlice {
  fleetSessions: FleetSession[];
  fleetHookPort: number;
  fleetHooksInstalled: boolean;
  fleetSessionsLoading: boolean;
  /** True when the last fleet-session snapshot fetch failed. Cleared on the
   *  next success. Lets surfaces (e.g. the Mastermind data-health banner) show
   *  fleet as an honestly-failed family instead of silently empty. */
  fleetSessionsError: boolean;
  /** Currently-focused session in the grid — the one whose terminal pane renders. */
  fleetActiveSessionId: string | null;
  /** True while the fullscreen terminal-grid overlay is open. In-memory; the
   *  Athena orb reads it to float above the overlay so she's visible there. */
  fleetGridOpen: boolean;
  /** Count of detected interactive Claude processes Fleet doesn't track
   *  (orphans / external). Drives the Settings-tab badge so a restart's
   *  orphaned terminals are visible without opening Settings. In-memory,
   *  refreshed by a FleetPage poll + the process scanner. */
  fleetOrphanCount: number;
  /** Fire an OS notification when a session enters awaiting_input. Persisted. */
  fleetNotifyAwaiting: boolean;
  /** Auto-hibernate Idle/Stale sessions past the threshold (always-on Rust
   *  ticker). Persisted; pushed to Rust once at boot and on every change. */
  fleetAutoHibernate: boolean;
  /** Inactivity minutes before auto-hibernate fires. Persisted; floored at 1. */
  fleetAutoHibernateMinutes: number;
  /** The dispatch queue as the Rust admission door last reported it — cap,
   *  live count, over-admission and every queued row. `null` until the first
   *  read lands (the board ghosts, never shows an empty queue it has not read).
   *  In-memory; event-driven via `FLEET_QUEUE_CHANGED`, reconciled by the
   *  board's 60 s poll while the Activity view is on screen.
   *
   *  The live-slot scheduler that used to live here (`fleetLiveSlotsEnabled` /
   *  `fleetMaxLiveSessions`, pushed through `fleet_set_live_slots`) is
   *  retired: the cap is the `fleet.max_parallel_sessions` app setting, owned
   *  by the backend and written through the generic settings door. */
  fleetQueue: FleetQueueSnapshot | null;
  /** Minutes of flat logs before a session flips Stale. Persisted; pushed to
   *  the Rust ticker once at boot and on every change (clamped server-side too). */
  fleetStaleMinutes: number;
  /** Minutes of total PTY silence before a Running session is flagged frozen.
   *  Persisted; pushed like the stale cutoff. */
  fleetFrozenMinutes: number;
  /** Recent lifecycle transitions per session id — feeds the card sparkline. In-memory. */
  fleetTransitions: Record<string, FleetTransition[]>;
  /** Terminal font size in px (user zoom). Persisted, clamped 9–22. */
  fleetTerminalFontSize: number;
  /** Copy selected terminal text to the clipboard automatically. Persisted. */
  fleetTerminalCopyOnSelect: boolean;
  /** Terminal color theme; `auto` follows the app appearance. Persisted. */
  fleetTerminalTheme: FleetTerminalTheme;

  /** DEV debug recorder — mirrored into the store so the stop control is
   *  reachable from the always-present footer, not only the grid overlay
   *  header (which unmounts the moment you leave grid mode). In-memory; the
   *  Rust recorder is the source of truth, this is its cached status. */
  fleetDebugLogActive: boolean;
  fleetDebugLogEvents: number;
  fleetDebugLogPath: string | null;

  fleetRefresh: () => Promise<void>;
  /** Attach the three live Fleet session listeners (state / exited / registry)
   *  to this store — ONCE per process. Any surface that shows fleet sessions
   *  (Fleet grid, Mastermind canvas) calls this on mount so the store stays
   *  live-accurate without a poll. Idempotent; grid-local UI side effects
   *  (awaiting-input notifications, live-slot toasts) stay in the grid page. */
  fleetStartSessionListeners: () => void;
  fleetSetActiveSession: (id: string | null) => void;
  fleetSetGridOpen: (open: boolean) => void;
  fleetSetOrphanCount: (n: number) => void;
  fleetSetNotifyAwaiting: (on: boolean) => void;
  fleetSetAutoHibernate: (on: boolean) => void;
  fleetSetAutoHibernateMinutes: (minutes: number) => void;
  /** Re-read the queue snapshot. Coalesced: a burst of queue events inside
   *  150 ms lands as one IPC read. */
  fleetQueueRefresh: () => Promise<void>;
  fleetSetStaleMinutes: (minutes: number) => void;
  fleetSetFrozenMinutes: (minutes: number) => void;
  /** Set the terminal font size (clamped); pass a delta via fleetNudgeFont. */
  fleetSetTerminalFontSize: (px: number) => void;
  fleetNudgeTerminalFont: (delta: number) => void;
  fleetSetTerminalCopyOnSelect: (on: boolean) => void;
  fleetSetTerminalTheme: (theme: FleetTerminalTheme) => void;
  /** Adopt a `FleetDebugLogStatus` snapshot from the Rust recorder. Called by
   *  the shared `useFleetDebugLog` hook on start / stop / poll, so every mount
   *  point (grid button, footer stop pill) reads one truth. */
  fleetApplyDebugLogStatus: (status: { active: boolean; events: number; path: string | null }) => void;
  /** Append a transition for a session (no-op if it repeats the last state). */
  fleetRecordTransition: (id: string, state: FleetSessionState) => void;
  /** Patch a single session by id in place (used by event handlers). */
  fleetPatchSession: (id: string, patch: Partial<FleetSession>) => void;
  fleetRemoveSessionLocal: (id: string) => void;
  fleetApplyHookStatus: (status: FleetHookStatus) => void;
}

export const createFleetSlice: StateCreator<SystemStore, [], [], FleetSlice> = (set, get) => ({
  fleetSessions: [],
  fleetHookPort: 0,
  fleetHooksInstalled: false,
  fleetSessionsLoading: false,
  fleetSessionsError: false,
  fleetActiveSessionId: null,
  fleetGridOpen: false,
  fleetOrphanCount: 0,
  fleetNotifyAwaiting: true,
  fleetAutoHibernate: false,
  fleetAutoHibernateMinutes: 30,
  fleetQueue: null,
  fleetStaleMinutes: 6,
  fleetFrozenMinutes: 2,
  fleetTransitions: {},
  fleetTerminalFontSize: FONT_DEFAULT,
  fleetTerminalCopyOnSelect: true,
  fleetTerminalTheme: 'auto',
  fleetDebugLogActive: false,
  fleetDebugLogEvents: 0,
  fleetDebugLogPath: null,

  fleetRefresh: async () => {
    // The Rust ticker keeps the policy in process memory only, so a fresh app
    // process starts at its defaults. The FIRST refresh of this process (the
    // app-wide FleetBootstrap fires it at startup) pushes the persisted values
    // once; after that only the setters push. See `pushFleetPolicyOnce`.
    pushFleetPolicyOnce(get());
    set({ fleetSessionsLoading: true });
    try {
      const snapshot = await fleetApi.listSessions();
      set({
        fleetSessions: snapshot.sessions,
        fleetHookPort: snapshot.hookPort,
        fleetHooksInstalled: snapshot.hooksInstalled,
        fleetSessionsLoading: false,
        fleetSessionsError: false,
        error: null,
      });
    } catch (err) {
      reportError(err, 'Failed to load Fleet sessions', set, {
        stateUpdates: { fleetSessionsLoading: false, fleetSessionsError: true },
      });
    }
  },

  fleetStartSessionListeners: () => {
    const flag = fleetListenerFlag();
    if (flag.started) return;
    flag.started = true;

    // FLEET_SESSION_STATE: patch the session row + record the transition. The
    // grid page keeps its OWN listener for the user-facing notification/toast
    // side effects — this one owns only the store mutation (no double-handling).
    const attaches: Promise<UnlistenFn>[] = [];

    attaches.push(listen<{ session_id: string; state: string; reason?: string }>(
      EventName.FLEET_SESSION_STATE,
      (event) => {
        const { session_id, state, reason } = event.payload;
        // A row entering or leaving `queued` changes the queue's shape (rank,
        // live count) even when no queue event follows — the promotion path
        // announces itself, a kill of a queued row does not. Read the prior
        // state BEFORE the patch.
        const wasQueued = get().fleetSessions.find((x) => x.id === session_id)?.state === 'queued';
        const isQueued = state === 'queued';
        if (wasQueued !== isQueued) void get().fleetQueueRefresh();
        // Every path into `finished` (mark_finished, finish_unanswered,
        // finish_unmarked) is a PARKING VERDICT the registry applies without
        // stamping `last_activity_ms` (registry.rs apply_transition_parked):
        // parking is not activity. Stamping "now" here made a session the
        // unattended sweep finished read as active seconds ago and sort above
        // sessions really working. Keep the row's own stamp for that state;
        // every other transition is stamped by the backend too, so the local
        // stamp agrees with it.
        get().fleetPatchSession(session_id, state === 'finished'
          ? { state: 'finished', stateReason: reason ?? null }
          : {
              state: state as FleetSessionState,
              stateReason: reason ?? null,
              lastActivityMs: BigInt(Date.now()),
            });
        get().fleetRecordTransition(session_id, state as FleetSessionState);
        // A Notepad note published to Fleet has no way to learn that its
        // session actually started: `companion_dispatch_fleet_plan` returns a
        // message, not an id, and the run-artifact sweeper only sees the note
        // once the skill has written `started.json`. This closes the gap
        // between the spawn and the first artifact so the pad shows Running
        // rather than Published for the first half-minute. The sweeper stays
        // authoritative — `markNoteRunning` moves ONLY a published fleet note
        // and is a no-op for everything else.
        if (state === 'running') {
          const name = get().fleetSessions.find((x) => x.id === session_id)?.name;
          const noteId = noteIdForSessionName(name);
          if (noteId) void markNoteRunning(noteId, session_id);
        }
      },
    ));

    attaches.push(listen<{ session_id: string; exit_code: number | null }>(
      EventName.FLEET_SESSION_EXITED,
      (event) => {
        // Read the cwd BEFORE the patch (the row survives, but don't depend on
        // ordering) — the exited session may have left a memory outbox behind.
        const cwd = get().fleetSessions.find((s) => s.id === event.payload.session_id)?.cwd;
        get().fleetPatchSession(event.payload.session_id, {
          state: 'exited' as FleetSessionState,
          exitCode: event.payload.exit_code,
          lastActivityMs: BigInt(Date.now()),
        });
        get().fleetRecordTransition(event.payload.session_id, 'exited' as FleetSessionState);
        ingestOutboxForCwd(cwd).catch(silentCatch('fleet memory ingest'));
      },
    ));

    attaches.push(listen<{ kind: 'added' | 'removed' | 'updated'; session_id: string }>(
      EventName.FLEET_REGISTRY_CHANGED,
      (event) => {
        if (event.payload.kind === 'removed') get().fleetRemoveSessionLocal(event.payload.session_id);
        else void get().fleetRefresh(); // added/updated → re-fetch the full row
      },
    ));

    // FLEET_QUEUE_CHANGED: every queue mutation (enqueue, promote, reorder,
    // cancel, cap change) → one coalesced snapshot read. The payload names the
    // row and the kind, but the snapshot is the only thing that carries ranks
    // and estimates, so the store re-reads rather than patching by hand.
    attaches.push(typedListen(EventName.FLEET_QUEUE_CHANGED, () => { void get().fleetQueueRefresh(); }));

    // The latch is claimed before any attach resolves. If one fails (event
    // bridge not ready at boot), detach the ones that did attach and release
    // the latch, so the next surface that mounts re-attaches all four instead
    // of finding a latch that says "done" for the rest of the session.
    void Promise.allSettled(attaches).then((results) => {
      const failure = results.find((r): r is PromiseRejectedResult => r.status === 'rejected');
      for (const r of results) {
        if (r.status !== 'fulfilled') continue;
        if (failure) r.value();
        else flag.unlisten.push(r.value);
      }
      if (failure) {
        flag.started = false;
        silentCatch('stores/slices/system/fleetSlice:attachSessionListeners')(failure.reason);
      }
    });
  },

  fleetSetActiveSession: (id) => set({ fleetActiveSessionId: id }),

  fleetSetGridOpen: (open) => set({ fleetGridOpen: open }),

  fleetSetOrphanCount: (n) => set({ fleetOrphanCount: Math.max(0, n) }),

  fleetSetNotifyAwaiting: (on) => set({ fleetNotifyAwaiting: on }),

  fleetSetAutoHibernate: (on) => {
    set({ fleetAutoHibernate: on });
    void pushPolicy(() => fleetApi.setAutoHibernate(on, get().fleetAutoHibernateMinutes), 'setAutoHibernate');
  },
  fleetSetAutoHibernateMinutes: (minutes) => {
    const m = Math.max(1, Math.round(minutes) || 1);
    set({ fleetAutoHibernateMinutes: m });
    void pushPolicy(() => fleetApi.setAutoHibernate(get().fleetAutoHibernate, m), 'setAutoHibernateMinutes');
  },

  fleetQueueRefresh: () =>
    queueRefreshCoalesced(async () => {
      try {
        const snapshot = await fleetQueueSnapshot();
        set({ fleetQueue: snapshot });
      } catch (err) {
        // A failed read keeps the last snapshot on the board rather than
        // blanking it — the 60 s reconcile poll and the next queue event both
        // retry. Recorded, never toasted: the operator did nothing to cause it.
        silentCatch('stores/slices/system/fleetSlice:queueRefresh')(err);
      }
    }),

  fleetSetStaleMinutes: (minutes) => {
    const m = Math.min(60, Math.max(1, Math.round(minutes) || 1));
    set({ fleetStaleMinutes: m });
    void pushPolicy(() => fleetApi.setStateCutoffs(m * 60, get().fleetFrozenMinutes * 60), 'setStaleMinutes');
  },
  fleetSetFrozenMinutes: (minutes) => {
    const m = Math.min(60, Math.max(1, Math.round(minutes) || 1));
    set({ fleetFrozenMinutes: m });
    void pushPolicy(() => fleetApi.setStateCutoffs(get().fleetStaleMinutes * 60, m * 60), 'setFrozenMinutes');
  },

  fleetSetTerminalFontSize: (px) => set({ fleetTerminalFontSize: clampFont(px) }),

  fleetNudgeTerminalFont: (delta) =>
    set((s) => ({ fleetTerminalFontSize: clampFont(s.fleetTerminalFontSize + delta) })),

  fleetSetTerminalCopyOnSelect: (on) => set({ fleetTerminalCopyOnSelect: on }),

  fleetSetTerminalTheme: (theme) => set({ fleetTerminalTheme: theme }),

  fleetApplyDebugLogStatus: (status) =>
    set({
      fleetDebugLogActive: status.active,
      fleetDebugLogEvents: status.events,
      fleetDebugLogPath: status.path,
    }),

  fleetRecordTransition: (id, state) =>
    set((s) => {
      const prev = s.fleetTransitions[id] ?? [];
      if (prev.length > 0 && prev[prev.length - 1]?.state === state) return s; // dedupe repeats
      const next = [...prev, { state, at: Date.now() }].slice(-TRANSITION_CAP);
      return { fleetTransitions: { ...s.fleetTransitions, [id]: next } };
    }),

  fleetPatchSession: (id, patch) =>
    set((state) => ({
      fleetSessions: state.fleetSessions.map((s) => (s.id === id ? { ...s, ...patch } : s)),
    })),

  fleetRemoveSessionLocal: (id) =>
    set((state) => {
      const { [id]: _dropped, ...restTransitions } = state.fleetTransitions;
      return {
        fleetSessions: state.fleetSessions.filter((s) => s.id !== id),
        fleetActiveSessionId:
          state.fleetActiveSessionId === id ? null : state.fleetActiveSessionId,
        fleetTransitions: restTransitions,
      };
    }),

  fleetApplyHookStatus: (status) =>
    set({
      fleetHooksInstalled: status.installed && status.portMatches,
      fleetHookPort: status.installedPort ?? get().fleetHookPort,
    }),
});
