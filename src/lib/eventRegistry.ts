/**
 * Typed Tauri Event Registry.
 *
 * Single source of truth for every Tauri event name used between
 * Rust and React. Mirrors `src-tauri/core/src/events.rs` — which is the file
 * `scripts/check-event-registry.mjs` actually diffs this one against. (This
 * comment previously named `src-tauri/src/engine/event_registry.rs`, a path
 * that does not exist: the declared authority has to be findable, or the
 * mirror has no master.)
 *
 * ## Adding a new event
 * 1. Add the name constant to `EventName`.
 * 2. Add the payload type to `EventPayloadMap`.
 * 3. Use `typedListen()` / `typedEmit()` instead of raw `listen()` / `emit()`.
 */

import { listen, emit, type UnlistenFn, type Event } from '@tauri-apps/api/event';
import type { PersonaEvent } from '@/lib/bindings/PersonaEvent';
import type { PersonaReport } from '@/lib/bindings/PersonaReport';
import type { LearnedMemoryRef } from '@/lib/bindings/LearnedMemoryRef';
import type { CircuitBreakerStatus } from '@/lib/bindings/CircuitBreakerStatus';
import type { PendingPairingView } from '@/lib/bindings/PendingPairingView';
import type { RadioState } from '@/lib/bindings/RadioState';
import type { KbExtractionProgress } from '@/lib/bindings/KbExtractionProgress';
import type { ContestChangedPayload } from '@/lib/bindings/ContestChangedPayload';
import type { ReloginState } from '@/lib/bindings/ReloginState';
import type { CompanionsStatusDto } from '@/lib/bindings/CompanionsStatusDto';
import type { CuratorPulsePayload } from '@/lib/bindings/CuratorPulsePayload';
import type { CircuitTransitionEvent } from '@/lib/bindings/CircuitTransitionEvent';
import type { TraceSpan } from '@/lib/bindings/TraceSpan';
import type { ExecutionTrace } from '@/lib/bindings/ExecutionTrace';
import type { AuthStateResponse } from '@/lib/bindings/AuthStateResponse';
import type { TestScenario } from '@/lib/bindings/TestScenario';
import type { TestScores } from '@/lib/bindings/TestScores';
import type { NoteStatus } from '@/lib/bindings/NoteStatus';
import type { NoteComment } from '@/lib/bindings/NoteComment';
import type { SetupUpdatedEvent } from '@/lib/bindings/SetupUpdatedEvent';
import type { TwinSampleUpdatedEvent } from '@/lib/bindings/TwinSampleUpdatedEvent';
// Not a generated binding yet: `BrowserTab` is WP0's hand-written wire contract
// (`src/features/browser/types.ts`), which WP4 re-points at `@/lib/bindings`
// once the Rust side carries `#[derive(TS)] #[ts(export)]`.
import type { BrowserTab } from '@/features/browser/types';
import type { DevServerView } from '@/lib/bindings/DevServerView';
import type { CharterAct } from '@/lib/bindings/CharterAct';

// ---------------------------------------------------------------------------
// Event name constants (keep in sync with Rust event_registry::event_name)
// ---------------------------------------------------------------------------

export const EventName = {
  // Execution core
  EXECUTION_OUTPUT: 'execution-output',
  EXECUTION_STATUS: 'execution-status',
  EXECUTION_EVENT: 'execution-event',
  EXECUTION_TRACE_SPAN: 'execution-trace-span',
  EXECUTION_TRACE: 'execution-trace',
  EXECUTION_HEARTBEAT: 'execution-heartbeat',
  EXECUTION_FILE_CHANGE: 'execution-file-change',
  EXECUTION_PROGRESS: 'execution-progress',
  EXECUTION_REVIEW_REQUEST: 'execution-review-request',

  // Queue
  QUEUE_STATUS: 'queue-status',

  // Auth
  AUTH_STATE_CHANGED: 'auth-state-changed',
  AUTH_ERROR: 'auth-error',

  // Findings loop — a scheduled `health_ingest` system op asks the app to sweep
  // every sensor and verify what already shipped (docs/plans/dev-findings-loop.md).
  HEALTH_INGEST_REQUESTED: 'health-ingest-requested',
  /** A `signal_dispatch_*` op fired: get work started on a finding (runner | fleet). */
  SIGNAL_DISPATCH_REQUESTED: 'signal-dispatch-requested',

  // Healing
  HEALING_EVENT: 'healing-event',
  HEALING_ISSUE_UPDATED: 'healing-issue-updated',
  AUTO_FIX_COMPLETED: 'auto-fix-completed',
  AI_HEALING_STATUS: 'ai-healing-status',
  AI_HEALING_OUTPUT: 'ai-healing-output',

  // Circuit breaker
  CIRCUIT_BREAKER_TRANSITION: 'circuit-breaker-transition',
  CIRCUIT_BREAKER_GLOBAL_TRIPPED: 'circuit-breaker-global-tripped',

  // Event bus
  EVENT_BUS: 'event-bus',

  // Messages
  REPORT_CREATED: 'report-created',
  // Persona channel (channels-v2 W4): fired after a user post lands and again
  // after the persona's reply/failure row lands.
  PERSONA_CHANNEL_MESSAGE: 'persona-channel-message',

  // Design & review
  DESIGN_STATUS: 'design-status',
  DESIGN_OUTPUT: 'design-output',
  DESIGN_REVIEW_STATUS: 'design-review-status',
  DESIGN_REVIEW_OUTPUT: 'design-review-output',
  MANUAL_REVIEW_RESOLVED: 'manual-review-resolved',
  REVIEW_DISPATCH_BLOCKED: 'review-dispatch-blocked',
  REVIEW_MESSAGE_ADDED: 'review-message-added',
  // Persona event-bus signals published when a human review is resolved (by the
  // user OR by Athena). Backend bus events personas subscribe to for
  // event-orchestrated continuation; mirrored here for Rust↔TS name parity.
  REVIEW_DECISION_APPROVED: 'review_decision.approved',
  REVIEW_DECISION_REJECTED: 'review_decision.rejected',
  REVIEW_DECISION_RESOLVED: 'review_decision.resolved',
  // Published when an incident is resolved (user or Athena); personas subscribe
  // for event-orchestrated continuation. Backend bus event; mirrored for parity.
  INCIDENT_RESOLVED: 'incident_resolved',

  // Build session
  BUILD_SESSION_EVENT: 'build-session-event',
  BUILD_TEST_TOOL_RESULT: 'build-test-tool-result',

  // Test runner
  TEST_RUN_STATUS: 'test-run-status',
  N8N_TEST_STATUS: 'n8n-test-status',
  N8N_TEST_OUTPUT: 'n8n-test-output',

  // N8N transform
  N8N_TRANSFORM_STATUS: 'n8n-transform-status',
  N8N_TRANSFORM_OUTPUT: 'n8n-transform-output',
  N8N_TRANSFORM_SECTION: 'n8n-transform-section',

  // Template generation & adoption
  TEMPLATE_GENERATE_STATUS: 'template-generate-status',
  TEMPLATE_GENERATE_OUTPUT: 'template-generate-output',
  TEMPLATE_ADOPT_STATUS: 'template-adopt-status',
  TEMPLATE_ADOPT_OUTPUT: 'template-adopt-output',
  TEAM_PRESET_ADOPT_PROGRESS: 'team-preset-adopt-progress',

  // Knowledge base
  KB_INGEST_PROGRESS: 'kb:ingest_progress',
  KB_INGEST_COMPLETE: 'kb:ingest_complete',
  KB_INGEST_ERROR: 'kb:ingest_error',

  // Credential automation
  AUTO_CRED_BROWSER_STATUS: 'auto-cred-browser-status',
  AUTO_CRED_BROWSER_PROGRESS: 'auto-cred-browser-progress',
  AUTO_CRED_OPEN_URL: 'auto-cred-open-url',

  // Credential design & negotiation
  CREDENTIAL_DESIGN_STATUS: 'credential-design-status',
  CREDENTIAL_DESIGN_OUTPUT: 'credential-design-output',
  CREDENTIAL_NEGOTIATION_STATUS: 'credential-negotiation-status',
  CREDENTIAL_NEGOTIATION_PROGRESS: 'credential-negotiation-progress',
  AUTOMATION_DESIGN_STATUS: 'automation-design-status',

  // Database query tools
  NL_QUERY_STATUS: 'nl-query-status',
  NL_QUERY_OUTPUT: 'nl-query-output',
  QUERY_DEBUG_STATUS: 'query-debug-status',
  QUERY_DEBUG_OUTPUT: 'query-debug-output',
  SCHEMA_PROPOSAL_STATUS: 'schema-proposal-status',
  SCHEMA_PROPOSAL_OUTPUT: 'schema-proposal-output',

  // Setup / installer
  SETUP_OUTPUT: 'setup-output',
  SETUP_STATUS: 'setup-status',

  // Context generation & idea scanning
  CONTEXT_GEN_STATUS: 'context-gen-status',
  CONTEXT_GEN_OUTPUT: 'context-gen-output',
  CONTEXT_GEN_COMPLETE: 'context-gen-complete',
  // Dev-tools context-scan lifecycle, published to the persona-event BUS
  // (not the direct context-gen channel) so it surfaces in the Live Stream.
  DEV_TOOLS_CONTEXT_SCAN_STARTED: 'dev_tools.context_scan_started',
  DEV_TOOLS_CONTEXT_SCAN_COMPLETED: 'dev_tools.context_scan_completed',
  /**
   * A write landed on ANY of the four Ship-planner tables (dev_goals,
   * dev_milestones, dev_milestone_items, dev_use_cases), whoever the writer
   * was. Pushed by the SQLite update hook in `db/src/cdc.rs`, so an Athena
   * approval executor, a Fleet session through the management API and the CLI
   * ingest door all reach it without any of them knowing the planner exists.
   * ONE name for four tables: the unit of invalidation is the Ship slice.
   */
  DEV_TOOLS_SHIP_CHANGED: 'dev-tools-ship-changed',
  /**
   * Lifecycle v2: a write landed on `dev_lifecycle_versions` (a version append
   * or its install task) or `dev_lifecycle_evidence` (a finished task's
   * evidence). Pushed by the SQLite update hook in `db/src/cdc.rs`; the
   * journey refetches its snapshot. ONE name for both tables.
   */
  DEV_TOOLS_LIFECYCLE_CHANGED: 'dev-tools-lifecycle-changed',
  /**
   * The council store changed for a project: the ingest door absorbed a run,
   * the decide command recorded a verdict, or the tier of a subject moved.
   * ONE name for the whole council slice, like DEV_TOOLS_SHIP_CHANGED — the
   * unit of invalidation is "this project's council states", not a table.
   */
  DEV_TOOLS_COUNCIL_CHANGED: 'dev-tools://council-changed',
  // Findings-loop SIGNAL events (docs/plans/dev-findings-loop.md) — published on
  // the persona-event bus from the repo layer (create_finding / verify-state
  // writes), so triggers and the dispatch ops can route off them.
  SIGNAL_RAISED: 'signal.raised',
  SIGNAL_VERIFIED: 'signal.verified',
  IDEA_SCAN_STATUS: 'idea-scan-status',
  IDEA_SCAN_OUTPUT: 'idea-scan-output',
  IDEA_SCAN_COMPLETE: 'idea-scan-complete',
  KPI_SCAN_STATUS: 'kpi-scan-status',
  KPI_SCAN_OUTPUT: 'kpi-scan-output',
  KPI_SCAN_COMPLETE: 'kpi-scan-complete',
  // KPI measurement compose/propose (Factory measurement setup)
  KPI_COMPOSE_STATUS: 'kpi-compose-status',
  KPI_COMPOSE_OUTPUT: 'kpi-compose-output',
  // Use-case proposal scan (behavioral slice layer under the context map)
  USE_CASE_SCAN_STATUS: 'use-case-scan-status',
  USE_CASE_SCAN_OUTPUT: 'use-case-scan-output',
  USE_CASE_SCAN_COMPLETE: 'use-case-scan-complete',

  // Task executor
  TASK_EXEC_STATUS: 'task-exec-status',
  TASK_EXEC_OUTPUT: 'task-exec-output',
  TASK_EXEC_COMPLETE: 'task-exec-complete',

  // Twin Training Studio (background batch question/answer generation)
  TWIN_STUDIO_STATUS: 'twin-studio-status',
  TWIN_STUDIO_OUTPUT: 'twin-studio-output',
  TWIN_STUDIO_PROGRESS: 'twin-studio-progress',
  TWIN_STUDIO_COMPLETE: 'twin-studio-complete',

  // Twin setup plan (background planner / reconciler changed the session)
  TWIN_SETUP_UPDATED: 'twin-setup-updated',

  // Twin learn-from-sample (a sample's background analysis changed state)
  TWIN_SAMPLE_UPDATED: 'twin-sample-updated',

  // Obsidian Brain — Revitalize (background vault memory optimization)
  OBSIDIAN_REVITALIZE_STATUS: 'obsidian-revitalize-status',
  OBSIDIAN_REVITALIZE_OUTPUT: 'obsidian-revitalize-output',

  // Auto-run scheduler
  AUTO_RUN_STATUS: 'auto-run-status',
  AUTO_RUN_COMPLETE: 'auto-run-complete',

  // Recipe
  RECIPE_EXECUTION_STATUS: 'recipe-execution-status',
  RECIPE_GENERATION_STATUS: 'recipe-generation-status',
  RECIPE_VERSIONING_STATUS: 'recipe-versioning-status',

  // Rotation
  ROTATION_COMPLETED: 'rotation-completed',
  ROTATION_ANOMALY: 'rotation-anomaly',

  // Background monitoring
  OVERDUE_TRIGGERS_FIRED: 'overdue-triggers-fired',
  ZOMBIE_EXECUTIONS_DETECTED: 'zombie-executions-detected',
  EXECUTIONS_SILENT_DETECTED: 'executions-silent-detected',
  AUTO_ROLLBACK_TRIGGERED: 'auto-rollback-triggered',
  SUBSCRIPTION_CRASHED: 'subscription-crashed',

  // Relay
  CLOUD_WEBHOOK_RELAY_STATUS: 'cloud-webhook-relay-status',
  SMEE_RELAY_STATUS: 'smee-relay-status',

  // Context rules
  CONTEXT_RULE_MATCH: 'context-rule-match',

  // Clipboard watcher (ambient agent)
  CLIPBOARD_ERROR_DETECTED: 'clipboard-error-detected',

  // Assertion results
  ASSERTION_RESULTS: 'assertion-results',

  // Pipeline
  PIPELINE_STATUS: 'pipeline-status',
  PIPELINE_CYCLE_WARNING: 'pipeline-cycle-warning',
  PIPELINE_APPROVAL_NEEDED: 'pipeline-approval-needed',

  // Team assignments (orchestration Phase A)
  TEAM_ASSIGNMENT_PROGRESS: 'team-assignment-progress',

  // P2P
  P2P_MANIFEST_SYNC_PROGRESS: 'p2p:manifest-sync-progress',
  NETWORK_SNAPSHOT_UPDATED: 'network:snapshot-updated',
  /** Full list of device pairings awaiting a decision on THIS device. */
  DEVICE_PAIRING_REQUESTED: 'network:device-pairing-requested',
  /** One remote-job row changed state. Payload is the whole updated row. */
  REMOTE_JOB_UPDATED: 'network:remote-job-updated',
  /**
   * One remote session's view changed on the ORIGINATING device: a mirror frame
   * arrived, its job changed status, or liveness turned it `unknown`.
   */
  REMOTE_SESSION_UPDATED: 'network:remote-session-updated',
  /** One chunk of a subscribed remote session's terminal output (lossy tail). */
  REMOTE_SESSION_OUTPUT: 'network:remote-session-output',
  /**
   * Device mesh: one paired device's latest snapshot landed here, or its
   * liveness turned `unknown`. Payload: that device's whole `MeshDeviceView`.
   */
  DEVICE_SNAPSHOT: 'network:device-snapshot',
  /**
   * A paired device asked THIS device to run something and the answering turn
   * started / finished. The turn is `suppress_chat`, so this is the ONLY signal
   * the frontend gets — it drives the ambient orb notice, nothing else.
   */
  REMOTE_JOB_TURN: 'companion://remote-job-turn',

  // Notification delivery
  NOTIFICATION_DELIVERY: 'notification-delivery',

  // Credential reauth (OAuth grant revoked)
  CREDENTIAL_REAUTH_REQUIRED: 'credential-reauth-required',
  // Credential reauth resolved (grant restored via successful re-auth/recapture)
  CREDENTIAL_REAUTH_RESOLVED: 'credential-reauth-resolved',

  // Share link (deep link received from OS)
  SHARE_LINK_RECEIVED: 'share-link-received',

  // Gallery import (personas://import/<slug> deep link received from OS)
  GALLERY_IMPORT_REQUESTED: 'gallery-import-requested',

  // Referral (personas://ref/<code> deep link received from OS)
  REFERRAL_RECEIVED: 'referral-received',
  PERSONA_LINK_OPENED: 'persona-link-opened',
  EXECUTION_LINK_OPENED: 'execution-link-opened',

  // Cloud-app pairing request (personas://pair deep link or POST /pair/request)
  PAIRING_REQUESTED: 'pairing-requested',

  // Engine fallback (unrecognized engine setting)
  ENGINE_FALLBACK: 'engine-fallback',

  // Persona health (push-based summary refresh signal from backend)
  PERSONA_HEALTH_CHANGED: 'persona-health-changed',

  // A paired phone's command (pause / resume / cancel) ran here with no prompt
  REMOTE_COMMAND_APPLIED: 'remote-command-applied',

  // Persona chat row changed (CDC on chat_messages / chat_session_context):
  // a turn's reply, or a turn a paired phone started, landed
  CHAT_CHANGED: 'chat-changed',

  // SLA reliability breach (published to the persona-event bus on the
  // execution-completion path; one enter-event + one recovery per episode)
  SLA_BREACH_OPENED: 'sla.breach.opened',
  SLA_BREACH_RECOVERED: 'sla.breach.recovered',

  // System trace (frontend-only, emitted by systemTrace module)
  SYSTEM_TRACE_UPDATED: 'system-trace-updated',

  // Process activity (global background process lifecycle)
  PROCESS_ACTIVITY: 'process-activity',

  // Titlebar notification (persona message delivery — v3.2 DELIV-02)
  TITLEBAR_NOTIFICATION: 'titlebar-notification',

  // One-shot build terminal phase reached (Promoted | Failed). Frontend
  // listener adds an entry to the notification bell with a deep-link to
  // the persona's draft so the user can review what landed.
  BUILD_ONESHOT_TERMINAL: 'build-oneshot-terminal',

  // Fleet plugin (DEV-only Claude Code session aggregator)
  FLEET_SESSION_OUTPUT: 'fleet-session-output',
  FLEET_SESSION_STATE: 'fleet-session-state',
  FLEET_SESSION_EXITED: 'fleet-session-exited',
  FLEET_REGISTRY_CHANGED: 'fleet-registry-changed',
  FLEET_QUEUE_CHANGED: 'fleet-queue-changed',
  /** Latest CPU/RAM/GPU sample of every live run, every 5 s while any is live. */
  FLEET_RESOURCE_SAMPLE: 'fleet-resource-sample',
  // Claude plan re-login progress (spark claude-plan-switch); payload = ReloginState.
  FLEET_CLAUDE_RELOGIN_PROGRESS: 'fleet-claude-relogin-progress',

  // Contest plugin: a seat changed state or an autopilot chain step moved.
  CONTEST_CHANGED: 'contest-changed',

  // Companion / MCP bridges and plugin surfaces (see events.rs for why these
  // were off-registry until the call-site scan).
  MCP_GUIDANCE_REQUEST: 'athena://mcp/guidance-request',
  MCP_APPROVAL_REQUEST: 'athena://mcp/approval-request',
  ORCHESTRATION_DIGEST_CHANGED: 'athena://orchestration/digest-changed',
  FLEET_AUTO_DECIDED: 'athena://fleet/auto-decided',
  COMPANIONS_STATUS_CHANGED: 'companions://status-changed',
  // Curator's loop, every time her observable state moves. See the payload
  // entry below for why the whole runtime rides on it.
  CURATOR_PULSE: 'curator://pulse',
  STANDARDS_SCAN_STATUS: 'dev_tools_standards_scan_status',
  RADIO_STATE: 'radio:state',
  KB_EXTRACTION_PROGRESS: 'kb-extraction-progress',
  /** New pending approval rows (a turn, or a background pass that files one). */
  COMPANION_APPROVALS: 'companion://approvals',
  /** A standup revision moved; payload names which one (re-read with standupCurrent). */
  STANDUP_UPDATED: 'standup://updated',

  // Notepad — emitted by the run-artifact sweeper after it flips a note's
  // status (published → in_progress → completed/failed).
  NOTEPAD_NOTE_CHANGED: 'notepad-note-changed',
  // Notepad — one per-note thread entry written or answered (comment, review,
  // verdict stamp, status milestone). Payload is the full row.
  NOTEPAD_NOTE_COMMENT: 'notepad-note-comment',

  // Browser > Webview — the WHOLE tab list, every time any of it moves.
  // Emitted to the `main` webview only; page webviews never receive app events.
  BROWSER_TABS: 'browser-tabs',

  // Browser > Whitelist — one origin's controllability scan moved. Carries
  // the status and the tier, never the report: the report is a row the page
  // already re-reads, and a second copy on the wire can disagree with it.
  BROWSER_SCAN: 'browser-scan',
  /** Browser > Server control: the whole dev-server list, on every change. */
  DEV_SERVERS_CHANGED: 'dev-servers-changed',
  /** Mandate lanes: one `charter_acts` row was recorded (decision, envelope change or revert). */
  CHARTER_ACT_RECORDED: 'charter-act-recorded',
} as const;

export type EventNameValue = (typeof EventName)[keyof typeof EventName];

// ---------------------------------------------------------------------------
// Concrete payload interfaces (mirrors Rust structs in src-tauri/src)
// ---------------------------------------------------------------------------

/** Discriminated union for structured execution events (engine/types.rs StructuredExecutionEvent). */
export type ExecutionEventPayload =
  | { type: 'text'; execution_id: string; content: string }
  | { type: 'tool_use'; execution_id: string; tool_name: string; input_preview: string }
  | {
      type: 'todo_update';
      execution_id: string;
      items: Array<{ content: string; status: string; active_form?: string }>;
    }
  | { type: 'tool_result'; execution_id: string; content_preview: string }
  | { type: 'system_init'; execution_id: string; model: string; session_id?: string }
  | {
      type: 'result';
      execution_id: string;
      duration_ms?: number;
      cost_usd?: number;
      input_tokens?: number;
      output_tokens?: number;
      cache_read_tokens?: number;
      cache_creation_tokens?: number;
      model?: string;
      session_id?: string;
    }
  | { type: 'file_change'; execution_id: string; path: string; change_type: string }
  | { type: 'heartbeat'; execution_id: string; elapsed_ms: number; silence_ms: number }
  | { type: 'subagent_started'; execution_id: string; task_id: string; tool_use_id: string; subagent_type: string; description: string }
  | { type: 'subagent_update'; execution_id: string; task_id: string; status: string; total_tokens?: number; duration_ms?: number }
  | { type: 'subagent_message'; execution_id: string; parent_tool_use_id: string; text: string; tool_name?: string };

/** Cloud execution progress (cloud/runner.rs). */
export interface ExecutionProgressPayload {
  execution_id: string;
  progress: {
    stage?: string;
    tool?: string;
    percent?: number;
  };
}

/** Cloud execution review request (cloud/runner.rs). */
export interface ExecutionReviewRequestPayload {
  execution_id: string;
  reviews: Array<{
    review_id: string;
    title: string;
    description?: string;
    status: string;
  }>;
}

/** Healing event (engine/types.rs HealingEventPayload). */
/** The `health_ingest` system op fired (schedule / event / manual run-now). */
export interface HealthIngestRequestedPayload {
  projectId: string;
  /** "schedule" | "event" | "manual" — diagnostics only. */
  source: string;
  /** The automation row that fired this — the frontend reports the run's real
   *  outcome back to it via `system_ops_report_outcome`. Absent on ad-hoc runs. */
  automationId?: string | null;
}

/** Dispatch a finding. `target` is the route's choice, not the engine's. */
export interface SignalDispatchRequestedPayload {
  ideaId: string;
  target: 'runner' | 'fleet';
  source: string;
  /** See HealthIngestRequestedPayload.automationId. */
  automationId?: string | null;
}

export interface HealingEventPayload {
  issue_id: string;
  persona_id: string;
  execution_id: string;
  title: string;
  action: string;
  auto_fixed: boolean;
  severity: string;
  suggested_fix?: string;
  persona_name: string;
  description?: string;
  strategy?: string;
  backoff_seconds?: number;
  retry_number?: number;
  max_retries?: number;
}

/** Healing issue status transition (auto-fix confirmed or reverted). */
export interface HealingIssueUpdatedPayload {
  issueId: string;
  personaId: string;
  executionId: string | null;
  newStatus: string;
  transition: string;
}

/** Design status (BackgroundJob pattern). */
export interface DesignStatusPayload {
  job_id: string;
  status: string;
  error?: string;
}

/** Design review status (commands/design/reviews.rs DesignReviewStatusEvent). */
export interface DesignReviewStatusPayload {
  run_id: string;
  test_case_index: number;
  total: number;
  status: string;
  test_case_name: string;
  error_message?: string;
  elapsed_ms?: number;
}

/** Design review output (commands/design/reviews.rs DesignReviewOutputEvent). */
export interface DesignReviewOutputPayload {
  run_id: string;
  test_case_index: number;
  line: string;
}

/** An approved review's chosen action could not be carried out (the follow-up
 *  run failed to start — commonly needs_credentials). GAP 1. */
export interface ReviewDispatchBlockedPayload {
  reviewId: string;
  personaId: string;
  personaName?: string | null;
  action: string;
  reason: string;
}

/** Manual review resolved (commands/design/reviews.rs ManualReviewResolvedEvent). */
export interface ManualReviewResolvedPayload {
  review_id: string;
  /** `null` for a review raised outside any run (the headless App Master's report approval). */
  execution_id: string | null;
  persona_id: string;
  status: string;
  /** What the resolution taught the fleet (Phase 2 — visible learning). Null
   *  when no new memory was written (dedup-skip / pending). */
  learned?: LearnedMemoryRef | null;
}

/** Review message added (db/models/review.rs ReviewMessage). */
export interface ReviewMessageAddedPayload {
  id: string;
  review_id: string;
  role: string;
  content: string;
  metadata?: string;
  created_at: string;
}

/** Build session event (discriminated by `type` field, engine/build_session.rs). */
export type BuildSessionEventPayload =
  | { type: 'cell_update'; session_id: string; cell_key: string; data: unknown; status: string }
  | { type: 'question'; session_id: string; cell_key: string; question: string; options: string[] | null }
  | { type: 'progress'; session_id: string; dimension: string | null; message: string; percent: number | null; activity?: string }
  | { type: 'error'; session_id: string; cell_key: string | null; message: string; retryable: boolean }
  | { type: 'session_status'; session_id: string; phase: string; resolved_count: number; total_count: number }
  // v3 capability-framework events — additive, coexist with legacy events.
  | { type: 'behavior_core_update'; session_id: string; data: unknown; status: string }
  | { type: 'capability_enumeration_update'; session_id: string; data: unknown; status: string }
  | {
      type: 'capability_resolution_update';
      session_id: string;
      capability_id: string;
      field: string;
      value: unknown;
      status: string;
    }
  | { type: 'persona_resolution_update'; session_id: string; field: string; value: unknown; status: string }
  | {
      type: 'clarifying_question_v3';
      session_id: string;
      scope: string;
      capability_id: string | null;
      field: string | null;
      question: string;
      options: string[] | null;
    }
  // Provisional first-turn preview (engine/build_session/provisional.rs).
  | { type: 'provisional_capability_enumeration'; session_id: string; data: unknown }
  | {
      type: 'provisional_capability_resolution';
      session_id: string;
      capability_id: string;
      field: string;
      value: unknown;
      cell_key: string | null;
    }
  | {
      type: 'provisional_settled';
      session_id: string;
      retracted_capability_ids: string[];
      retracted_resolutions: Array<[string, string]>;
    };

/** Build test tool result (engine/build_session.rs). */
export interface BuildTestToolResultPayload {
  session_id: string;
  tool_name: string;
  status: string;
  http_status?: number;
  latency_ms?: number;
  error?: string;
  connector?: string;
  tested?: number;
}

/**
 * Test run status (engine/test_runner.rs TestRunStatusEvent).
 *
 * `scores` and `scenarios` use the ts-rs-generated types from Rust as the
 * source of truth — previously they were declared inline and drifted from the
 * Rust shape (TestScenario was missing 4 fields; TestScores nested keys had no
 * binding). Other fields stay `T?` for compat with `mapRunStatusPayload`,
 * which expects optional snake_case top-level keys.
 */
export interface TestRunStatusPayload {
  run_id: string;
  phase: string;
  scenarios_count?: number;
  current?: number;
  total?: number;
  model_id?: string;
  scenario_name?: string;
  status?: string;
  scores?: TestScores | null;
  summary?: unknown;
  error?: string;
  scenarios?: Array<TestScenario> | null;
  elapsed_ms?: number;
}

/** N8N transform section (commands/design/n8n_transform/cli_runner.rs). */
export interface N8nTransformSectionPayload {
  transformId: string;
  section: {
    kind?: string;
    index?: number;
    label?: string;
    data?: unknown;
    validation?: {
      valid: boolean;
      errors?: string[];
      warnings?: string[];
    };
  };
}

/** KB ingest progress (db/models/knowledge_base.rs KbIngestProgress, camelCase). */
export interface KbIngestProgressPayload {
  jobId: string;
  kbId: string;
  status: string;
  documentsTotal: number;
  documentsDone: number;
  chunksCreated: number;
  currentFile?: string;
  error?: string;
}

/** Context generation complete (commands/infrastructure/context_generation.rs). */
export interface ContextGenCompletePayload {
  scan_id: string;
  groups_created: number;
  contexts_created: number;
  files_mapped: number;
  /**
   * Reference entries the scan refused to publish because they resolved to
   * nothing: `db_tables` naming no table the project defines, `cross_refs`
   * naming no existing context. Emitted by
   * `context_generation.rs::prune_unresolvable_references` so a scan that
   * discarded invented references reports it instead of looking spotless.
   */
  db_tables_dropped?: number;
  cross_refs_dropped?: number;
  status: string;
  error?: string;
}

/**
 * Dev-tools context-scan lifecycle, published to the persona-event BUS so it
 * surfaces in the Live Stream (engine/system_ops.rs::publish_context_scan_event).
 * The base fields are stamped by the publisher; the rest are merged per phase.
 */
export interface DevToolsContextScanStartedPayload {
  project_id: string;
  project_name: string;
  phase: string;
  delta_mode: boolean;
  is_rescan: boolean;
}

/**
 * The `completed` phase carries the scan summary — or, when the scan failed,
 * `status: "failed"` plus an `error` and no counts.
 */
export interface DevToolsContextScanCompletedPayload {
  project_id: string;
  project_name: string;
  phase: string;
  status: string;
  scan_id: string;
  groups_created?: number;
  contexts_created?: number;
  files_mapped?: number;
  error?: string;
}

/** Idea scan complete (commands/infrastructure/idea_scanner.rs). */
export interface IdeaScanCompletePayload {
  scan_id: string;
  idea_count: number;
}

/** Cloud webhook relay status (engine/cloud_webhook_relay.rs, camelCase). */
export interface CloudWebhookRelayStatusPayload {
  connected: boolean;
  lastPollAt?: string;
  activeWebhookTriggers: number;
  totalRelayed: number;
  error?: string;
}

/** Smee relay status (engine/smee_relay.rs, camelCase). */
export interface SmeeRelayStatusPayload {
  connected: boolean;
  eventsRelayed: number;
  lastEventAt?: string;
  error?: string;
}

/** Context rule match (engine/context_rules.rs ContextRuleMatch, camelCase). */
export interface ContextRuleMatchPayload {
  ruleId: string;
  personaId: string;
  ruleName: string;
  eventSummary: string;
  matchedAt: number;
}

/** Clipboard error detection result with KB matches (ambient agent). */
export interface ClipboardErrorDetectedPayload {
  detection: {
    errorType: string;
    summary: string;
    confidence: number;
  };
  matches: Array<{
    kbName: string;
    chunkText: string;
    similarity: number;
    sourceFile: string | null;
  }>;
}

/** Assertion results summary (db/models/output_assertion.rs ExecutionAssertionSummary, camelCase). */
export interface AssertionResultsPayload {
  executionId: string;
  total: number;
  passed: number;
  failed: number;
  results: Array<{
    id: string;
    assertionId: string;
    executionId: string;
    personaId: string;
    passed: boolean;
    explanation: string;
    matchedValue?: string;
    evaluationMs: number;
    createdAt: string;
  }>;
}

/** Pipeline node status (commands/teams/teams.rs json!). */
export interface PipelineNodeStatus {
  member_id: string;
  persona_id: string;
  status: string;
}

/** Pipeline status event (commands/teams/teams.rs). */
export interface PipelineStatusPayload {
  pipeline_id: string;
  team_id: string;
  status: string;
  node_statuses: PipelineNodeStatus[];
  memories_created?: number;
}

/** Pipeline cycle warning (commands/teams/teams.rs). */
export interface PipelineCycleWarningPayload {
  team_id: string;
  pipeline_id: string;
  cycle_member_ids: string[];
}

/** Pipeline node approval gate request (engine/pipeline_executor.rs json!). */
export interface PipelineApprovalNeededPayload {
  run_id: string;
  team_id: string;
  member_id: string;
  persona_name: string;
  predecessor_output: unknown;
}

/** TitleBar notification from persona message delivery (notifications.rs TitlebarNotificationPayload). */
export interface TitlebarNotificationPayload {
  personaId: string;
  personaName: string;
  useCaseId: string | null;
  eventType: string | null;
  title: string;
  body: string;
  priority: string;
}

/** Terminal-phase signal for one-shot autonomous builds (engine/build_session/events.rs BuildOneShotTerminalPayload). */
export interface BuildOneShotTerminalPayload {
  sessionId: string;
  personaId: string;
  personaName: string | null;
  /** Either `"promoted"` or `"failed"` (matches BuildPhase::as_str). */
  phase: string;
  success: boolean;
  errorMessage: string | null;
  /** Promoted builds only: which tools/capabilities the auto-fix removed to pass. Absent when none. */
  fixNote?: string;
}

// ---------------------------------------------------------------------------
// Payload type map
// ---------------------------------------------------------------------------

/** Payload shapes for each event, keyed by the event name string. */
/** Payload of the two MCP pending-request notices (guidance / approval). */
export interface McpRequestNoticePayload {
  requestId: string;
  fleetSessionId: string;
  kind: 'guidance' | 'approval';
  payload: unknown;
}

export interface EventPayloadMap {
  // Execution core
  [EventName.EXECUTION_OUTPUT]: { execution_id: string; line: string };
  [EventName.EXECUTION_STATUS]: {
    execution_id: string;
    status: string;
    error?: string;
    duration_ms?: number;
    cost_usd?: number;
  };
  [EventName.EXECUTION_EVENT]: ExecutionEventPayload;
  [EventName.EXECUTION_TRACE_SPAN]: {
    execution_id: string;
    span: TraceSpan;
    event_type: string;
  };
  [EventName.EXECUTION_TRACE]: ExecutionTrace;
  [EventName.EXECUTION_HEARTBEAT]: {
    execution_id: string;
    elapsed_ms: number;
    silence_ms: number;
  };
  [EventName.EXECUTION_FILE_CHANGE]: {
    execution_id: string;
    path: string;
    change_type: string;
  };
  [EventName.EXECUTION_PROGRESS]: ExecutionProgressPayload;
  [EventName.EXECUTION_REVIEW_REQUEST]: ExecutionReviewRequestPayload;

  // Queue
  [EventName.QUEUE_STATUS]: {
    execution_id: string;
    persona_id: string;
    action: string;
    position?: number;
    queue_depth: number;
    global_running?: number;
    global_capacity?: number;
  };

  // Auth
  [EventName.AUTH_STATE_CHANGED]: AuthStateResponse;
  [EventName.AUTH_ERROR]: { error: string };

  // Findings loop
  [EventName.HEALTH_INGEST_REQUESTED]: HealthIngestRequestedPayload;
  [EventName.SIGNAL_DISPATCH_REQUESTED]: SignalDispatchRequestedPayload;

  // Healing
  [EventName.HEALING_EVENT]: HealingEventPayload;
  [EventName.HEALING_ISSUE_UPDATED]: HealingIssueUpdatedPayload;
  [EventName.AUTO_FIX_COMPLETED]: HealingIssueUpdatedPayload;
  [EventName.AI_HEALING_STATUS]: {
    execution_id: string;
    persona_id: string;
    phase: string;
    diagnosis?: string;
    fixes_applied?: string[];
    should_retry?: boolean;
  };
  [EventName.AI_HEALING_OUTPUT]: {
    execution_id: string;
    persona_id: string;
    line: string;
  };

  // Circuit breaker
  [EventName.CIRCUIT_BREAKER_TRANSITION]: CircuitTransitionEvent;
  [EventName.CIRCUIT_BREAKER_GLOBAL_TRIPPED]: CircuitBreakerStatus;

  // Event bus
  [EventName.EVENT_BUS]: PersonaEvent;

  // Messages
  [EventName.REPORT_CREATED]: PersonaReport;
  [EventName.PERSONA_CHANNEL_MESSAGE]: { persona_id: string };

  // Design & review
  [EventName.DESIGN_STATUS]: DesignStatusPayload;
  [EventName.DESIGN_OUTPUT]: { line: string };
  [EventName.DESIGN_REVIEW_STATUS]: DesignReviewStatusPayload;
  [EventName.DESIGN_REVIEW_OUTPUT]: DesignReviewOutputPayload;
  [EventName.MANUAL_REVIEW_RESOLVED]: ManualReviewResolvedPayload;
  [EventName.REVIEW_DISPATCH_BLOCKED]: ReviewDispatchBlockedPayload;
  [EventName.REVIEW_MESSAGE_ADDED]: ReviewMessageAddedPayload;

  // Build session
  [EventName.BUILD_SESSION_EVENT]: BuildSessionEventPayload;
  [EventName.BUILD_TEST_TOOL_RESULT]: BuildTestToolResultPayload;

  // Test runner
  [EventName.TEST_RUN_STATUS]: TestRunStatusPayload;
  [EventName.N8N_TEST_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.N8N_TEST_OUTPUT]: { job_id: string; line: string };

  // N8N transform
  [EventName.N8N_TRANSFORM_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.N8N_TRANSFORM_OUTPUT]: { job_id: string; line: string };
  [EventName.N8N_TRANSFORM_SECTION]: N8nTransformSectionPayload;

  // Template generation & adoption
  [EventName.TEMPLATE_GENERATE_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.TEMPLATE_GENERATE_OUTPUT]: { job_id: string; line: string };
  [EventName.TEMPLATE_ADOPT_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.TEMPLATE_ADOPT_OUTPUT]: { job_id: string; line: string };
  [EventName.TEAM_PRESET_ADOPT_PROGRESS]: import('./bindings/TeamPresetAdoptProgress').TeamPresetAdoptProgress;

  // Knowledge base
  [EventName.KB_INGEST_PROGRESS]: KbIngestProgressPayload;
  [EventName.KB_INGEST_COMPLETE]: KbIngestProgressPayload;
  [EventName.KB_INGEST_ERROR]: { jobId: string; error: string };

  // Credential automation
  [EventName.AUTO_CRED_BROWSER_STATUS]: { session_id: string; status: string };
  [EventName.AUTO_CRED_BROWSER_PROGRESS]: {
    session_id: string;
    type: string;
    message: string;
  };
  [EventName.AUTO_CRED_OPEN_URL]: { session_id: string; url: string };

  // Credential design & negotiation (BackgroundJob pattern)
  [EventName.CREDENTIAL_DESIGN_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.CREDENTIAL_DESIGN_OUTPUT]: { job_id: string; line: string };
  [EventName.CREDENTIAL_NEGOTIATION_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.CREDENTIAL_NEGOTIATION_PROGRESS]: { job_id: string; line: string };
  [EventName.AUTOMATION_DESIGN_STATUS]: { job_id: string; status: string; error?: string };

  // Database query tools (BackgroundJob pattern)
  [EventName.NL_QUERY_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.NL_QUERY_OUTPUT]: { job_id: string; line: string };
  [EventName.QUERY_DEBUG_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.QUERY_DEBUG_OUTPUT]: { job_id: string; line: string };
  [EventName.SCHEMA_PROPOSAL_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.SCHEMA_PROPOSAL_OUTPUT]: { job_id: string; line: string };

  // Setup
  [EventName.SETUP_OUTPUT]: { install_id: string; line: string };
  [EventName.SETUP_STATUS]: { install_id: string; status: string };

  // Context gen & idea scan (BackgroundJob pattern)
  [EventName.CONTEXT_GEN_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.CONTEXT_GEN_OUTPUT]: { job_id: string; line: string };
  [EventName.CONTEXT_GEN_COMPLETE]: ContextGenCompletePayload;
  // Bus events (Live Stream), not the direct context-gen channel.
  [EventName.DEV_TOOLS_CONTEXT_SCAN_STARTED]: DevToolsContextScanStartedPayload;
  [EventName.DEV_TOOLS_CONTEXT_SCAN_COMPLETED]: DevToolsContextScanCompletedPayload;
  /**
   * The `CdcEvent` from `db/src/cdc.rs` verbatim — no bespoke payload struct
   * exists for this event on purpose. `rowid` is SQLite's, deliberately NOT
   * resolved to a domain id in Rust: that would cost a query per write and is
   * impossible on DELETE (the row is already gone), which is precisely the
   * unbind-a-goal case the planner most needs to see. Listeners refetch the
   * slice; `table` is here for anyone who wants to narrow that.
   */
  [EventName.DEV_TOOLS_SHIP_CHANGED]: {
    action: 'insert' | 'update' | 'delete';
    table: string;
    rowid: number;
  };
  /** Same `CdcEvent` payload as `DEV_TOOLS_SHIP_CHANGED`; listeners refetch. */
  [EventName.DEV_TOOLS_LIFECYCLE_CHANGED]: {
    action: 'insert' | 'update' | 'delete';
    table: string;
    rowid: number;
  };
  /**
   * A pure invalidation signal. `projectId` scopes the refetch when the emitter
   * knows it; listeners that do not recognise it refetch their own project,
   * because a council state is always derived from a read, never from this
   * payload.
   */
  [EventName.DEV_TOOLS_COUNCIL_CHANGED]: { projectId?: string | null };
  [EventName.SIGNAL_RAISED]: {
    idea_id: string;
    origin: string;
    dedup_key: string | null;
    title: string;
    project_id: string | null;
    context_id: string | null;
    use_case_id: string | null;
    impact: number | null;
    effort: number | null;
    risk: number | null;
    verify_state: string | null;
    evidence: unknown;
  };
  [EventName.SIGNAL_VERIFIED]: {
    idea_id: string;
    origin: string;
    dedup_key: string | null;
    title: string;
    project_id: string | null;
    context_id: string | null;
    use_case_id: string | null;
    impact: number | null;
    effort: number | null;
    risk: number | null;
    verify_state: string | null;
    evidence: unknown;
  };
  [EventName.IDEA_SCAN_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.IDEA_SCAN_OUTPUT]: { job_id: string; line: string };
  [EventName.IDEA_SCAN_COMPLETE]: IdeaScanCompletePayload;
  // KPI proposal scan (BackgroundJob pattern)
  [EventName.KPI_SCAN_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.KPI_SCAN_OUTPUT]: { job_id: string; line: string };
  [EventName.KPI_SCAN_COMPLETE]: { scan_id: string; proposals: number };
  // KPI measurement compose/propose (BackgroundJob pattern)
  [EventName.KPI_COMPOSE_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.KPI_COMPOSE_OUTPUT]: { job_id: string; line: string };
  // Use-case proposal scan (BackgroundJob pattern)
  [EventName.USE_CASE_SCAN_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.USE_CASE_SCAN_OUTPUT]: { job_id: string; line: string };
  [EventName.USE_CASE_SCAN_COMPLETE]: { scan_id: string; proposals: number };

  // Task executor (BackgroundJob pattern)
  [EventName.TASK_EXEC_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.TASK_EXEC_OUTPUT]: { job_id: string; line: string };
  [EventName.TASK_EXEC_COMPLETE]: { task_id: string; output_lines: number; context_warnings?: string[] };

  // Twin Training Studio (BackgroundJob pattern)
  [EventName.TWIN_STUDIO_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.TWIN_STUDIO_OUTPUT]: { job_id: string; line: string };
  [EventName.TWIN_STUDIO_PROGRESS]: { batch_id: string; phase: string; completed: number; total: number };
  [EventName.TWIN_STUDIO_COMPLETE]: { batch_id: string; status: string; phase: string; item_count: number };

  // Twin setup plan: refetch the snapshot (twinSetup.setupGet) on receipt
  [EventName.TWIN_SETUP_UPDATED]: SetupUpdatedEvent;

  // Twin learn-from-sample: refetch sample proposals (twinSample.sampleProposals) on receipt
  [EventName.TWIN_SAMPLE_UPDATED]: TwinSampleUpdatedEvent;

  // Obsidian Brain — Revitalize (BackgroundJob pattern)
  [EventName.OBSIDIAN_REVITALIZE_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.OBSIDIAN_REVITALIZE_OUTPUT]: { job_id: string; line: string };

  // Auto-run scheduler
  [EventName.AUTO_RUN_STATUS]: { job_id: string; status: string; error?: string };
  [EventName.AUTO_RUN_COMPLETE]: {
    run_id: string;
    completed: number;
    failed: number;
    skipped: number;
    iterations: number;
    snapshot_size: number;
    termination_reason: string;
  };

  // Recipe
  [EventName.RECIPE_EXECUTION_STATUS]: { recipe_id: string; status: string };
  [EventName.RECIPE_GENERATION_STATUS]: { recipe_id: string; status: string };
  [EventName.RECIPE_VERSIONING_STATUS]: { recipe_id: string; status: string };

  // Rotation
  [EventName.ROTATION_COMPLETED]: { credential_id: string; status: string; timestamp: string };
  [EventName.ROTATION_ANOMALY]: {
    credential_id: string;
    anomaly_type: string;
    remediation: string;
  };

  // Background monitoring
  [EventName.OVERDUE_TRIGGERS_FIRED]: { trigger_ids: string[] };
  [EventName.ZOMBIE_EXECUTIONS_DETECTED]: { zombie_ids: string[]; count: number };
  [EventName.EXECUTIONS_SILENT_DETECTED]: {
    execution_ids: string[];
    count: number;
    cutoff_secs: number;
  };
  [EventName.AUTO_ROLLBACK_TRIGGERED]: {
    personaId: string;
    personaName: string;
    fromVersion: number;
    toVersion: number;
    currentErrorRate: number;
    previousErrorRate: number;
  };
  [EventName.SUBSCRIPTION_CRASHED]: {
    name: string;
    panic_message: string;
    consecutive_panics: number;
  };

  // Relay
  [EventName.CLOUD_WEBHOOK_RELAY_STATUS]: CloudWebhookRelayStatusPayload;
  [EventName.SMEE_RELAY_STATUS]: SmeeRelayStatusPayload;

  // Context rules
  [EventName.CONTEXT_RULE_MATCH]: ContextRuleMatchPayload;

  // Clipboard watcher (ambient agent)
  [EventName.CLIPBOARD_ERROR_DETECTED]: ClipboardErrorDetectedPayload;

  // Assertion results
  [EventName.ASSERTION_RESULTS]: AssertionResultsPayload;

  // Pipeline
  [EventName.PIPELINE_STATUS]: PipelineStatusPayload;
  [EventName.PIPELINE_CYCLE_WARNING]: PipelineCycleWarningPayload;
  [EventName.PIPELINE_APPROVAL_NEEDED]: PipelineApprovalNeededPayload;

  // Team assignments (orchestration Phase A)
  [EventName.TEAM_ASSIGNMENT_PROGRESS]: {
    assignment_id: string;
    status: string;
    step_id: string | null;
  };

  // P2P
  [EventName.P2P_MANIFEST_SYNC_PROGRESS]: {
    peerId: string;
    synced: number;
    total: number;
    resourceCount: number;
    syncedAt: string;
  };
  [EventName.NETWORK_SNAPSHOT_UPDATED]: {
    status: import('@/api/network/discovery').NetworkStatusInfo;
    health: import('@/api/network/discovery').ConnectionHealth;
    discoveredPeers: import('@/api/network/discovery').DiscoveredPeer[];
    messagingMetrics: import('@/api/network/discovery').MessagingMetrics;
    connectionMetrics: import('@/api/network/discovery').ConnectionMetricsSnapshot;
    manifestSyncMetrics: import('@/api/network/discovery').ManifestSyncMetrics;
  };
  /**
   * Emitted whenever the pending-pairing set changes (a peer asked to pair, a
   * pairing was confirmed/cancelled/pruned). The payload is the WHOLE pending
   * list, identical to `list_pending_device_pairings` — so the event path and
   * the poll recovery path are the same transition for the frontend.
   */
  [EventName.DEVICE_PAIRING_REQUESTED]: import('@/api/network/devices').DevicePairingRequest[];
  [EventName.REMOTE_JOB_UPDATED]: import('@/lib/bindings/RemoteJob').RemoteJob;
  [EventName.REMOTE_SESSION_UPDATED]: import('@/lib/bindings/RemoteSessionView').RemoteSessionView;
  [EventName.REMOTE_SESSION_OUTPUT]: import('@/lib/bindings/RemoteSessionOutputChunk').RemoteSessionOutputChunk;
  [EventName.DEVICE_SNAPSHOT]: import('@/lib/bindings/MeshDeviceView').MeshDeviceView;
  [EventName.REMOTE_JOB_TURN]: import('@/lib/network/remoteJobNotice').RemoteJobTurnEvent;

  // Notification delivery
  [EventName.NOTIFICATION_DELIVERY]: {
    channelType: string;
    success: boolean;
    latencyMs: number;
    error: string | null;
    consecutiveFailures: number;
  };

  // Credential reauth (OAuth grant revoked)
  [EventName.CREDENTIAL_REAUTH_REQUIRED]: {
    credentialId: string;
    credentialName: string;
    serviceType: string;
    reason: string;
    /** Credential metadata.source (e.g. "cli") — picks the re-auth action. */
    source: string | null;
    /**
     * The provider account the credential is bound to (ledger
     * `account_email`), when known. Lets the banner name which of several
     * accounts must be reconnected.
     */
    accountEmail: string | null;
  };

  // Credential reauth resolved — the grant was restored (successful OAuth
  // reconnect or CLI recapture). Lets the re-auth banner clear the entry.
  [EventName.CREDENTIAL_REAUTH_RESOLVED]: {
    credentialId: string;
  };

  // Share link
  [EventName.SHARE_LINK_RECEIVED]: {
    url: string;
  };

  // Gallery import (deep link slug)
  [EventName.GALLERY_IMPORT_REQUESTED]: {
    slug: string;
  };

  // Referral (deep link referrer code)
  [EventName.REFERRAL_RECEIVED]: {
    code: string;
  };

  // Navigation-only deep links (personas://persona/<id>, personas://execution/<id>)
  [EventName.PERSONA_LINK_OPENED]: {
    personaId: string;
  };
  [EventName.EXECUTION_LINK_OPENED]: {
    executionId: string;
  };

  // Cloud-app pairing request — emitted with the Rust `PendingPairingView`.
  [EventName.PAIRING_REQUESTED]: PendingPairingView;

  // Engine fallback
  [EventName.ENGINE_FALLBACK]: {
    requested: string;
    actual: string;
  };

  // Persona health
  [EventName.PERSONA_HEALTH_CHANGED]: {
    persona_id: string;
  };

  // Paired-phone command applied locally (Rust RemoteCommandApplied, camelCase)
  [EventName.REMOTE_COMMAND_APPLIED]: import('./bindings/RemoteCommandApplied').RemoteCommandApplied;

  /** Same `CdcEvent` payload as `DEV_TOOLS_SHIP_CHANGED`; the open chat refetches. */
  [EventName.CHAT_CHANGED]: {
    action: 'insert' | 'update' | 'delete';
    table: string;
    rowid: number;
  };

  // SLA reliability breach (payload shape mirrors Rust SlaBreachEventPayload,
  // camelCase). Emitted on the persona-event bus, so consumers receive it inside
  // a PersonaEvent whose `payload` is the JSON-stringified form of this shape.
  [EventName.SLA_BREACH_OPENED]: import('./bindings/SlaBreachEventPayload').SlaBreachEventPayload;
  [EventName.SLA_BREACH_RECOVERED]: import('./bindings/SlaBreachEventPayload').SlaBreachEventPayload;

  // System trace
  [EventName.SYSTEM_TRACE_UPDATED]: {
    trace_id: string;
    operation_type: string;
    event_type: 'started' | 'span_update' | 'completed';
  };

  // Process activity
  [EventName.PROCESS_ACTIVITY]: {
    domain: string;
    action: 'started' | 'completed' | 'failed' | 'cancelled' | 'queued';
    run_id?: string;
    label?: string;
    /** Owning persona, when the run belongs to one (null for persona-less work). */
    persona_id?: string | null;
  };

  // Titlebar notification
  [EventName.TITLEBAR_NOTIFICATION]: TitlebarNotificationPayload;

  // One-shot build terminal phase reached
  [EventName.BUILD_ONESHOT_TERMINAL]: BuildOneShotTerminalPayload;

  // Fleet plugin events
  [EventName.FLEET_SESSION_OUTPUT]: { session_id: string; chunk: string };
  [EventName.FLEET_SESSION_STATE]: { session_id: string; state: string; reason?: string };
  [EventName.FLEET_SESSION_EXITED]: { session_id: string; exit_code: number | null };
  [EventName.FLEET_REGISTRY_CHANGED]: { kind: 'added' | 'removed' | 'updated'; session_id: string };
  // Rust: personas_core::events::QueueChangedPayload (camelCase) — see src/lib/bindings/QueueChangedPayload.ts.
  [EventName.FLEET_QUEUE_CHANGED]: { kind: 'enqueued' | 'promoted' | 'reordered' | 'cancelled' | 'cap_changed'; sessionId: string | null };
  [EventName.FLEET_RESOURCE_SAMPLE]: import('@/lib/bindings/LiveResourceSample').LiveResourceSample[];
  [EventName.FLEET_CLAUDE_RELOGIN_PROGRESS]: ReloginState;

  // Contest plugin. Rust: commands::contest::types::ContestChangedPayload (camelCase).
  [EventName.CONTEST_CHANGED]: ContestChangedPayload;

  // Companion / MCP bridges and plugin surfaces. The MCP notice shape is the
  // bridge's own `RawRequestNotice`, stated here so the registry is the one
  // authority for it; the radio and extraction payloads are generated bindings.
  [EventName.MCP_GUIDANCE_REQUEST]: McpRequestNoticePayload;
  [EventName.MCP_APPROVAL_REQUEST]: McpRequestNoticePayload;
  [EventName.ORCHESTRATION_DIGEST_CHANGED]: unknown;
  [EventName.FLEET_AUTO_DECIDED]: { sessionId: string; projectLabel: string; text: string };
  // The whole Companions status travels ON the event, so a listener never has
  // to read back. Typed as the generated DTO so a field that moves in Rust
  // breaks here rather than at the surface that draws it.
  [EventName.COMPANIONS_STATUS_CHANGED]: CompanionsStatusDto;
  // Curator's whole runtime travels ON her pulse, for the same reason the
  // companions status does: the listener never has to read back for the thing
  // that moved. `runtime` is nullable and the null arm is load-bearing - it
  // means the backend could not measure her, NOT that she is idle, and the
  // client re-reads rather than being handed a zero.
  [EventName.CURATOR_PULSE]: CuratorPulsePayload;
  // `standards_scan.rs` emits `error` (the message) on a failed or panicked
  // scan, and `count` (rules written) on a completed one.
  [EventName.STANDARDS_SCAN_STATUS]: { project_id?: string; status?: string; error?: string | null; count?: number };
  [EventName.RADIO_STATE]: RadioState;
  [EventName.KB_EXTRACTION_PROGRESS]: KbExtractionProgress;
  [EventName.COMPANION_APPROVALS]: import('@/api/companion').CreatedApproval[];
  [EventName.STANDUP_UPDATED]: import('@/lib/bindings/StandupUpdatedPayload').StandupUpdatedPayload;

  // Notepad sweeper flip. `status` is a NoteStatus token; typed as the binding
  // so a renamed variant breaks here rather than at a switch default.
  [EventName.NOTEPAD_NOTE_CHANGED]: { noteId: string; status: NoteStatus };
  // The full `dev_note_comments` row (e40), so no refetch is needed.
  [EventName.NOTEPAD_NOTE_COMMENT]: NoteComment;

  // The embedded browser's whole tab list. Rust is authoritative: nothing in
  // the tab strip is local state, every mutation is a command, and the list
  // comes back on this event.
  [EventName.BROWSER_TABS]: BrowserTab[];

  // One origin's controllability scan moved. `status` is a scan-status token
  // (`running` | `proposed` | `confirmed` | `failed`); `tier` is the grade the
  // scan settled on, `null` while it is running or when it failed.
  [EventName.BROWSER_SCAN]: { origin: string; status: string; tier: number | null };
  [EventName.DEV_SERVERS_CHANGED]: DevServerView[];
  [EventName.CHARTER_ACT_RECORDED]: CharterAct;

  // Persona event-bus signals (P1b review decisions + P2.3 incident resolved).
  // These are backend bus events consumed by persona subscriptions for
  // event-orchestrated continuation; mirrored here for Rust↔TS name parity.
  // Payload shapes match the json! emitted by the Rust publish helpers
  // (commands/design/reviews.rs::publish_review_decision and
  // commands/execution/audit_incidents.rs::publish_incident_resolved).
  [EventName.REVIEW_DECISION_APPROVED]: ReviewDecisionEventPayload;
  [EventName.REVIEW_DECISION_REJECTED]: ReviewDecisionEventPayload;
  [EventName.REVIEW_DECISION_RESOLVED]: ReviewDecisionEventPayload;
  [EventName.INCIDENT_RESOLVED]: IncidentResolvedEventPayload;
}

/** Payload for `review_decision.*` bus events (publish_review_decision). */
interface ReviewDecisionEventPayload {
  review_id: string;
  execution_id: string | null;
  persona_id: string;
  title: string;
  decision: string;
  reviewer_notes: string | null;
  context_data: string | null;
}

/** Payload for the `incident_resolved` bus event (publish_incident_resolved). */
interface IncidentResolvedEventPayload {
  incident_id: string;
  source_table: string;
  blocked_execution_id: string | null;
  persona_id: string | null;
  severity: string;
  kind: string;
  title: string;
  resolution_note: string | null;
}

// ---------------------------------------------------------------------------
// Exhaustiveness check — compile error if EventName and EventPayloadMap drift
// ---------------------------------------------------------------------------

/**
 * These two assertions produce a compile error when a developer adds a new
 * EventName constant without a matching EventPayloadMap entry (or vice-versa).
 *
 * If you see an error here, ensure every value in `EventName` has a
 * corresponding key in `EventPayloadMap` and vice-versa.
 */
type _AssertAllNamesHavePayloads =
  EventNameValue extends keyof EventPayloadMap ? true : { error: 'EventName has values missing from EventPayloadMap'; missing: Exclude<EventNameValue, keyof EventPayloadMap> };
type _AssertNoExtraPayloads =
  keyof EventPayloadMap extends EventNameValue ? true : { error: 'EventPayloadMap has keys missing from EventName'; extra: Exclude<keyof EventPayloadMap, EventNameValue> };

// These resolve to `true` when the two are in sync; if not, the assignment
// fails with a descriptive error type showing which keys are missing.
const _exhaustiveCheck1: _AssertAllNamesHavePayloads = true as const;
const _exhaustiveCheck2: _AssertNoExtraPayloads = true as const;
void _exhaustiveCheck1; void _exhaustiveCheck2;

// ---------------------------------------------------------------------------
// Typed helpers
// ---------------------------------------------------------------------------

/**
 * Type-safe wrapper around Tauri's `listen()`.
 *
 * ```ts
 * const unlisten = await typedListen(EventName.EXECUTION_OUTPUT, (payload) => {
 *   // payload is typed as { execution_id: string; line: string }
 *   console.log(payload.line);
 * });
 * ```
 */
export function typedListen<K extends keyof EventPayloadMap>(
  event: K,
  handler: (payload: EventPayloadMap[K], raw: Event<EventPayloadMap[K]>) => void,
): Promise<UnlistenFn> {
  return listen<EventPayloadMap[K]>(event, (e) => {
    handler(e.payload, e);
  });
}

/**
 * Type-safe wrapper around Tauri's `emit()`.
 */
export function typedEmit<K extends keyof EventPayloadMap>(
  event: K,
  payload: EventPayloadMap[K],
): Promise<void> {
  return emit(event, payload);
}
