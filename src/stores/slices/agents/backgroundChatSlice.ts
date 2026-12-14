/**
 * Background chat slice — the "improve with feedback" flow on a report: the
 * user submits feedback, a new advisory chat session is started against the
 * report's persona, and the execution runs in the background with
 * live-tracking in the Monitor's activity rows. Each feedback chat is keyed by
 * a feedbackId and lives in its own state slot.
 *
 * The reply is shown inline on the report that asked (`useFeedbackReply`):
 * the slot answers while this session tracks the turn, and the session's
 * `chat_messages` rows answer after a restart. The persona chat tab and its
 * foreground chat slice, which this slice used to hand the session to, are
 * retired.
 *
 * The turn itself is the desktop's ONE chat turn (`start_chat_turn` ->
 * `chat_turn::start` in Rust, the same path as the foreground chat and a
 * paired phone's `chat_send`): it inserts the user row, saves the session
 * context (named after the report through `title`), builds the advisory input,
 * starts the run and writes the assistant row when the run completes - also
 * when this webview has reloaded or the app restarted in between. This slice
 * only drives the display: the slot's status, the reply preview, the
 * activity row and the notifications.
 */
import type { StateCreator } from "zustand";
import type { AgentStore } from "../../storeTypes";
import { reportError } from "../../storeTypes";
import { startChatTurn } from "@/api/agents/chat";
import { sendAppNotification } from "@/api/system/system";
import { useNotificationCenterStore } from "@/stores/notificationCenterStore";
import { createLogger } from "@/lib/log";
import { silentCatch } from '@/lib/silentCatch';


const logger = createLogger("background-chat");

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

export type BackgroundChatStatus =
  | "starting"
  | "running"
  | "completed"
  | "failed";

export interface BackgroundChatState {
  feedbackId: string;
  personaId: string;
  personaName?: string;
  sessionId: string;
  executionId?: string;
  sourceMessageId: string;
  instructionPreview: string;
  status: BackgroundChatStatus;
  startedAt: number;
  completedAt?: number;
  assistantReplyPreview?: string;
  /** The whole reply as streamed, so the report that asked can show it the
   *  moment the run ends - before the Rust completion hook's row lands. */
  assistantReply?: string;
  /** The run's terminal status when it ended without a reply. */
  terminalStatus?: string;
  errorMessage?: string;
}

/**
 * Where a feedback chat's activity row and notifications lead: the report that
 * asked, on Overview > Reports, whose feedback section shows the reply inline.
 * The persona editor's chat tab these used to name no longer exists.
 */
export const FEEDBACK_CHAT_DESTINATION = { section: "overview", tab: "messages" } as const;

export interface StartFeedbackChatOpts {
  personaId: string;
  personaName?: string;
  sourceMessageId: string;
  instruction: string;
  title: string;
}

export interface BackgroundChatSlice {
  backgroundChats: Record<string, BackgroundChatState>;
  /** Bumped whenever a `chat_messages` row lands (the `chat-changed` push), so
   *  a report waiting on its feedback reply re-reads it: the Rust completion
   *  hook writes the reply row after the run's terminal status. */
  chatRowsVersion: number;

  startFeedbackChat: (opts: StartFeedbackChatOpts) => Promise<string>;
  /**
   * Called by `eventBridge` on every `chat-changed` push. The name is the
   * retired persona chat's (it re-read the open thread); it now only bumps
   * `chatRowsVersion`. Renaming it is an eventBridge edit.
   */
  refreshActiveChat: () => Promise<void>;
}

// ---------------------------------------------------------------------------
// Active listener cleanup tracking (per feedbackId)
// ---------------------------------------------------------------------------

const activeCleanups: Map<string, () => void> = new Map();

function registerCleanup(feedbackId: string, cleanup: () => void) {
  activeCleanups.get(feedbackId)?.();
  activeCleanups.set(feedbackId, cleanup);
}

function releaseCleanup(feedbackId: string) {
  const fn = activeCleanups.get(feedbackId);
  if (fn) {
    fn();
    activeCleanups.delete(feedbackId);
  }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function newFeedbackId(): string {
  return `fb-${Date.now()}-${crypto.randomUUID().slice(0, 8)}`;
}

function newSessionId(): string {
  return `bgchat-${Date.now()}-${crypto.randomUUID().slice(0, 8)}`;
}

/** Short preview for UI — first ~120 chars of the instruction, single line. */
function shortPreview(text: string, max = 120): string {
  const clean = text.replace(/\s+/g, " ").trim();
  return clean.length > max ? clean.slice(0, max - 1) + "\u2026" : clean;
}

/** First meaningful line of an assistant response, for notification bodies. */
function firstLine(text: string, max = 160): string {
  const trimmed = text.trim();
  const nl = trimmed.indexOf("\n");
  const line = nl > 0 ? trimmed.slice(0, nl) : trimmed;
  return line.length > max ? line.slice(0, max - 1) + "\u2026" : line;
}

/**
 * OS notifications fire only when the app window is not focused. The
 * in-app TitleBar bell entry always fires — that's the persistent record
 * the user can come back to.
 */
async function sendOsNotificationIfNotFocused(title: string, body: string): Promise<void> {
  try {
    const { IS_DESKTOP } = await import("@/lib/utils/platform/platform");
    if (!IS_DESKTOP) return;
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    const win = getCurrentWindow();
    const focused = await win.isFocused().catch((err) => {
      silentCatch("stores/slices/agents/backgroundChatSlice:catch6")(err);
      return true;
    });
    if (focused) return;
    await sendAppNotification(title, body).catch(silentCatch("stores/slices/agents/backgroundChatSlice:catch7"));
  } catch (err) { silentCatch("stores/slices/agents/backgroundChatSlice:catch1")(err); }
}

// ---------------------------------------------------------------------------
// Slice
// ---------------------------------------------------------------------------

export const createBackgroundChatSlice: StateCreator<
  AgentStore,
  [],
  [],
  BackgroundChatSlice
> = (set, get) => ({
  backgroundChats: {},
  chatRowsVersion: 0,

  startFeedbackChat: async ({ personaId, personaName, sourceMessageId, instruction, title }) => {
    const feedbackId = newFeedbackId();
    const sessionId = newSessionId();
    const startedAt = Date.now();

    // Seed the slice state
    set((s) => ({
      backgroundChats: {
        ...s.backgroundChats,
        [feedbackId]: {
          feedbackId,
          personaId,
          personaName,
          sessionId,
          sourceMessageId,
          instructionPreview: shortPreview(instruction),
          status: "starting" as BackgroundChatStatus,
          startedAt,
        },
      },
    }));

    // Register a process-activity row so the user sees progress in the drawer.
    // ProcessActivitySlice lives on overviewStore, not agentStore.
    try {
      const { useOverviewStore } = await import("@/stores/overviewStore");
      useOverviewStore.getState().processStarted(
        "feedback-chat",
        feedbackId,
        title,
        { ...FEEDBACK_CHAT_DESTINATION },
      );
    } catch (err) { silentCatch("stores/slices/agents/backgroundChatSlice:catch2")(err); }

    try {
      // The whole turn, in Rust: the user row, the session context in
      // advisory mode and named after the report, the `_advisory` first-turn
      // input, the run, and the assistant row when it completes (which the
      // report reads back through `feedbackReply.ts`).
      const turn = await startChatTurn({
        personaId,
        sessionId,
        message: instruction,
        chatMode: "advisory",
        title,
      });
      const executionId = turn.executionId;
      if (!executionId) {
        throw new Error("start_chat_turn did not return an execution id");
      }

      set((s) => {
        const cur = s.backgroundChats[feedbackId];
        if (!cur) return s;
        return {
          backgroundChats: {
            ...s.backgroundChats,
            [feedbackId]: { ...cur, status: "running", executionId },
          },
        };
      });

      // 5. Install isolated per-execution listeners writing into this
      //    background slot, NOT the global execution state.
      setupBackgroundExecListeners(feedbackId, personaId, sessionId, executionId, set, get);

      return feedbackId;
    } catch (err) {
      logger.error("Failed to start feedback chat", { feedbackId, error: err });
      set((s) => {
        const cur = s.backgroundChats[feedbackId];
        if (!cur) return s;
        return {
          backgroundChats: {
            ...s.backgroundChats,
            [feedbackId]: {
              ...cur,
              status: "failed",
              completedAt: Date.now(),
              errorMessage: err instanceof Error ? err.message : "Failed to start feedback chat",
            },
          },
        };
      });

      try {
        const { useOverviewStore } = await import("@/stores/overviewStore");
        useOverviewStore.getState().processEnded("feedback-chat", "failed", feedbackId);
      } catch (err) { silentCatch("stores/slices/agents/backgroundChatSlice:catch3")(err); }

      reportError(err, "Failed to start feedback chat", set);
      return feedbackId;
    }
  },

  refreshActiveChat: async () => {
    set((s) => ({ chatRowsVersion: s.chatRowsVersion + 1 }));
  },
});

// ---------------------------------------------------------------------------
// Per-execution event listeners (isolated from the global execution state)
// ---------------------------------------------------------------------------

type SetFn = (partial: Partial<AgentStore> | ((s: AgentStore) => Partial<AgentStore>)) => void;
type GetFn = () => AgentStore;

/**
 * Installs listeners that accumulate output for a background chat execution
 * and finalize it when the execution reaches a terminal state. Does NOT touch
 * the global execution state (executionOutput, activeExecutionId, etc.).
 */
function setupBackgroundExecListeners(
  feedbackId: string,
  personaId: string,
  sessionId: string,
  executionId: string,
  set: SetFn,
  get: GetFn,
) {
  let unlistenOutput: (() => void) | null = null;
  let unlistenStatus: (() => void) | null = null;
  let finalized = false;
  const outputLines: string[] = [];

  const cleanup = () => {
    unlistenOutput?.();
    unlistenStatus?.();
    unlistenOutput = null;
    unlistenStatus = null;
  };

  registerCleanup(feedbackId, cleanup);

  (async () => {
   try {
    const { listen } = await import("@tauri-apps/api/event");
    const { EventName } = await import("@/lib/eventRegistry");
    const { isTerminalState, parseExecutionState } = await import("@/lib/execution/executionState");
    const { classifyLine } = await import("@/lib/utils/terminalColors");

    unlistenOutput = await listen<{ execution_id: string; line: string }>(
      EventName.EXECUTION_OUTPUT,
      (event) => {
        if (event.payload.execution_id !== executionId || finalized) return;
        outputLines.push(event.payload.line);
      },
    );

    unlistenStatus = await listen<{ execution_id: string; status: string }>(
      EventName.EXECUTION_STATUS,
      async (event) => {
        if (event.payload.execution_id !== executionId || finalized) return;
        if (!isTerminalState(event.payload.status)) return;
        finalized = true;

        const textLines = outputLines.filter((l) => classifyLine(l) === "text");
        const fullResponse = textLines.join("\n").trim();
        const terminalStatus = event.payload.status;
        const succeeded = parseExecutionState(terminalStatus) === "completed" && fullResponse.length > 0;

        // The reply row is not written here: the Rust turn's completion
        // hook writes it from the execution's output (and a restart
        // re-arms that hook), so neither a reload of this webview nor a
        // restart loses it. The streamed lines only feed the preview and
        // the notification.

        // Update slice state
        set((s) => {
          const cur = s.backgroundChats[feedbackId];
          if (!cur) return s;
          return {
            backgroundChats: {
              ...s.backgroundChats,
              [feedbackId]: {
                ...cur,
                status: succeeded ? "completed" : "failed",
                completedAt: Date.now(),
                assistantReplyPreview: succeeded ? firstLine(fullResponse) : undefined,
                assistantReply: succeeded ? fullResponse : undefined,
                terminalStatus: succeeded ? undefined : terminalStatus,
                errorMessage: succeeded ? undefined : `Execution ended: ${terminalStatus}`,
              },
            },
          };
        });

        // Update the process-activity row.
        try {
          const { useOverviewStore } = await import("@/stores/overviewStore");
          useOverviewStore.getState().processEnded(
            "feedback-chat",
            succeeded ? "completed" : "failed",
            feedbackId,
          );
        } catch (err) { silentCatch("stores/slices/agents/backgroundChatSlice:catch5")(err); }

        // Fire notifications — OS only if app unfocused, bell always.
        const cur = get().backgroundChats[feedbackId];
        const personaName = cur?.personaName ?? "Agent";
        // Both outcomes open the report that asked: its feedback section
        // shows the reply (or the failure) inline, read back from the
        // session's chat rows after a restart.
        const destination = {
          redirectSection: FEEDBACK_CHAT_DESTINATION.section,
          redirectTab: FEEDBACK_CHAT_DESTINATION.tab,
          reportId: cur?.sourceMessageId,
          chatSessionId: sessionId,
        };
        if (succeeded) {
          const title = `${personaName} replied to your feedback`;
          const body = firstLine(fullResponse);
          void sendOsNotificationIfNotFocused(title, body);
          useNotificationCenterStore.getState().addProcessNotification({
            processType: "feedback-chat",
            personaId,
            personaName,
            status: "success",
            title,
            summary: body,
            ...destination,
          });
        } else {
          const title = `Feedback chat failed`;
          const body = cur?.errorMessage ?? `Execution ended: ${terminalStatus}`;
          void sendOsNotificationIfNotFocused(title, body);
          useNotificationCenterStore.getState().addProcessNotification({
            processType: "feedback-chat",
            personaId,
            personaName,
            status: "failed",
            title,
            summary: body,
            ...destination,
          });
        }

        releaseCleanup(feedbackId);
      },
    );
   } catch (err) {
    // Listener-setup failure: record as failed so the chat row resolves and
    // the activeCleanups entry doesn't leak. Without this, the slice stays in
    // "starting"/"running" forever and the Map grows by one closure per call.
    logger.error("Failed to install background chat listeners", { feedbackId, executionId, error: err });
    if (!finalized) {
      finalized = true;
      set((s) => {
        const cur = s.backgroundChats[feedbackId];
        if (!cur) return s;
        return {
          backgroundChats: {
            ...s.backgroundChats,
            [feedbackId]: {
              ...cur,
              status: "failed",
              completedAt: Date.now(),
              errorMessage: err instanceof Error ? err.message : "Listener setup failed",
            },
          },
        };
      });
    }
    releaseCleanup(feedbackId);
   }
  })();
}
