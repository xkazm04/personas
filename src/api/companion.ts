import { invokeWithTimeout as invoke } from '@/lib/tauriInvoke';
import { silentCatch } from '@/lib/silentCatch';
import { EventName } from '@/lib/eventRegistry';
import type { BrowserBridgeStatus } from '@/lib/bindings/BrowserBridgeStatus';
import type { AthenaAdaptation } from '@/lib/bindings/AthenaAdaptation';
import type { AthenaUsageDashboard } from '@/lib/bindings/AthenaUsageDashboard';
import type { AthenaHealth } from '@/lib/bindings/AthenaHealth';
import type { AthenaSpendRow } from '@/lib/bindings/AthenaSpendRow';
import type { ConversationRow } from '@/lib/bindings/ConversationRow';
import type { CompanionTurnSidecar } from '@/lib/bindings/CompanionTurnSidecar';
import type { ReembedResult } from '@/lib/bindings/ReembedResult';
import type { SleepCycleTrigger } from '@/lib/bindings/SleepCycleTrigger';
import type { SleepPressure } from '@/lib/bindings/SleepPressure';
import type { AthenaEngineSettings } from '@/lib/bindings/AthenaEngineSettings';
import type { CompanionReport } from '@/lib/bindings/CompanionReport';
import type { ReplyRegisterRow } from '@/lib/bindings/ReplyRegisterRow';
import type { ReplyShapeStats } from '@/lib/bindings/ReplyShapeStats';
import type { EngineAvailability } from '@/lib/bindings/EngineAvailability';

export type { CompanionTurnSidecar, ReembedResult, SleepCycleTrigger, SleepPressure };
export type { AthenaEngineSettings, EngineAvailability };
export type { CompanionReport, ReplyRegisterRow, ReplyShapeStats };

/** Athena tier table (Settings > Engine > Athena tiers): engine + model + effort per turn class. */
export async function companionGetEngineSettings(): Promise<AthenaEngineSettings> {
  return invoke<AthenaEngineSettings>('companion_get_engine_settings');
}

/** Persist the whole tier table; the backend validates effort values. */
export async function companionSetEngineSettings(settings: AthenaEngineSettings): Promise<void> {
  return invoke<void>('companion_set_engine_settings', { settings });
}

/**
 * The backend runs its three probes (claude --version, grok --version, grok
 * models) one after another, each under a 10 s PROBE_TIMEOUT
 * (`companion/session/launch.rs`). At 30 s the wrapper gave up exactly when an
 * all-hung probe pass would answer, turning per-engine reasons into a bare
 * failure. Pinned by `__tests__/probeEnginesTimeoutParity.test.ts`.
 */
const PROBE_ENGINES_IPC_TIMEOUT_MS = 45_000;

/** Probe each engine (claude, grok) through the spawn door the real turn uses. */
export async function companionProbeEngines(): Promise<EngineAvailability[]> {
  return invoke<EngineAvailability[]>('companion_probe_engines', {}, {
    timeoutMs: PROBE_ENGINES_IPC_TIMEOUT_MS,
  });
}

/**
 * Initialize the companion-brain disk layout (idempotent).
 * Returns the absolute path to ~/.personas/companion-brain/.
 *
 * Singleton dedupe via `globalThis`: callers from StrictMode double-effects,
 * HMR re-evaluations (which reset module-level state!), or component
 * remounts all share the same promise instead of firing parallel
 * `companion_init` invocations (each of which spawns its own background
 * doctrine ingest). The cache is keyed on globalThis so it survives Vite
 * HMR replacing this module — module-level `let` would NOT survive.
 *
 * This matches the project's "globalThis for HMR-surviving singletons"
 * convention (see CLAUDE.md). Manual re-ingest goes through
 * `companionReingestDoctrine` rather than re-running init.
 */
const COMPANION_INIT_KEY = '__personas_companion_init__';
type GlobalSlot = { promise: Promise<string> | null };
function initSlot(): GlobalSlot {
  const g = globalThis as unknown as Record<string, GlobalSlot>;
  if (!g[COMPANION_INIT_KEY]) {
    g[COMPANION_INIT_KEY] = { promise: null };
  }
  return g[COMPANION_INIT_KEY];
}

export async function companionInit(): Promise<string> {
  const slot = initSlot();
  if (slot.promise) return slot.promise;
  slot.promise = invoke<string>('companion_init').catch((err) => {
    silentCatch('companion:companionInit')(err);
    // Allow retry on failure so the user can recover by closing/reopening
    // the panel after fixing the underlying issue. Successful inits stay
    // cached for the lifetime of the page.
    slot.promise = null;
    throw err;
  });
  return slot.promise;
}

export interface SendTurnResult {
  userEpisodeId: string;
  assistantEpisodeId: string;
  /**
   * Preset quick-reply labels Athena offered for this turn. Each entry
   * is the literal user message that gets sent on click. Empty when
   * Athena didn't offer any. UI renders these as a chip row under the
   * latest assistant bubble until the next send fires.
   */
  quickReplies: string[];
  /**
   * Spoken-version of the reply (1-3 sentences, conversational) for
   * local TTS playback. Present when voice is enabled AND Athena emitted
   * a `TTS:` line. Null otherwise. Frontend stashes this as the latest
   * unread playback and either auto-plays (if user is on the panel) or
   * makes it available via the footer Play button.
   */
  ttsText: string | null;
}

/**
 * Send a user message; resolves once Claude finishes the turn. Streaming
 * progress arrives separately on the `companion://stream` Tauri event.
 *
 * `voiceEnabled` tells Athena to emit a `TTS:` line in addition to her
 * normal markdown reply. When false (default), no spoken summary is
 * generated and `ttsText` in the result is null.
 */
/** Hard ceiling for a single chat turn. Athena is designed to run long
 * background tasks (codebase scans, idea generation, multi-step
 * reasoning); the default 90s invoke timeout is too short and surfaces
 * as a confusing "Tauri invoke timed out" error even though the
 * backend is still working. The backend's own `TURN_TIMEOUT` (25 min,
 * `companion/session/events.rs`) starts only after the turn lock and the
 * prompt assembly, and the reply is persisted after it, so a wrapper that
 * waits exactly 25 minutes always lost that tie. 27 minutes matches
 * `REMOTE_TURN_TIMEOUT` (`companion/remote_jobs.rs`), which waits past the
 * turn ceiling for the same reason: a turn that hits its OWN timeout reports
 * that as the reason. Pinned by `__tests__/companionTurnTimeoutParity.test.ts`.
 */
const COMPANION_TURN_TIMEOUT_MS = 27 * 60 * 1000;

export async function companionSendMessage(
  message: string,
  voiceEnabled: boolean = false,
  recallSynthesisEnabled: boolean = false,
  autonomousMode: boolean = false,
  /**
   * Provenance label when the message is a *synthetic* prompt forwarded by a
   * surface (e.g. `'Fleet'` for the Ask-Athena button) rather than the user's
   * own words. The turn then persists as a tagged System message instead of
   * impersonating the user. Omit for normal user input.
   */
  systemSource?: string,
  /**
   * Which conversation (thread) this message belongs to. Omit → the migrated
   * `'default'` ("General") thread, so pre-multiconv callers keep working.
   */
  conversationId?: string,
): Promise<SendTurnResult> {
  return invoke<SendTurnResult>(
    'companion_send_message',
    {
      message,
      voiceEnabled,
      recallSynthesisEnabled,
      autonomousMode,
      systemSource: systemSource ?? null,
      conversationId: conversationId ?? null,
    },
    { timeoutMs: COMPANION_TURN_TIMEOUT_MS },
  );
}

/**
 * Deterministic fleet-analysis trigger (the "Analyze fleet" skill button).
 * Spawns the rubric-graded proactive turn directly — no chat round-trip — so
 * Athena can't shortcut to an inline read; the dedicated turn writes the
 * per-team timeline note. Returns immediately (the turn runs in the
 * background and streams into the chat).
 */
export async function companionAnalyzeFleet(
  teamId?: string,
  days?: number,
): Promise<string> {
  return invoke<string>('companion_analyze_fleet', { teamId, days });
}

/** One session of an editable fleet plan (`show_fleet_plan` → plan card). */
export interface FleetPlanRow {
  /** Absolute path inside a registered dev project. Validated backend-side. */
  cwd: string;
  /** What this session should accomplish; becomes its opening prompt. */
  objective: string;
  /** Optional installed skill name; leads the prompt as `/skill …`. */
  skill?: string | null;
  /** Operator-facing session name. Wins over the auto-naming — eight sessions
   *  all called `athena · personas` tell you nothing about which is which. */
  label?: string | null;
  /** Model id for this session (`--model`). Null leaves the CLI default. */
  model?: string | null;
  /** Reasoning effort (`--effort`): low | medium | high | xhigh. Validated
   *  backend-side; null leaves the CLI default. */
  effort?: string | null;
}

/**
 * Confirm an edited fleet plan and start the sessions. One row spawns a single
 * session; two or more become one Operation with N roles.
 *
 * The backend re-validates every row (registered-project containment, the
 * 8-session cap, non-empty objectives) because these rows are the USER-EDITED
 * ones, and it owns argv assembly — callers pass objective + skill and never
 * command-line flags.
 */
export async function companionDispatchFleetPlan(
  operationIntent: string,
  rows: FleetPlanRow[],
  cardId?: string | null,
  origin?: string | null,
): Promise<string> {
  return invoke<string>('companion_dispatch_fleet_plan', {
    operationIntent,
    rows,
    cardId: cardId ?? null,
    // 'quick_dispatch' (the shared-events dispatch door) forces the
    // fleet_dispatch executor even for one row, so an Athena-owned Operation
    // is always created. Omitted/null keeps the historical behavior.
    origin: origin ?? null,
  });
}

/**
 * One scope member of an editable ship milestone (`show_ship_milestone` →
 * milestone card). `itemKind` is `use_case` or `goal` and nothing else — KPIs
 * are the outcome layer above a milestone, never members of one.
 */
export interface ShipMilestoneRow {
  itemKind: 'use_case' | 'goal';
  /** Real `dev_use_cases.id` / `dev_goals.id`, resolved backend-side. */
  itemId: string;
  /** Why this item is in the cut. Editable in the card; may be blank. */
  description?: string | null;
}

/** What the backend reports after a confirmed milestone is created. */
export interface ShipMilestoneCreated {
  milestoneId: string;
  name: string;
  /** Always `planned`: a milestone is cut and shipped by transition, never born so. */
  status: string;
  itemsCreated: number;
}

/**
 * Confirm an edited ship milestone and create it.
 *
 * The backend re-validates the whole proposal (the project resolves, every
 * `itemId` is a real use case / goal OF THAT PROJECT, the row cap, no
 * duplicate member) because these rows are the USER-EDITED ones, not the ones
 * Athena proposed.
 */
export async function companionCreateShipMilestone(
  projectSlug: string,
  name: string,
  /** The objective as a SHORT TITLE — the backend refuses over 72 chars. */
  goal: string | null,
  /** What shipping this means, in prose. Where the paragraph belongs. */
  description: string | null,
  rows: ShipMilestoneRow[],
): Promise<ShipMilestoneCreated> {
  return invoke<ShipMilestoneCreated>('companion_create_ship_milestone', {
    projectSlug,
    name,
    goal,
    description,
    rows: rows.map((r) => ({
      item_kind: r.itemKind,
      item_id: r.itemId,
      description: r.description ?? null,
    })),
  });
}

/**
 * One proposed goal in a `ship_goals` card.
 *
 * `existingId` is DISPLAY-ONLY: the backend recomputes the title match at
 * confirm time, because the registry can move while a card sits in the
 * transcript. It is here so the card can say "this one already exists,
 * confirming binds it" before the operator presses the button.
 */
export interface ShipGoalProposal {
  /** The goal title. A SHORT TITLE — the backend refuses a paragraph. */
  title: string;
  /** What the goal covers, in prose. Editable in the card; may be blank. */
  description?: string | null;
  /** Resolved `dev_contexts.id`, or null for a goal with no home yet. */
  contextId?: string | null;
  /** Real `dev_goals.id` when a goal of this title already exists. */
  existingId?: string | null;
}

/** What the backend reports after a confirmed decomposition. */
export interface ShipGoalsCreated {
  milestoneId: string;
  /** Goals that did not exist and were created. */
  created: number;
  /** Goals that already existed and were bound to the milestone instead. */
  bound: number;
  /** Every goal id the confirmation touched, created and bound alike. A note
   *  that decomposed into goals stores these in its `resultJson`. */
  goalIds: string[];
}

/**
 * Confirm an edited goal decomposition: create each goal that does not exist
 * yet, and bind every one of them to the milestone as a `core` scope member.
 *
 * The backend re-validates the whole payload (the milestone resolves, each
 * title is bounded and unique in the card, each `contextId` belongs to that
 * milestone's project) and refuses the WHOLE batch on one bad row — so a
 * refusal never leaves half a decomposition behind. `contextId` is deliberately
 * not editable in the card: it was resolved against the real registry when the
 * proposal was drafted.
 */
export async function companionCreateShipGoals(
  milestoneId: string,
  goals: ShipGoalProposal[],
  noteId?: string | null,
): Promise<ShipGoalsCreated> {
  return invoke<ShipGoalsCreated>('companion_create_ship_goals', {
    milestoneId,
    goals: goals.map((g) => ({
      title: g.title,
      description: g.description ?? null,
      context_hint: g.contextId ?? null,
    })),
    // Present only when the decomposition came out of a Notepad note. The
    // backend stamps that note `completed` with the goal ids it produced —
    // best-effort, because the goals are already written by then.
    noteId: noteId ?? null,
  });
}

// ── Browser testing (Athena × browser tester arc) ──────────────────────────

/** Pairing + connection status for the Companion Setup → Browser panel. */
export async function browserBridgeStatus(): Promise<BrowserBridgeStatus> {
  return invoke<BrowserBridgeStatus>('browser_bridge_status', {});
}

/** Rotate the pairing token; returns the new value (already persisted). */
export async function browserBridgeRegenerateToken(): Promise<string> {
  return invoke<string>('browser_bridge_regenerate_token', {});
}

/**
 * File browser-test defects (from a `browser_test_report` chat-card) into
 * the Dev Tools idea inbox. Returns the number of ideas created.
 */
export async function companionFileBrowserDefects(
  url: string,
  projectName: string | undefined,
  defects: Array<{ title?: string; severity?: string; detail?: string; fix?: string }>,
): Promise<number> {
  return invoke<number>('companion_file_browser_defects', {
    url,
    projectName,
    defects: defects
      .filter((d) => (d.title ?? '').trim())
      .map((d) => ({
        title: d.title,
        severity: d.severity,
        detail: d.detail,
        fix: d.fix,
      })),
  });
}

/**
 * Deterministic "Daily brief" trigger (the companion sidebar button). Pre-
 * gathers the three operational inboxes (Messages / Human Review / Incidents)
 * over the last `hours` (default 24, server-clamped 1–168) and spawns a
 * proactive turn that summarizes them in chat — bypassing the chat round-trip
 * so Athena can't shortcut past her wrong-DB connector. Returns immediately;
 * the brief streams into the panel.
 */
export async function companionDailyBrief(hours?: number): Promise<string> {
  return invoke<string>('companion_daily_brief', { hours });
}

/**
 * Cancel any scheduled autonomous-continuation tick. Backend best-
 * effort: drops the JoinHandle if pending; if a continuation already
 * started, this is a no-op (use `companionInterruptTurn` to stop the
 * in-flight stream instead). Idempotent.
 */
export async function companionCancelAutonomy(): Promise<void> {
  return invoke<void>('companion_cancel_autonomy');
}

/**
 * Persist the autonomous-mode toggle server-side so the backend
 * proactive scheduler (which runs with no frontend call in the loop)
 * knows whether to spawn self-initiated reasoning turns. The header
 * toggle calls this whenever it flips, alongside its own Zustand state.
 */
export async function companionSetAutonomousMode(enabled: boolean): Promise<void> {
  return invoke<void>('companion_set_autonomous_mode', { enabled });
}

/**
 * Persist the DEV MODE toggle server-side (the wrench in the panel
 * header). The backend prompt assembler and the `dev_improve` executor
 * read this row; it is only effective in debug builds.
 */
export async function companionSetDevMode(enabled: boolean): Promise<void> {
  return invoke<void>('companion_set_dev_mode', { enabled });
}

/** Athena's fleet-orchestration boldness dial (Phase 2). */
export type FleetBoldnessLevel = 'cautious' | 'balanced' | 'bold';

/**
 * Persist the fleet-boldness dial server-side. The autoapprove gate reads
 * this row to decide, per Athena's `decision_class` + `confidence`, whether
 * to auto-fire a `fleet_send_input` into a live CLI or surface it as an orb
 * consult. Cautious = high-only; Balanced = drive_forward at high|medium,
 * choice high-only; Bold = both at high|medium.
 */
export async function companionSetFleetBoldness(level: FleetBoldnessLevel): Promise<void> {
  return invoke<void>('companion_set_fleet_boldness', { level });
}

/** Read the persisted fleet-boldness dial (defaults to `bold`) to hydrate the UI. */
export async function companionGetFleetBoldness(): Promise<FleetBoldnessLevel> {
  return invoke<FleetBoldnessLevel>('companion_get_fleet_boldness');
}

/** A dev-op verdict — the user's 👍/👎 on a `dev_improve` run, or unrated. */
export type DevOpVerdict = 'up' | 'down' | null;

/**
 * One `dev_improve` run in the DEV MODE experiment ledger (Phase 5).
 * Mirrors the Rust `DevOpLedgerEntry` (serde camelCase). `status` is a
 * backend token: dispatched | completed | merged | closed | interrupted.
 */
export interface DevOpLedgerEntry {
  opId: string;
  request: string;
  backend: boolean;
  status: string;
  commitSha: string | null;
  branch: string | null;
  userVerdict: DevOpVerdict;
  createdAt: string;
  finishedAt: string | null;
}

/** Aggregate scoreboard over the whole dev-op ledger. Mirrors Rust `DevOpMetrics`. */
export interface DevOpMetrics {
  total: number;
  inFlight: number;
  merged: number;
  closed: number;
  interrupted: number;
  landedCommit: number;
  thumbsUp: number;
  thumbsDown: number;
}

/** Combined ledger payload — recent entries + the aggregate scoreboard. */
export interface DevOpLedger {
  entries: DevOpLedgerEntry[];
  metrics: DevOpMetrics;
}

/**
 * Fetch the DEV MODE experiment ledger: recent `dev_improve` runs + the
 * aggregate scoreboard. Returns an empty ledger when dev mode is off.
 */
export async function companionDevOpLedger(): Promise<DevOpLedger> {
  return invoke<DevOpLedger>('companion_dev_op_ledger');
}

/** Record (or clear) the user's 👍/👎 verdict on a dev op. */
export async function companionDevOpSetVerdict(
  opId: string,
  verdict: DevOpVerdict,
): Promise<void> {
  return invoke<void>('companion_dev_op_set_verdict', { opId, verdict });
}

/**
 * Spawn ONE self-review turn over the dev-op ledger: Athena reads her own
 * dispatch track record (recent runs + your 👍/👎 + the scoreboard), writes
 * procedural memories about what makes her dispatches land, and may propose
 * at most one `dev_improve` — which stays an approval card like any other.
 *
 * Manual trigger only; there is no scheduler behind it. Resolves with the
 * number of ops the evidence carried. Rejects when dev mode is off or the
 * ledger is empty.
 */
export async function companionDevOpSelfReview(): Promise<number> {
  return invoke<number>('companion_dev_op_self_review');
}

/**
 * Synthesized speech from a LOCAL engine (Kokoro or Pocket TTS sidecar, see
 * {@link TtsEngineId}). The backend returns the audio bytes as base64 (which
 * crosses the Tauri IPC boundary cleanly); the frontend wraps them in a Blob
 * and plays them via an `<audio>` element. No vault credential is read: the
 * cloud engines that did were descoped 2026-07-10.
 */
export interface TtsAudio {
  audioBase64: string;
  /** `audio/wav` from both local engines (`companion/tts/kokoro.rs`, `pocket.rs`). */
  mimeType: string;
  byteSize: number;
}

/**
 * Identifier for which engine should fulfill a TTS request. Matches the
 * snake_case wire format the Rust `TtsEngineId` enum serializes to.
 *
 * - `'kokoro'`: primary local engine (sherpa-onnx sidecar, curated voices).
 * - `'pocket_tts'`: experimental local engine with zero-shot voice cloning.
 *
 * The `'elevenlabs'` and `'piper'` engines were descoped 2026-07-10.
 */
export type TtsEngineId = 'kokoro' | 'pocket_tts';

/**
 * Per-call voice tuning. All fields optional; `undefined` falls back to
 * the per-engine defaults.
 */
export interface TtsSettings {
  /** Speech rate (0.7..1.2 convention); Kokoro maps it to length-scale. */
  speed?: number;
  /** Direct length-scale override; takes priority over `speed`. */
  lengthScale?: number;
}

/**
 * Dictation and synthesis run a local sidecar inline and resolve when it
 * exits. The slowest caps are 120 s (`WHISPER_TIMEOUT` in
 * `companion/stt/whisper.rs`, `POCKET_SIDECAR_TIMEOUT` in
 * `companion/tts/pocket.rs`); Kokoro's is 90 s, a tie with the IPC default
 * that the default always lost. At the 90 s default the wrapper rejected
 * while the sidecar was still working and its result was discarded. The
 * margin covers the WAV write/read around the sidecar. Pinned by
 * `__tests__/voiceTimeoutParity.test.ts`, which reads the Rust constants.
 */
const VOICE_SIDECAR_CAP_MS = 120_000;
const VOICE_IPC_TIMEOUT_MS = VOICE_SIDECAR_CAP_MS + 15_000;

/**
 * Synthesize speech for the given text. `engine` defaults to `'kokoro'`
 * (the primary engine). `credentialId` is a descoped-ElevenLabs leftover:
 * accepted for call-site shape stability, ignored by the backend — pass
 * `null`.
 */
export async function companionTts(
  text: string,
  credentialId: string | null,
  voiceId: string,
  settings?: TtsSettings,
  engine: TtsEngineId = 'kokoro',
): Promise<TtsAudio> {
  return invoke<TtsAudio>(
    'companion_tts',
    {
      text,
      voiceId,
      engine,
      credentialId,
      settings: settings ?? null,
    },
    { timeoutMs: VOICE_IPC_TIMEOUT_MS },
  );
}

// ── Kokoro voice catalog + engine/model status ──────────────────────────

/**
 * One curated Kokoro voice. Mirrors the Rust `KokoroVoiceEntry`. Unlike
 * Piper there is no per-voice download state — Kokoro is a single monolithic
 * model whose voices are chosen by `sid`; `KokoroStatus.modelInstalled`
 * gates all of them at once.
 */
export interface KokoroVoiceEntry {
  voiceId: string;
  /** Speaker id passed to the sidecar's `--sid`. */
  sid: number;
  speaker: string;
  gender: 'female' | 'male';
  languageCode: string;
  languageLabel: string;
  /** Kokoro VOICES.md quality grade (A / A- / B- / …). */
  grade: string;
  description: string;
}

/**
 * Install status for the Kokoro engine — reports the sidecar binary and the
 * (shared, monolithic) model package independently so the setup card can
 * guide the user through each half.
 */
export interface KokoroStatus {
  engineInstalled: boolean;
  engineBinaryPath: string | null;
  expectedBinaryPath: string;
  expectedFilename: string;
  modelInstalled: boolean;
  modelDir: string;
  modelDownloadUrl: string;
  engineDownloadUrl: string;
  /** True when one-click auto-install is supported (win-x64 sidecar only). */
  canAutoInstall: boolean;
}

/**
 * Streaming progress for a one-click TTS sidecar install (Kokoro or Pocket).
 * The frontend subscribes to the relevant install event and matches on
 * `phase`. `bytesTotal` is null when the upstream didn't send Content-Length.
 */
export interface SidecarInstallProgress {
  phase: 'downloading_engine' | 'downloading_model' | 'extracting' | 'completed' | 'failed';
  bytesDownloaded: number;
  bytesTotal: number | null;
  error: string | null;
}

/** @deprecated Use {@link SidecarInstallProgress} — kept as an alias for existing imports. */
export type KokoroInstallProgress = SidecarInstallProgress;

/** Tauri event channel for Kokoro install progress + terminal states. */
export const KOKORO_INSTALL_EVENT = 'companion://kokoro-install';

export async function companionTtsListKokoroVoices(): Promise<KokoroVoiceEntry[]> {
  return invoke<KokoroVoiceEntry[]>('companion_tts_list_kokoro_voices');
}

/**
 * The whisper model download and the three sidecar installers download INLINE
 * and resolve only when the files are on disk. Each download leg carries its
 * own 20-minute reqwest `DOWNLOAD_TIMEOUT` (`companion/stt/downloader.rs`,
 * `stt/installer.rs`, `tts/kokoro_installer.rs`, `tts/pocket_installer.rs`);
 * Kokoro and Pocket run two legs back to back, then extract. At the 90 s
 * default the wrapper rejected mid-download, the UI showed "failed" and
 * re-enabled the button while the backend kept going. The margin covers the
 * extract step. Pinned by `__tests__/sidecarDownloadTimeoutParity.test.ts`,
 * which reads the Rust constants.
 */
const SIDECAR_DOWNLOAD_LEG_MS = 20 * 60_000;
const SIDECAR_EXTRACT_MARGIN_MS = 2 * 60_000;
const ONE_LEG_INSTALL_IPC_TIMEOUT_MS = SIDECAR_DOWNLOAD_LEG_MS + SIDECAR_EXTRACT_MARGIN_MS;
const TWO_LEG_INSTALL_IPC_TIMEOUT_MS = 2 * SIDECAR_DOWNLOAD_LEG_MS + SIDECAR_EXTRACT_MARGIN_MS;

export async function companionTtsKokoroStatus(): Promise<KokoroStatus> {
  return invoke<KokoroStatus>('companion_tts_kokoro_status');
}

/**
 * Kick off the one-click Kokoro install (download + extract the sidecar +
 * model). Resolves when both are in place; progress streams on
 * `KOKORO_INSTALL_EVENT` — subscribe before calling. Windows-only.
 */
export async function companionTtsKokoroDownload(): Promise<void> {
  return invoke<void>('companion_tts_kokoro_download', undefined, {
    timeoutMs: TWO_LEG_INSTALL_IPC_TIMEOUT_MS,
  });
}

// ── Pocket TTS sidecar service (local, voice cloning) ───────────────────

/**
 * Pocket TTS status across its two backends. Mirrors the Rust `PocketStatus`.
 * The packaged sidecar (engine binary + int8 model, one-click installable)
 * serves cloned wavs offline; the optional HTTP service adds the built-in
 * Kyutai voice catalog and keeps the model warm. Either alone is usable.
 */
export interface PocketStatus {
  /** Optional HTTP service reachable. */
  running: boolean;
  baseUrl: string;
  workers: number | null;
  /** Packaged sidecar: shared sherpa engine binary present. */
  engineInstalled: boolean;
  /** Packaged sidecar: 7-file int8 ONNX model package present. */
  modelInstalled: boolean;
  modelDir: string;
  /** Drop `<name>.wav` here to add a cloned voice. */
  voicesDir: string;
  expectedBinaryPath: string;
  engineDownloadUrl: string;
  modelDownloadUrl: string;
  canAutoInstall: boolean;
}

/**
 * Streaming progress for the one-click Pocket TTS install. Same shape and
 * semantics as {@link SidecarInstallProgress}.
 */
export type PocketInstallProgress = SidecarInstallProgress;

/** Tauri event channel for Pocket TTS install progress + terminal states. */
export const POCKET_INSTALL_EVENT = 'companion://pocket-install';

/**
 * Kick off the one-click Pocket TTS install (arch-aware sidecar + int8 model).
 * Resolves when both are in place; progress streams on `POCKET_INSTALL_EVENT`
 * — subscribe before calling. Windows-only.
 */
export async function companionTtsPocketDownload(): Promise<void> {
  return invoke<void>('companion_tts_pocket_download', undefined, {
    timeoutMs: TWO_LEG_INSTALL_IPC_TIMEOUT_MS,
  });
}

/**
 * Save an uploaded recording as a cloned voice. `audioBase64` must be a WAV
 * the caller already converted (see `audioToReferenceWav.ts` — 24kHz mono
 * PCM16, ≤30s); the backend validates container + size and writes it into
 * the pocket-voices dir.
 */
export async function companionTtsPocketImportVoice(
  voiceId: string,
  audioBase64: string,
): Promise<PocketVoiceEntry> {
  return invoke<PocketVoiceEntry>('companion_tts_pocket_import_voice', {
    voiceId,
    audioBase64,
  });
}

/** Remove a cloned voice's reference recording. Idempotent. */
export async function companionTtsPocketDeleteVoice(voiceId: string): Promise<void> {
  return invoke<void>('companion_tts_pocket_delete_voice', { voiceId });
}

/**
 * One voice reported by the Pocket TTS service. `category` is `'cloned'`
 * for the user's own `.safetensors` embeddings (the headline feature) and
 * `'premade'` for the built-in Kyutai catalog.
 */
export interface PocketVoiceEntry {
  voiceId: string;
  name: string;
  category: string;
}

export async function companionTtsPocketStatus(): Promise<PocketStatus> {
  return invoke<PocketStatus>('companion_tts_pocket_status');
}

export async function companionTtsListPocketVoices(): Promise<PocketVoiceEntry[]> {
  return invoke<PocketVoiceEntry[]>('companion_tts_list_pocket_voices');
}

// ── Speech-to-text (voice input) ────────────────────────────────────────

/**
 * Which engine transcribes the user's voice input.
 *
 * - `'browser'`: Web Speech API in the renderer (`useDictation`). Zero
 *   setup, but on WebView2 the audio is forwarded to the OS vendor's cloud
 *   STT — it leaves the device.
 * - `'whisper'`: local whisper.cpp via a sidecar binary. Audio stays
 *   on-device; requires a one-time binary install + a downloaded model.
 */
export type SttEngineId = 'browser' | 'whisper';

/** Catalog row + download status for the whisper-model browser. */
export interface WhisperModelListing {
  modelId: string;
  label: string;
  multilingual: boolean;
  approxSizeMb: number;
  description: string;
  isDownloaded: boolean;
}

/** Streaming progress for a whisper-model download (`companion://stt-download`). */
export interface SttDownloadProgress {
  modelId: string;
  state: 'queued' | 'downloading' | 'completed' | 'failed';
  bytesDownloaded: number;
  bytesTotal: number | null;
  error: string | null;
}

export const STT_DOWNLOAD_EVENT = 'companion://stt-download';

/** Install status of the local whisper engine binary. */
export interface SttEngineStatus {
  installed: boolean;
  binaryPath: string | null;
  expectedPath: string;
  expectedFilename: string;
}

/**
 * Transcribe a base64-encoded 16 kHz mono PCM WAV with the local whisper
 * engine. `language` is an optional hint (`en`, `cs`, …); omit to
 * auto-detect (multilingual models only). Returns the transcript text.
 */
export async function companionSttTranscribe(
  audioBase64: string,
  modelId: string,
  language?: string,
): Promise<string> {
  return invoke<string>(
    'companion_stt_transcribe',
    {
      audioBase64,
      modelId,
      language: language ?? null,
    },
    { timeoutMs: VOICE_IPC_TIMEOUT_MS },
  );
}

export async function companionSttListModels(): Promise<WhisperModelListing[]> {
  return invoke<WhisperModelListing[]>('companion_stt_list_models');
}

export async function companionSttDownloadModel(modelId: string): Promise<void> {
  return invoke<void>('companion_stt_download_model', { modelId }, {
    timeoutMs: ONE_LEG_INSTALL_IPC_TIMEOUT_MS,
  });
}

export async function companionSttDeleteModel(modelId: string): Promise<void> {
  return invoke<void>('companion_stt_delete_model', { modelId });
}

/** Tauri event channel for whisper sidecar install progress. */
export const STT_INSTALL_EVENT = 'companion://stt-install';

/**
 * One-click download + extract of the whisper.cpp sidecar. Progress
 * streams on {@link STT_INSTALL_EVENT} (same `SidecarInstallProgress`
 * shape the TTS installers use); resolves once the binary is in place and
 * resolvable. Windows-only for now.
 */
export async function companionSttInstallEngine(): Promise<void> {
  return invoke<void>('companion_stt_install_engine', undefined, {
    timeoutMs: ONE_LEG_INSTALL_IPC_TIMEOUT_MS,
  });
}

export async function companionSttEngineStatus(): Promise<SttEngineStatus> {
  return invoke<SttEngineStatus>('companion_stt_engine_status');
}

/** Accelerator bound to Athena's OS-level push-to-talk. Matches the in-app
 *  chord handled in `AthenaOrbLayer` so the same keys work in both scopes. */
export const COMPANION_VOICE_HOTKEY = 'CmdOrCtrl+Shift+A';

/** Tauri event emitted when the OS-level push-to-talk accelerator fires. */
export const COMPANION_HOTKEY_EVENT = 'companion://hotkey';

/**
 * Bind (or with `null`, unbind) the OS-level push-to-talk accelerator, so
 * voice reaches Athena while the user is focused in another application.
 *
 * Resolves `true` when a binding is active. Rejects when the OS refuses the
 * accelerator — most often because another application already owns it — so
 * callers should surface the failure rather than leave the user with a key
 * they believe is bound.
 */
export async function companionSetVoiceHotkey(
  accelerator: string | null,
): Promise<boolean> {
  return invoke<boolean>('companion_set_voice_hotkey', { accelerator });
}

// ── Sensory toggles (Phase 2 v2 — desktop-awareness UI) ─────────────────

export type SensorySource =
  | 'clipboard'
  | 'file_watcher'
  | 'app_focus'
  // Phase 5 v1: read-time gate for the user's active Claude CLI session.
  // Unlike the three above, no signals are captured for this — toggling it
  // controls whether the runner reads the transcript and injects a prefix.
  | 'cli_session';

export interface SensorySourceStateView {
  globalEnabled: boolean;
  clipboardEnabled: boolean;
  fileChangesEnabled: boolean;
  appFocusEnabled: boolean;
  cliSessionEnabled: boolean;
  clipboardSignalsInWindow: number;
  fileChangesSignalsInWindow: number;
  appFocusSignalsInWindow: number;
  totalSignalsCaptured: number;
}

/**
 * Read the current per-source capture-gate state for the companion's
 * ambient context. Backend defaults all per-source toggles OFF; the
 * UI flips them ON via {@link companionSetSensorySourceEnabled}.
 *
 * `totalSignalsCaptured` is u64 on the Rust side; the ts-rs binding
 * uses bigint, but we coerce to number here because JS Number is
 * sufficient for the foreseeable signal counts (a `2^53`-bound is
 * safely above the 30-signal rolling-window cap × any reasonable
 * session length).
 */
export async function companionGetSensoryState(): Promise<SensorySourceStateView> {
  const raw = await invoke<{
    globalEnabled: boolean;
    clipboardEnabled: boolean;
    fileChangesEnabled: boolean;
    appFocusEnabled: boolean;
    cliSessionEnabled?: boolean;
    clipboardSignalsInWindow: number;
    fileChangesSignalsInWindow: number;
    appFocusSignalsInWindow: number;
    totalSignalsCaptured: number | bigint;
  }>('companion_get_sensory_state');
  return {
    ...raw,
    cliSessionEnabled: raw.cliSessionEnabled ?? false,
    totalSignalsCaptured:
      typeof raw.totalSignalsCaptured === 'bigint'
        ? Number(raw.totalSignalsCaptured)
        : raw.totalSignalsCaptured,
  };
}

// ── Phase 5 v1: CLI session-resume awareness audit ────────────────────────

/**
 * One row from the `cli_session_read_audit` table — represents a single
 * time a persona execution injected a Claude CLI session block into its
 * prompt prefix. Surfaced in the "What did Athena see?" modal so the
 * user can review what was extracted on their behalf.
 */
export interface CliSessionReadAuditView {
  id: string;
  personaId: string;
  personaName: string;
  project: string;
  /** Number of conversation turns extracted (capped at 8). */
  turnCount: number;
  /** Unix epoch seconds when the read happened. */
  readAt: number;
}

/**
 * List recent CLI session read audit rows. Newest first, capped at
 * `limit` (default 50, hard-clamped server-side at 200). The audit
 * is append-only — there's no delete counterpart because the read
 * already happened. TTL eviction (24h) keeps the table bounded.
 */
export async function companionListCliSessionReads(
  limit?: number,
): Promise<CliSessionReadAuditView[]> {
  const raw = await invoke<
    Array<{
      id: string;
      personaId: string;
      personaName: string;
      project: string;
      turnCount: number | bigint;
      readAt: number | bigint;
    }>
  >('companion_list_cli_session_reads', { limit });
  return raw.map((r) => ({
    id: r.id,
    personaId: r.personaId,
    personaName: r.personaName,
    project: r.project,
    turnCount: typeof r.turnCount === 'bigint' ? Number(r.turnCount) : r.turnCount,
    readAt: typeof r.readAt === 'bigint' ? Number(r.readAt) : r.readAt,
  }));
}

/**
 * Toggle a per-source capture gate. Returns the number of signals
 * purged from the rolling window when transitioning from on → off
 * (always 0 on the off → on direction). Privacy contract: disabling
 * a source stops new capture AND drops what was already captured.
 */
export async function companionSetSensorySourceEnabled(
  source: SensorySource,
  enabled: boolean,
): Promise<number> {
  return invoke<number>('companion_set_sensory_source_enabled', { source, enabled });
}

/**
 * One captured ambient signal as the UI sees it. Mirrors the Rust-side
 * `AmbientSignalEntry` shape but with `bigint` fields coerced to `number`
 * since the rolling window holds at most ~30 signals — well below the
 * safe-integer cap.
 */
export interface SensorySignalEntry {
  id: string;
  source: SensorySource;
  summary: string;
  capturedAt: number;
  ageSecs: number;
  /**
   * Redacted preview of the captured payload (Phase 3 — clipboard MVP).
   * Present for clipboard signals when the user has the source enabled;
   * `null` for file-watcher and app-focus signals (which carry
   * everything in the summary). Credential-shaped substrings are
   * already masked at capture (`[REDACTED:jwt]`, `[REDACTED:aws-key]`,
   * `[email]`, etc.).
   */
  redactedContent: string | null;
}

/**
 * List captured ambient signals for the "What did Athena see?" view.
 * Optional `source` narrows to one of the three known sources; omitting
 * returns all sources. `limit` is clamped server-side to 200; default is
 * 50 (comfortably above the ~30 rolling-window cap).
 *
 * Returns newest-first.
 */
export async function companionListSensorySignals(
  source?: SensorySource,
  limit?: number,
): Promise<SensorySignalEntry[]> {
  const raw = await invoke<
    Array<{
      id: string;
      source: SensorySource;
      summary: string;
      capturedAt: number | bigint;
      ageSecs: number | bigint;
      redactedContent: string | null;
    }>
  >('companion_list_sensory_signals', {
    source: source ?? null,
    limit: limit ?? null,
  });
  return raw.map((s) => ({
    id: s.id,
    source: s.source,
    summary: s.summary,
    capturedAt:
      typeof s.capturedAt === 'bigint' ? Number(s.capturedAt) : s.capturedAt,
    ageSecs:
      typeof s.ageSecs === 'bigint' ? Number(s.ageSecs) : s.ageSecs,
    redactedContent: s.redactedContent,
  }));
}

/**
 * Delete a specific captured signal by id. Returns true when the signal
 * was found and removed; false when it was already gone (e.g. evicted
 * by the rolling-window TTL between the user opening the view and
 * clicking delete). Idempotent — calling twice is safe.
 */
export async function companionDeleteSensorySignal(id: string): Promise<boolean> {
  return invoke<boolean>('companion_delete_sensory_signal', { id });
}

export interface CompanionMessage {
  id: string;
  role: string;
  content: string;
  createdAt: string;
  /**
   * Set by the backend on a USER message whose turn errored (`failed`) or was
   * cut off by a restart (`interrupted`). Absent on every other row.
   */
  turnFailure?: 'failed' | 'interrupted' | null;
}

export async function companionListRecentMessages(
  limit?: number,
  /** Which conversation's transcript to read. Omit → the `'default'` thread. */
  conversationId?: string,
): Promise<CompanionMessage[]> {
  return invoke<CompanionMessage[]>('companion_list_recent_messages', { limit, conversationId });
}

/** One keyset page of older transcript, oldest-first. */
export interface CompanionMessagePage {
  messages: CompanionMessage[];
  /**
   * Cursor for the NEXT (older) page, derived backend-side from the raw
   * scanned rows — not from `messages`, which has system rows filtered
   * out. Null only when nothing was scanned.
   */
  nextBeforeCreatedAt: string | null;
  nextBeforeId: string | null;
  /**
   * True when the scan returned fewer raw rows than the limit: there is
   * no older page, regardless of how many rows survived the filter.
   */
  exhausted: boolean;
}

/**
 * Read one page of transcript older than the `(beforeCreatedAt, beforeId)`
 * cursor. Keyset, not offset — the transcript grows at the newest end
 * while the user pages backwards.
 */
export async function companionListMessagesBefore(args: {
  beforeCreatedAt: string;
  beforeId: string;
  limit?: number;
  conversationId?: string;
}): Promise<CompanionMessagePage> {
  return invoke<CompanionMessagePage>('companion_list_messages_before', args);
}

/**
 * Persist one assistant turn's side channels (narration trail, TodoWrite
 * plan, dispatcher summary, recall preview) so they survive an app
 * restart. Upsert with COALESCE semantics: omitting a field leaves the
 * stored value alone, so the `finished` write and the later
 * `turn-summary` write layer onto the same row.
 *
 * Each blob is opaque JSON owned by the frontend types — the backend
 * only stores and returns it.
 */
export async function companionSaveTurnSidecar(args: {
  episodeId: string;
  narrationJson?: string;
  stepsJson?: string;
  summaryJson?: string;
  recallJson?: string;
}): Promise<void> {
  return invoke<void>('companion_save_turn_sidecar', args);
}

/** Batch-read persisted sidecars. Ids without a row are simply absent. */
export async function companionGetTurnSidecars(
  episodeIds: string[],
): Promise<CompanionTurnSidecar[]> {
  return invoke<CompanionTurnSidecar[]>('companion_get_turn_sidecars', { episodeIds });
}

/**
 * Reset the companion conversation.
 * - Always clears the persistent Claude CLI session id (next turn starts fresh).
 * - If `wipeTranscript` is true, also clears the SQL transcript so Athena
 *   sees an empty history. Markdown episodes on disk are preserved either way.
 */
export async function companionResetConversation(
  wipeTranscript?: boolean,
  /** Which conversation to reset. Omit → the `'default'` thread. */
  conversationId?: string,
): Promise<void> {
  return invoke<void>('companion_reset_conversation', { wipeTranscript, conversationId });
}

// ── Conversations (multi-conversation thread registry) ──────────────────────
//
// Athena runs many conversations (threads), each with its own transcript +
// Claude --resume continuity, while the brain/identity stay global. These wrap
// the conversation-registry commands. See
// docs/features/companion/athena-multiconversation.md.

/** List conversations, pinned first then most-recently-active. */
export async function companionListConversations(
  includeArchived?: boolean,
): Promise<ConversationRow[]> {
  return invoke<ConversationRow[]>('companion_list_conversations', { includeArchived });
}

/** Create a fresh conversation. `origin` is `user | forwarded | proactive` (default `user`). */
export async function companionCreateConversation(
  title?: string,
  origin?: string,
): Promise<ConversationRow> {
  return invoke<ConversationRow>('companion_create_conversation', {
    title: title ?? null,
    origin: origin ?? null,
  });
}

/** Rename a conversation (user edit or Athena auto-title). */
export async function companionRenameConversation(
  conversationId: string,
  title: string,
): Promise<void> {
  return invoke<void>('companion_rename_conversation', { conversationId, title });
}

/** Archive a conversation (soft — transcript stays on disk). System threads refuse. */
export async function companionArchiveConversation(conversationId: string): Promise<void> {
  return invoke<void>('companion_archive_conversation', { conversationId });
}

/** Clear a conversation's unread badge as of now. */
export async function companionMarkConversationRead(conversationId: string): Promise<void> {
  return invoke<void>('companion_mark_conversation_read', { conversationId });
}

/**
 * Request that an in-flight turn be interrupted. Best-effort: the
 * backend polls the registry every ~200ms during streaming, so a click
 * registered between `Started` and the first CLI line lands on the
 * next tick. The partial reply (if any) is persisted as the assistant
 * episode, tagged `[interrupted by user]`. Idempotent.
 */
export async function companionInterruptTurn(turnId: string): Promise<void> {
  return invoke<void>('companion_interrupt_turn', { turnId });
}

export interface DoctrineIngestSummary {
  filesSeen: number;
  filesMissing: number;
  chunksInserted: number;
  chunksUpdated: number;
  chunksUnchanged: number;
  chunksDeleted: number;
  errors: string[];
}

/**
 * Re-run doctrine ingestion. Idempotent — unchanged chunks are skipped.
 * Useful when curated docs change and Athena should pick up the latest
 * without an app restart.
 */
export interface CompanionTemplateMatch {
  id: string;
  name: string;
  /** First ~200 chars of the instruction body. */
  snippet: string;
  category: string | null;
  connectors: string[];
}

/**
 * Lightweight keyword match against the persona_design_reviews table for
 * Athena's `show_template_suggestions` chat-card. No LLM call — the
 * widget surfaces top matches as a "worth a look" pointer; users wanting
 * LLM-ranked search use the design-reviews view's smart-search.
 */
export async function companionMatchTemplates(
  intent: string,
  limit?: number,
): Promise<CompanionTemplateMatch[]> {
  return invoke<CompanionTemplateMatch[]>('companion_match_templates', {
    intent,
    limit: limit ?? null,
  });
}

export interface CompanionDesignDecision {
  id: string;
  sessionId: string;
  personaContext: string | null;
  label: string;
  choice: string;
  rationale: string;
  decisionTimestamp: string | null;
  createdAt: string;
}

/**
 * Retrospective list of design decisions Athena has logged across all
 * conversations. Filter by `personaContext` to scope to a specific
 * persona id / build session id / intent string.
 */
export async function companionListDesignDecisions(
  personaContext?: string | null,
  limit?: number,
): Promise<CompanionDesignDecision[]> {
  return invoke<CompanionDesignDecision[]>('companion_list_design_decisions', {
    personaContext: personaContext ?? null,
    limit: limit ?? null,
  });
}

export async function companionReingestDoctrine(): Promise<DoctrineIngestSummary> {
  return invoke<DoctrineIngestSummary>('companion_reingest_doctrine');
}

// ── Phase 3: actions + approvals ───────────────────────────────────────

export interface PendingApproval {
  id: string;
  action: string;
  rationale: string;
  paramsJson: string;
  humanReviewId: string | null;
  createdAt: string;
  /**
   * Set when the app stopped while this approval's action was running (boot
   * recovery re-listed it). The action may already have taken effect, so
   * Approve is a re-run and every card rendering the row must say so.
   * Optional so fixtures written before the field still type.
   */
  interruptedAt?: string | null;
}

export interface ApprovalOutcome {
  id: string;
  status: 'approved' | 'approved_failed' | 'rejected';
  message: string;
  /**
   * UI-only follow-up the frontend should run after a successful
   * approve. Currently the only kind is `navigate` (sidebar route
   * switch); more variants will join as Phase B grows (prefill flows,
   * focus-detail, etc).
   */
  clientAction?: ClientAction | null;
}

/**
 * Client-side follow-up the frontend runs after an approval lands.
 * Discriminated by `type`. Backend mirror: `commands::companion::approvals::ClientAction`.
 *
 * - `navigate`: switch the sidebar to a top-level section.
 * - `prefill_persona_create`: stash a prefill payload + route to
 *   `personas`. UnifiedBuildEntry reads it and (if `auto_launch`)
 *   kicks off the build.
 */
export type ClientAction =
  | { type: 'navigate'; route: string }
  | {
      type: 'prefill_persona_create';
      intent: string;
      name: string | null;
      autoLaunch: boolean;
      /** Optional build strategy when autoLaunch is true. */
      mode?: 'interactive' | 'one_shot';
      /** Companion session that originated the build (threaded for BuildWatcher). */
      companionSessionId?: string | null;
    }
  | {
      type: 'open_companion_tab';
      tab: 'setup' | 'memory' | 'voice' | 'dashboard' | string;
    }
  | {
      /** Open an external URL (e.g. a dev project's test-environment) in the
       * browser via the validated `open_external_url` command. Emitted by the
       * `open_test_env` action. */
      type: 'open_external_url';
      url: string;
    }
  | {
      /** Hand a revoked/expired credential back to the operator: switch to the
       * Vault, focus this credential and arm its one-click reconnect. Emitted
       * by the `reconnect_credential` action. `accountEmail` is the provider
       * account the credential is bound to (from its ledger) so the UI can say
       * WHICH account to sign back in as; absent when none was recorded. */
      type: 'reconnect_credential';
      credentialId: string;
      accountEmail?: string | null;
    };

export async function companionListPendingApprovals(): Promise<PendingApproval[]> {
  return invoke<PendingApproval[]>('companion_list_pending_approvals');
}

export async function companionApproveAction(
  approvalId: string,
): Promise<ApprovalOutcome> {
  return invoke<ApprovalOutcome>('companion_approve_action', { approvalId });
}

export async function companionRejectAction(
  approvalId: string,
  reason?: string,
): Promise<ApprovalOutcome> {
  return invoke<ApprovalOutcome>('companion_reject_action', { approvalId, reason });
}

/** Tauri event channel emitted when a turn produces new approval rows. The
 *  registry is the one authority for the wire string. */
export const COMPANION_APPROVALS_EVENT = EventName.COMPANION_APPROVALS;

/**
 * A `ClientAction` from an approval that resolved WITHOUT a card — i.e. the
 * autonomous-mode auto-fire path. On the manual path the follow-up rides home
 * on `companionApproveAction`'s return value and `ApprovalCard` dispatches it;
 * with no card there is no return value, so the backend emits the identical
 * payload here instead. Handled by `useAthenaChatNavigation` through the same
 * `applyClientAction` the card uses — otherwise an auto-fired
 * `prefill_persona_create` / `open_test_env` would succeed silently and nothing
 * would move on screen.
 */
export const COMPANION_CLIENT_ACTION_EVENT = 'companion://client-action';

/**
 * Phase F: emitted when Athena's `open_lab` op fires. Bypasses
 * approvals like NAVIGATE_EVENT. Payload selects which persona's lab
 * to open and which mode (`arena`, `ab`, `versions`, etc.).
 */
export const COMPANION_OPEN_LAB_EVENT = 'companion://open-lab';

export interface OpenLabEvent {
  personaId: string;
  mode: string;
}

/**
 * Phase F: emitted when Athena's `compose_dashboard` op fires (auto-
 * approve path). The spec is already persisted server-side; the
 * frontend just navigates to the Companion → Dashboard tab. Empty
 * payload — no need to ship the spec across IPC, the dashboard panel
 * re-fetches from `companion_get_dashboard` on mount.
 */
export const COMPANION_COMPOSE_DASHBOARD_EVENT = 'companion://compose-dashboard';

/**
 * Tauri event for direct sidebar navigation triggered by Athena's
 * `open_route` op. Payload: the route name (string). Bypasses the
 * approval flow — the chat panel stays open and the sidebar switches
 * behind it.
 */
export const COMPANION_NAVIGATE_EVENT = 'companion://navigate';

/**
 * Tauri event for Athena's `start_guided_walkthrough` op. Payload:
 * `{ topic }`. The frontend runner (`useGuidanceRunner`) starts the
 * registry-defined walkthrough — the orb glides to each key area, the
 * relevant element glows, and Athena narrates each step.
 */
export const COMPANION_GUIDE_EVENT = 'companion://guide';

/**
 * Payload for COMPANION_GUIDE_EVENT. One of:
 *  - `topic` — a registry walkthrough (`start_guided_walkthrough`).
 *  - `pointAt` — a single ad-hoc beat (`point_at`): ring one allow-listed
 *    anchor and narrate it, no pre-authored topic.
 *  - `composeWalkthrough` — a multi-step ad-hoc tour (`compose_walkthrough`):
 *    Athena assembles the steps at runtime from the anchor catalog.
 */
export interface CompanionGuideEvent {
  topic?: string;
  pointAt?: { anchor: string; narration: string };
  composeWalkthrough?: {
    title?: string;
    steps: { anchor: string; narration: string }[];
  };
}

/** Payload for COMPANION_APPROVALS_EVENT — array of newly-created approvals. */
export interface CreatedApproval {
  id: string;
  action: string;
  paramsJson: string;
  rationale: string;
}

// ── Brain Viewer ────────────────────────────────────────────────────────

/**
 * Brain item kinds the viewer knows how to list/show.
 *
 * Facts are scoped — the backend accepts both bare `fact` (all scopes
 * mixed) and the suffixed forms `fact:user`, `fact:project`, `fact:world`
 * to filter by scope. The viewer uses the scoped variants for the
 * grouped UI and the bare form for retrieval-time identity in detail.
 *
 * Reflections: scaffolded for the next milestone — the backend already
 * tolerates the kind, but no rows exist yet. UI hides the tab until the
 * reflection generator lands.
 */
export type BrainKind =
  | 'episode'
  | 'doctrine'
  | 'identity'
  | 'constitution'
  | 'fact'
  | 'fact:user'
  | 'fact:project'
  | 'fact:world'
  | 'reflection'
  // Phase D
  | 'procedural'
  | 'procedural:chat'
  | 'procedural:action'
  | 'procedural:memory'
  | 'procedural:build'
  | 'goal'
  | 'goal:active'
  | 'goal:paused'
  | 'goal:completed'
  | 'goal:abandoned'
  | 'ritual'
  | 'ritual:quiet_hours'
  | 'ritual:cadence'
  | 'ritual:focus_window'
  | 'backlog'
  | 'backlog:self_promise'
  | 'backlog:capability_gap'
  // Audit trail of design choices — populated by the dispatcher
  // whenever Athena emits a show_decision_log card.
  | 'design_decision';

export interface BrainListItem {
  id: string;
  kind: BrainKind;
  title: string;
  preview: string;
  meta: string;
  deletable: boolean;
}

export interface BrainDetail {
  id: string;
  kind: BrainKind;
  title: string;
  content: string;
  meta: string;
  deletable: boolean;
}

export async function companionListBrainItems(
  kind: BrainKind,
  opts?: { limit?: number; offset?: number },
): Promise<BrainListItem[]> {
  return invoke<BrainListItem[]>('companion_list_brain_items', {
    kind,
    limit: opts?.limit ?? null,
    offset: opts?.offset ?? null,
  });
}

/** Single-IPC per-kind `SELECT COUNT(*)` for the Brain Viewer type picker —
 *  ships lengths only; the list command is a separate LIMIT+OFFSET page. */
export async function companionCountBrainItems(
  kinds: BrainKind[],
): Promise<Partial<Record<BrainKind, number>>> {
  return invoke<Partial<Record<BrainKind, number>>>('companion_count_brain_items', { kinds });
}

export async function companionGetBrainItem(
  kind: BrainKind,
  id: string,
): Promise<BrainDetail> {
  return invoke<BrainDetail>('companion_get_brain_item', { kind, id });
}

export async function companionDeleteBrainItem(
  kind: BrainKind,
  id: string,
): Promise<void> {
  return invoke<void>('companion_delete_brain_item', { kind, id });
}

/**
 * User-as-editor-of-record (F1): overwrite identity.md with directly edited
 * markdown (BrainViewer Edit affordance). Returns the backup file name. The
 * user owns this file and may rewrite it wholesale — this bypasses Athena's
 * anchored-diff machinery deliberately.
 */
export async function companionSaveIdentity(content: string): Promise<string> {
  return invoke<string>('companion_save_identity', { content });
}

/**
 * Fire-and-forget behavioral UX signal (F3). `payloadJson` is a tiny
 * numbers/enums blob (never raw content). Never blocks the UI — feeds the
 * weekly profile-synthesis pass that learns how the user works.
 */
export function companionRecordUxSignal(kind: string, payloadJson: string): void {
  void invoke<void>('companion_record_ux_signal', { kind, payloadJson }).catch(
    silentCatch('companion_record_ux_signal'),
  );
}

/**
 * "That's wrong" correction loop (F4): mark one identity bullet as wrong.
 * Records a correction episode and proposes a one-click RemoveBullet approval.
 */
export async function companionCorrectIdentityClaim(section: string, bullet: string): Promise<void> {
  return invoke<void>('companion_correct_identity_claim', { section, bullet });
}

/** The active engagement budget modulations (F4) — what Athena adapts. */
export async function companionGetAdaptations(): Promise<AthenaAdaptation[]> {
  return invoke<AthenaAdaptation[]>('companion_get_adaptations');
}

// ── Layered voice (docs/features/companion/layered-voice.md) ───────────

/** One layer-two report, the target of a `ref:report/<id>` link. */
export async function companionGetReport(id: string): Promise<CompanionReport> {
  return invoke<CompanionReport>('companion_get_report', { id });
}

/** Mark a report read. Idempotent. */
export async function companionMarkReportRead(id: string): Promise<void> {
  return invoke<void>('companion_mark_report_read', { id });
}

/** Every reply-register row, `default` first. Empty means the base register (3). */
export async function companionListReplyRegister(): Promise<ReplyRegisterRow[]> {
  return invoke<ReplyRegisterRow[]>('companion_list_reply_register');
}

/** Reply-shape stats over the last `days` days. Absent measures are `null`, never 0. */
export async function companionReplyShapeStats(days: number): Promise<ReplyShapeStats> {
  return invoke<ReplyShapeStats>('companion_reply_shape_stats', { days });
}

// ── Phase C: consolidation + reflection ────────────────────────────────

/**
 * One run of the consolidation pipeline. `status`:
 *   - `running` — CLI in flight (rare to see, runs are short-ish)
 *   - `review` — proposals are persisted, waiting on user review
 *   - `applied` — every item is resolved (applied or rejected)
 *   - `failed` — the CLI errored; check `errorText`
 */
export interface ConsolidationRun {
  id: string;
  status: 'running' | 'review' | 'applied' | 'failed';
  triggeredAt: string;
  completedAt: string | null;
  episodesCount: number;
  itemsTotal: number;
  itemsPending: number;
  itemsApplied: number;
  itemsRejected: number;
  summary: string | null;
  errorText: string | null;
}

export interface ConsolidationItem {
  id: string;
  consolidationId: string;
  kind: 'add' | 'update' | 'contradict';
  scope: 'user' | 'project' | 'world';
  factKey: string;
  proposedValue: string;
  sources: string[];
  importance: number;
  confidence: number;
  supersedesId: string | null;
  rationale: string | null;
  status: 'pending' | 'applied' | 'rejected';
  factId: string | null;
  createdAt: string;
  resolvedAt: string | null;
}

export interface ApplyConsolidationEdits {
  value?: string;
  key?: string;
  scope?: string;
  importance?: number;
  confidence?: number;
}

/**
 * Consolidation and reflection run one Claude call inline, under an absolute
 * backstop of 300 s and 180 s (`CONSOLIDATION_TIMEOUT` in
 * `companion/brain/consolidation.rs`, `REFLECTION_TIMEOUT` in `reflection.rs`).
 * At the 90 s IPC default the UI reported a failure while the backend went on
 * to write its proposals, and a retry ran a second pass with no dedup. Each
 * ceiling sits 30 s above its backstop; `consolidationTimeoutParity.test.ts`
 * reads the Rust constants so the two cannot drift apart.
 */
const CONSOLIDATION_IPC_TIMEOUT_MS = 330_000;
const REFLECTION_IPC_TIMEOUT_MS = 210_000;

export async function companionRunConsolidation(): Promise<string> {
  return invoke<string>('companion_run_consolidation', undefined, {
    timeoutMs: CONSOLIDATION_IPC_TIMEOUT_MS,
  });
}

export async function companionListConsolidationRuns(
  limit?: number,
): Promise<ConsolidationRun[]> {
  return invoke<ConsolidationRun[]>('companion_list_consolidation_runs', { limit });
}

export async function companionGetConsolidationItems(
  consolidationId: string,
): Promise<ConsolidationItem[]> {
  return invoke<ConsolidationItem[]>('companion_get_consolidation_items', {
    consolidationId,
  });
}

export async function companionApplyConsolidationItem(
  itemId: string,
  edits?: ApplyConsolidationEdits,
): Promise<{ itemId: string; factId: string }> {
  return invoke('companion_apply_consolidation_item', {
    itemId,
    edits: edits ?? null,
  });
}

export async function companionRejectConsolidationItem(
  itemId: string,
): Promise<void> {
  return invoke<void>('companion_reject_consolidation_item', { itemId });
}

export async function companionDecayUnusedFacts(): Promise<number> {
  return invoke<number>('companion_decay_unused_facts');
}

/**
 * Re-embed every memory that has no vector, or whose vector was written under a
 * different embedding model.
 *
 * Semantic recall only ever indexed memory at write time, so anything that
 * arrived another way — a portability import, a restored brain directory, a
 * write made while the embedder was down — had text and no vector permanently.
 * `available: false` means this build ships without an embedder; that is a
 * no-op, not a failure.
 *
 * Can take a while on a large brain, hence the generous timeout.
 */
export async function companionReembedMissing(): Promise<ReembedResult> {
  return invoke<ReembedResult>('companion_reembed_missing', undefined, {
    timeoutMs: 15 * 60 * 1000,
  });
}

export interface ReflectionRow {
  id: string;
  preview: string;
  createdAt: string;
}

export interface ReflectionDetail {
  id: string;
  body: string;
  createdAt: string;
}

export async function companionRunReflection(): Promise<string> {
  return invoke<string>('companion_run_reflection', undefined, {
    timeoutMs: REFLECTION_IPC_TIMEOUT_MS,
  });
}

// ── Phase E: proactive messaging ──────────────────────────────────────

/**
 * One nudge Athena drafted on her own initiative. `triggerKind`
 * tells the UI what kind of context to show (goal target, aging
 * promise, ritual cadence) and `triggerRef` is the row id of the
 * thing that fired (used for deep-linking from the card to the
 * brain inspector — e.g., clicking a goal-approaching nudge could
 * open the goal detail).
 */
export interface ProactiveMessage {
  id: string;
  triggerKind:
    | 'goal_target_approaching'
    | 'backlog_aging'
    | 'cadence_due'
    | 'athena_scheduled'
    | 'incident_blocker'
    | 'credential_reauth'
    | string;
  triggerRef: string | null;
  message: string;
  status: 'queued' | 'delivered' | 'engaged' | 'dismissed' | 'expired';
  createdAt: string;
  deliveredAt: string | null;
  resolvedAt: string | null;
  /**
   * ISO8601 UTC. Non-null on rows Athena scheduled via `schedule_proactive`
   * — the release sweep (`proactive::release_pending`, run on every
   * scheduler tick) holds them in `queued` until this timestamp is reached.
   * Null for trigger-driven nudges, which become deliverable immediately.
   *
   * Either way a `queued` row always resolves: it is delivered once a budget
   * slot frees up, or aged to `expired` if it waits too long (1 day for
   * trigger-driven rows, 7 days past due for scheduled commitments).
   */
  scheduledFor: string | null;
}

/** Tauri event channel — new proactive messages arriving from the engine. */
export const COMPANION_PROACTIVE_EVENT = 'companion://proactive';

export interface ProactiveDeliveryEvent {
  messages: ProactiveMessage[];
}

/** Force a trigger evaluation pass (in addition to the 5-min scheduler). */
export async function companionEvaluateProactiveNow(): Promise<number> {
  return invoke<number>('companion_evaluate_proactive_now');
}

export async function companionListProactiveMessages(
  onlyUnresolved?: boolean,
  limit?: number,
): Promise<ProactiveMessage[]> {
  return invoke<ProactiveMessage[]>('companion_list_proactive_messages', {
    onlyUnresolved: onlyUnresolved ?? null,
    limit: limit ?? null,
  });
}

export interface EngageProactiveOutcome {
  messageId: string;
  /** The message body — caller fires it through the normal chat-send path. */
  message: string;
}

export async function companionEngageProactive(
  messageId: string,
): Promise<EngageProactiveOutcome> {
  return invoke<EngageProactiveOutcome>('companion_engage_proactive', { messageId });
}

export async function companionDismissProactive(messageId: string): Promise<void> {
  return invoke<void>('companion_dismiss_proactive', { messageId });
}

// ── Phase F: dashboard composition (chat-driven UI playground) ─────────

/**
 * Widget kinds Athena can compose. Backend doesn't validate the kind
 * — it stores the spec as opaque JSON. The frontend's `widgetRegistry`
 * is the single source of truth for which kinds render and what
 * config shape each accepts.
 */
export type CompanionDashboardWidgetKind =
  | 'kpi_tile'
  | 'executions_status_chart'
  | 'cost_per_day_chart'
  | 'top_personas_list'
  // Round-2 additions — extend the visual palette without breaking
  // existing dashboards. Backend doesn't validate kinds, so old specs
  // keep rendering through the registry.
  | 'latency_distribution_chart'
  | 'success_rate_gauge'
  | 'persona_cost_donut'
  | 'activity_heatmap'
  | 'recent_executions_table';

/**
 * Spec for one widget. `config` is widget-specific — see
 * `widgetRegistry` in `sub_dashboard/`. `span` is a 1-12 grid hint;
 * the layout component clamps to row width.
 */
export interface CompanionDashboardWidget {
  id: string;
  kind: CompanionDashboardWidgetKind | string;
  title?: string;
  span?: number;
  config?: Record<string, unknown>;
}

export interface CompanionDashboardSpecBody {
  title?: string;
  widgets: CompanionDashboardWidget[];
  updatedAt?: string;
}

/** Wire shape returned by `companion_get_dashboard`. `null` when unset. */
export interface CompanionDashboardSpec {
  specJson: string;
  updatedAt: string;
}

export async function companionGetDashboard(): Promise<CompanionDashboardSpec | null> {
  return invoke<CompanionDashboardSpec | null>('companion_get_dashboard');
}

// ── Athena auditability — usage + health (direction 6, A2) ───────────

/**
 * Athena's own usage rollup over the last `days` — cost / turns / tokens by
 * day and by action type. Powers the Overview → Activity "Athena lane" (A3).
 */
export async function companionGetUsageDashboard(days: number): Promise<AthenaUsageDashboard> {
  return invoke<AthenaUsageDashboard>('companion_get_usage_dashboard', { days });
}

/**
 * Athena's operational-health snapshot over the last `days` — triage funnel,
 * proactive economy, job health. Powers the Overview → Observability "Athena
 * health" panel (A4).
 */
export async function companionGetHealth(days: number): Promise<AthenaHealth> {
  return invoke<AthenaHealth>('companion_get_health', { days });
}

/**
 * Athena's spend over the last `days`, per day and origin, with the ledger
 * each row came from stated explicitly (`turn` = `companion_turn`,
 * `dev_spend` = `dev_llm_spend`).
 *
 * "What does Athena cost per month" was previously unanswerable because her
 * spend was assumed to be split across two ledgers that nothing unioned. The
 * 2026-08-08 audit behind `companion_get_spend_rollup` found the `dev_spend`
 * half is currently empty — no companion path writes that table — so today
 * every row comes back tagged `turn`. The tag is carried anyway: it is what
 * keeps a future migration from silently double-counting.
 */
export async function companionGetSpendRollup(days: number): Promise<AthenaSpendRow[]> {
  return invoke<AthenaSpendRow[]>('companion_get_spend_rollup', { days });
}

// ── Cockpit (compose_cockpit op) ─────────────────────────────────────

export type CompanionCockpitWidgetKind =
  | 'persona_overview'
  | 'connected_services'
  | 'decisions_panel'
  | 'message_summary'
  | 'execution_facts'
  | 'linked_decisions'
  | 'linked_memories';

export interface CompanionCockpitWidget {
  id: string;
  kind: CompanionCockpitWidgetKind | string;
  title?: string;
  span?: number;
  config?: Record<string, unknown>;
  /**
   * Morning Director: enum-validated one-click actions carried by
   * briefing widgets. Raw wire shape — the frontend re-validates via
   * `parseWidgetActions` before rendering (never trust a stored spec).
   */
  actions?: Record<string, unknown>[];
}

export interface CompanionCockpitSpecBody {
  title?: string;
  widgets: CompanionCockpitWidget[];
  updatedAt?: string;
}

/** Wire shape returned by `companion_get_cockpit`. `null` when unset. */
export interface CompanionCockpitSpec {
  specJson: string;
  updatedAt: string;
}

export async function companionGetCockpit(): Promise<CompanionCockpitSpec | null> {
  return invoke<CompanionCockpitSpec | null>('companion_get_cockpit');
}

/**
 * Append a single widget to the user's cockpit. Wired to the "Pin to
 * cockpit" affordance on `InlineChatCard`. Idempotent on the backend —
 * pinning the same {kind, config} twice is a no-op.
 */
export async function companionPinWidgetToCockpit(payload: {
  kind: string;
  title?: string | null;
  config?: Record<string, unknown> | null;
}): Promise<void> {
  return invoke<void>('companion_pin_widget_to_cockpit', {
    kind: payload.kind,
    title: payload.title ?? null,
    config: payload.config ?? null,
  });
}

/**
 * Remove a cockpit widget by id. Backed by
 * `companion_unpin_widget_from_cockpit`. Idempotent — removing a
 * widget id that doesn't exist (already removed) resolves cleanly.
 *
 * Use case: per-widget "remove from cockpit" affordance on the
 * cockpit grid. Pinned widgets are durable across Athena composes;
 * this is the explicit user opt-out.
 */
export async function companionUnpinWidgetFromCockpit(widgetId: string): Promise<void> {
  return invoke<void>('companion_unpin_widget_from_cockpit', { widgetId });
}

/** Tauri event for `compose_cockpit` auto-fire. Payload is empty. */
export const COMPANION_COMPOSE_COCKPIT_EVENT = 'companion://compose-cockpit';

/**
 * Tauri event for `explain_in_cockpit` auto-fire (the orb decision `0`
 * flow). UNLIKE compose, the spec rides in the payload as a serialized
 * `CompanionCockpitSpecBody` (plus `decision_id`) and is never persisted —
 * the listener renders it as a contextual cockpit overlay.
 */
export const COMPANION_EXPLAIN_COCKPIT_EVENT = 'companion://explain-cockpit';

/** Payload of {@link COMPANION_EXPLAIN_COCKPIT_EVENT}. */
export interface CompanionExplainCockpitEvent {
  /** Serialized spec JSON: `{ title, decision_id, widgets, updated_at }`. */
  spec: string;
}

/**
 * Tauri event for `compose_canvas_panel` auto-fire (WP3 — Athena composing a
 * panel beside the Mastermind canvas). The backend validated the slug against
 * the published scene snapshot; the listener persists the spec into the canvas
 * layout document, routes to Teams → Mastermind and focuses that island.
 */
export const COMPANION_COMPOSE_CANVAS_PANEL_EVENT = 'companion://compose-canvas-panel';

/** Payload of {@link COMPANION_COMPOSE_CANVAS_PANEL_EVENT}. */
export interface CompanionComposeCanvasPanelEvent {
  /** Canvas slug (a `dev_projects.id`) the panel is anchored to. */
  slug: string;
  /** Spec-envelope version the backend emitted; unknown values are dropped. */
  specVersion: number;
  /** Serialized SurfaceSpec JSON — parsed and salvage-repaired by the panel. */
  spec: string;
}

/**
 * Tauri event for `canvas_control` auto-fire (WP4 — Athena steering the
 * Mastermind canvas). The backend validated the action against the grammar and
 * resolved any slug against the published scene; the listener routes to
 * Teams → Mastermind, dispatches into `canvasActionStore`, and reports the
 * settled result back via `companion_canvas_control_result` so it lands in the
 * session as a next-turn system note.
 */
export const COMPANION_CANVAS_CONTROL_EVENT = 'companion://canvas-control';

/** Payload of {@link COMPANION_CANVAS_CONTROL_EVENT}. */
export interface CompanionCanvasControlEvent {
  /** Companion session the op came from — echoed back with the result. */
  sessionId: string;
  /** Serialized, dispatcher-validated `CanvasActionRequest` JSON. */
  action: string;
}

// ── Inline chat-cards (show_* ops) ───────────────────────────────────

/**
 * One inline chat-card emitted via `show_persona_overview`,
 * `show_connected_services`, or `show_decisions`. The frontend renders these
 * inside the latest assistant bubble (alongside ApprovalCards / QuickReplies).
 */
export interface ChatCard {
  /** Widget kind from the cockpit registry — currently
   *  `persona_overview` | `connected_services` | `decisions_panel`. */
  kind: string;
  title?: string;
  config?: Record<string, unknown>;
  /** Durable `companion_chat_card` row id. Present ONLY for actionable kinds
   *  (`fleet_plan`, `ship_milestone`, `ship_goals`) — informational cards stay transient by
   *  design. This id is what makes a proposal survive a refresh, and what the
   *  dispatch path claims to stop a double-confirm from spawning twice. */
  id?: string;
  /** True when this card was re-hydrated from the durable table rather than
   *  arriving live on the current turn. Drives the recovery-strip label. */
  restored?: boolean;
}

/** Statuses a durable chat-card row may resolve to. `dispatched` is terminal. */
export type ChatCardStatus = 'pending' | 'dispatched' | 'dismissed' | 'superseded';

/** One durable chat-card row, as returned by `companion_list_chat_cards`. */
export interface CompanionChatCardRow {
  id: string;
  conversationId: string;
  episodeId: string | null;
  kind: string;
  title: string | null;
  configJson: string;
  status: string;
  resultJson: string | null;
  createdAt: string;
  resolvedAt: string | null;
}

/**
 * Pending actionable cards for a conversation. Called on mount and on every
 * conversation switch so a proposal stranded by a refresh comes back instead
 * of being silently lost.
 */
export async function companionListChatCards(
  conversationId: string,
  pendingOnly = true,
): Promise<CompanionChatCardRow[]> {
  return invoke<CompanionChatCardRow[]>('companion_list_chat_cards', {
    conversationId,
    pendingOnly,
  });
}

/**
 * Resolve a durable card. `dispatched` is terminal backend-side (its sessions
 * are real), so a dismissed-after-dispatch call is rejected, not silently
 * applied.
 */
export async function companionResolveChatCard(
  id: string,
  status: Exclude<ChatCardStatus, 'pending'>,
  resultJson?: string | null,
): Promise<void> {
  return invoke<void>('companion_resolve_chat_card', {
    id,
    status,
    resultJson: resultJson ?? null,
  });
}

/** Tauri event for chat-card delivery. Auto-fire, no approval. */
export const COMPANION_CHAT_CARDS_EVENT = 'companion://chat-cards';

export interface CompanionChatCardsEvent {
  turnId: string;
  cards: ChatCard[];
}

// ── Phase F: connectors pinned in the chat sidebar ────────────────────

export interface CompanionConnector {
  connectorName: string;
  enabled: boolean;
  createdAt: string;
  updatedAt: string;
}

export async function companionListActiveConnectors(): Promise<CompanionConnector[]> {
  return invoke<CompanionConnector[]>('companion_list_active_connectors');
}

/**
 * Replace the entire pinned set with `connectorNames`. Names already
 * pinned keep their `enabled` state; new names default to enabled.
 * Used by the "Apply" button on the picker modal.
 */
export async function companionSetActiveConnectors(
  connectorNames: string[],
): Promise<CompanionConnector[]> {
  return invoke<CompanionConnector[]>('companion_set_active_connectors', {
    connectorNames,
  });
}

export async function companionSetConnectorEnabled(
  connectorName: string,
  enabled: boolean,
): Promise<void> {
  return invoke<void>('companion_set_connector_enabled', {
    connectorName,
    enabled,
  });
}

export async function companionRemoveConnector(
  connectorName: string,
): Promise<void> {
  return invoke<void>('companion_remove_connector', { connectorName });
}

// ── Phase F: plugin toggles (dev_tools, future) ────────────────────────

export interface PluginToggle {
  pluginName: string;
  enabled: boolean;
  updatedAt: string;
}

export async function companionListPluginToggles(): Promise<PluginToggle[]> {
  return invoke<PluginToggle[]>('companion_list_plugin_toggles');
}

export async function companionSetPluginEnabled(
  pluginName: string,
  enabled: boolean,
): Promise<void> {
  return invoke<void>('companion_set_plugin_enabled', { pluginName, enabled });
}

// ── Phase G: project registry + background jobs ───────────────────────

export interface KnownProject {
  id: string;
  name: string;
  path: string;
  description: string | null;
  lastScanAt: string | null;
  lastScanSummary: string | null;
  createdAt: string;
  updatedAt: string;
}

export interface BackgroundJob {
  id: string;
  kind: string;
  status: 'queued' | 'running' | 'completed' | 'failed' | string;
  paramsJson: string;
  resultText: string | null;
  errorText: string | null;
  projectId: string | null;
  /**
   * Human one-liner for the in-chat task tag / activity tray
   * (e.g. "Scanning ai-paralegal"). Persisted; set at enqueue (Athena async-UX).
   */
  shortTitle?: string | null;
  /**
   * The conversation turn/episode that spawned this task, so the UI can render
   * its tag under the originating message. Persisted; `null` for untethered
   * tasks (scheduled curation, etc.). Threaded in a later phase.
   */
  parentTurnId?: string | null;
  /**
   * Conversation (thread) whose turn spawned this job — lets the pin
   * heuristic judge "was a turn streaming" against the job's own thread
   * instead of whatever thread is focused (multiconv). Serde camelCase from
   * Rust; only present when the backend stamped one — absent/`null` for
   * untethered or pre-multiconv jobs.
   */
  conversationId?: string | null;
  createdAt: string;
  startedAt: string | null;
  completedAt: string | null;
  /**
   * Live progress note present only on in-flight `companion://job` events
   * emitted by a running handler (e.g. "Calling Sentry…", "Scanned 4000
   * files…"). Absent on rows read from the DB, so the terminal event clears
   * it.
   */
  progressText?: string | null;
  /**
   * Structured progress for a determinate task (event-only, like progressText)
   * so the task tag can render a progress bar.
   */
  progressCurrent?: number | null;
  progressTotal?: number | null;
}

/** Tauri event emitted on job status transitions (queued→running, completion). */
export const COMPANION_JOB_EVENT = 'companion://job';

export async function companionListProjects(): Promise<KnownProject[]> {
  return invoke<KnownProject[]>('companion_list_projects');
}

export async function companionRegisterProject(
  name: string,
  path: string,
  description?: string,
): Promise<string> {
  return invoke<string>('companion_register_project', {
    name,
    path,
    description: description ?? null,
  });
}

export async function companionListJobs(
  onlyUnresolved?: boolean,
  limit?: number,
): Promise<BackgroundJob[]> {
  return invoke<BackgroundJob[]>('companion_list_jobs', {
    onlyUnresolved: onlyUnresolved ?? null,
    limit: limit ?? null,
  });
}

export async function companionGetJob(id: string): Promise<BackgroundJob | null> {
  return invoke<BackgroundJob | null>('companion_get_job', { id });
}

export async function companionEnqueueJob(
  kind: string,
  params?: Record<string, unknown>,
  projectId?: string,
): Promise<string> {
  return invoke<string>('companion_enqueue_job', {
    kind,
    params: params ?? null,
    projectId: projectId ?? null,
  });
}

export async function companionListReflections(
  limit?: number,
): Promise<ReflectionRow[]> {
  return invoke<ReflectionRow[]>('companion_list_reflections', { limit });
}

export async function companionGetReflection(id: string): Promise<ReflectionDetail> {
  return invoke<ReflectionDetail>('companion_get_reflection', { id });
}

// ── Dev mode (self-development loop) ───────────────────────────────────

export interface CompanionBetaFlags {
  /**
   * True when the dev-mode wrench toggle should be exposed at all —
   * i.e. this is a debug build running from a source checkout. Whether
   * the mode is ON is the runtime `companion_dev_mode` setting.
   */
  devModeAvailable: boolean;
}

export async function companionBetaFlags(): Promise<CompanionBetaFlags> {
  return invoke<CompanionBetaFlags>('companion_beta_flags');
}

/**
 * Dev builds only (the command does not exist in release binaries):
 * write a markdown conversation dump into the gitignored
 * `logs/athena-conversations/` directory at the repo root. Returns the
 * absolute path of the written file.
 */
export async function companionExportConversationLog(
  fileStem: string,
  markdown: string,
): Promise<string> {
  return invoke<string>('companion_export_conversation_log', { fileStem, markdown });
}

// ── Sleep cycle (Athena's memory maintenance pass) ──────────────────────

/**
 * Start a sleep cycle now. **Fire-and-forget** — a cycle is minutes of
 * headless model work, so this answers the moment the cycle row exists:
 * `{status: 'started', cycleId}` or `{status: 'skipped', skippedReason}`.
 * Progress is read back through the cycle-report journal.
 *
 * `force` bypasses sleep pressure, the 6h floor and the 72h staleness
 * release — but never the single-flight guard, so a force while a cycle is
 * in flight still answers `skipped`. Omit it for the ordinary path.
 */
export async function companionRunSleepCycle(force?: boolean): Promise<SleepCycleTrigger> {
  return invoke<SleepCycleTrigger>('companion_run_sleep_cycle', { force });
}

/**
 * The sleep-pressure gauge: how much new conversation is waiting, and
 * whether a cycle would start right now. Read-only and lock-free — asking
 * never perturbs a running cycle — and it is the same computation the
 * admission gate runs, not a parallel estimate.
 */
export async function companionGetSleepPressure(): Promise<SleepPressure> {
  return invoke<SleepPressure>('companion_get_sleep_pressure');
}

/** Tauri event channel for streaming Claude CLI lines into the panel. */
export const COMPANION_STREAM_EVENT = 'companion://stream';

export interface CompanionStreamEvent {
  sessionId: string;
  turnId: string;
  kind: 'started' | 'cli' | 'finished' | 'error';
  /** Raw stream-json line for kind=cli, free-form text otherwise. */
  payload: string;
}

/**
 * Per-turn rollup of what Athena's brain pulled into the system prompt.
 * Fired once per turn, right after the prompt is built and right before
 * the CLI spawn — so the panel can show a "Athena consulted N memories"
 * strip above the streaming bubble.
 */
export const COMPANION_RECALL_PREVIEW_EVENT = 'companion://recall-preview';

/** Which retrieval lane produced an entry. Stable wire values. */
export type CompanionRecallLane = 'vector' | 'keyword' | 'always' | 'recency';

export interface CompanionRecallPreviewEntry {
  /** Stable id of the underlying memory row (or doctrine file_path). */
  id: string;
  /** Short, glanceable label (≤60 chars, truncated server-side). */
  title: string;
  /**
   * How this entry got here. `always` and `recency` entries would have been
   * in the prompt whatever was asked, so they are not evidence that retrieval
   * matched anything.
   */
  lane: CompanionRecallLane;
  /**
   * Relevance in 0..1, nearest-first, for `vector` entries only. `null` for
   * every other lane — those have no distance, and drawing a bar for them
   * would invent a number.
   */
  relevance: number | null;
}

export interface CompanionRecallPreview {
  episodeCount: number;
  doctrine: CompanionRecallPreviewEntry[];
  facts: CompanionRecallPreviewEntry[];
  procedurals: CompanionRecallPreviewEntry[];
  goals: CompanionRecallPreviewEntry[];
  backlog: CompanionRecallPreviewEntry[];
  /** True when a synthesis briefing replaced raw chunks this turn. */
  synthesized: boolean;
  /** Hits retrieved and then rejected for falling outside the relevance floor. */
  droppedFar: number;
  /**
   * The floor those hits were measured against, or `null` on a build with no
   * vector lane — where there is no threshold to show.
   */
  relevanceFloor: number | null;
}

export interface CompanionRecallPreviewEvent {
  sessionId: string;
  turnId: string;
  preview: CompanionRecallPreview;
}

/**
 * Per-turn rollup of dispatcher side-effects keyed by assistant episode.
 * Fires once per turn after the dispatcher block. The panel renders a
 * tiny chip below the completed assistant bubble — total=0 turns are
 * silently elided.
 */
export const COMPANION_TURN_SUMMARY_EVENT = 'companion://turn-summary';

export interface CompanionTurnSummaryEvent {
  sessionId: string;
  turnId: string;
  assistantEpisodeId: string;
  approvals: number;
  navigations: number;
  labOpens: number;
  dashboards: number;
  cockpits: number;
  chatCards: number;
  continuation: boolean;
}
