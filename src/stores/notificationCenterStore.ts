import { create } from 'zustand';
import { silentCatch } from '@/lib/silentCatch';


// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

export type ProcessType =
  | 'n8n-transform'
  | 'template-adopt'
  | 'rebuild'
  | 'template-test'
  | 'context-scan'
  | 'idea-scan'
  | 'execution'
  | 'matrix-build'
  | 'lab-run'
  | 'connector-test'
  | 'creative-session'
  | 'feedback-chat'
  | 'team-assignment-failed'
  | 'team-assignment-completed'
  | 'team-assignment-unmatched';

export type PipelineNotificationStatus = 'success' | 'failed' | 'canceled' | 'warning';

export interface PipelineNotification {
  id: string;
  pipelineId: number;
  projectId: number | null;
  status: PipelineNotificationStatus;
  ref: string;
  webUrl: string;
  timestamp: number;
  read: boolean;
  /** Optional persistent title — used by process notifications. */
  title?: string;
  /** Optional persistent message body — used by process notifications. */
  message?: string;
  /** Optional chat session id — used by feedback-chat notifications to restore
   *  the specific background session when the user clicks the redirect. */
  chatSessionId?: string;
  /** Optional persona id — used by feedback-chat notifications to select the
   *  correct persona before restoring the chat session. */
  personaId?: string;
  /** Optional execution id — used by execution-type notifications so the
   *  redirect can open the matching ExecutionDetailModal on Overview ›
   *  Activity instead of dumping the user on the Personas list. */
  executionId?: string;
  /** Optional report id - used by feedback-chat notifications so the redirect
   *  opens the report that asked, whose feedback section shows the reply. */
  reportId?: string;
}

// ---------------------------------------------------------------------------
// localStorage persistence
// ---------------------------------------------------------------------------

const STORAGE_KEY = 'pipeline_notification_history';
const MAX_NOTIFICATIONS = 50;
/** How long a read notification stays before it is pruned (mirrored in NotificationCenter). */
export const READ_RETENTION_MS = 7 * 24 * 60 * 60 * 1000;

function loadNotifications(): PipelineNotification[] {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    // Read notifications expire after 7 days; unread ones persist until acted on.
    const cutoff = Date.now() - READ_RETENTION_MS;
    const fresh = (parsed as PipelineNotification[]).filter((n) => !n.read || n.timestamp >= cutoff);
    return fresh.length > MAX_NOTIFICATIONS ? fresh.slice(0, MAX_NOTIFICATIONS) : fresh;
  } catch {
    return [];
  }
}

function saveNotifications(items: PipelineNotification[]): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(items.slice(0, MAX_NOTIFICATIONS)));
  } catch (err) { silentCatch("stores/notificationCenterStore:catch1")(err); }
}

/** Single derivation point for the unread badge count — never recompute this inline. */
function countUnread(items: PipelineNotification[]): number {
  return items.filter((n) => !n.read).length;
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

interface NotificationCenterStore {
  notifications: PipelineNotification[];
  unreadCount: number;

  addNotification: (n: Omit<PipelineNotification, 'id' | 'timestamp' | 'read'>) => void;
  addProcessNotification: (n: {
    processType: ProcessType;
    personaId?: string | null;
    personaName?: string | null;
    status: string;
    title?: string;
    summary: string;
    redirectSection: string;
    redirectTab: string | null;
    /** When present, clicking the redirect will restore this specific chat session */
    chatSessionId?: string;
    /** When present, clicking the redirect will open this specific execution's
     *  detail modal on Overview › Activity. */
    executionId?: string;
    /** When present, clicking the redirect opens this report's detail on
     *  Overview › Reports (the feedback-chat reply lives there). */
    reportId?: string;
  }) => void;
  markRead: (id: string) => void;
  markAllRead: () => void;
  dismiss: (id: string) => void;
  clearAll: () => void;
}

let nextId = 0;

export const useNotificationCenterStore = create<NotificationCenterStore>((set, get) => {
  const initial = loadNotifications();

  // Persist to localStorage AND update store state in one place, so unreadCount
  // can never drift from `notifications` (both are derived from `countUnread`).
  const commit = (updated: PipelineNotification[]) => {
    saveNotifications(updated);
    set({ notifications: updated, unreadCount: countUnread(updated) });
  };

  return {
    notifications: initial,
    unreadCount: countUnread(initial),

    addNotification: (n) => {
      const notification: PipelineNotification = {
        ...n,
        id: `pn-${++nextId}-${Date.now()}`,
        timestamp: Date.now(),
        read: false,
      };
      const updated = [notification, ...get().notifications].slice(0, MAX_NOTIFICATIONS);
      commit(updated);
    },

    addProcessNotification: (n) => {
      let normalizedStatus: PipelineNotificationStatus = 'success';
      if (n.status === 'failed' || n.status === 'error') normalizedStatus = 'failed';
      else if (n.status === 'canceled' || n.status === 'cancelled') normalizedStatus = 'canceled';
      else if (n.status === 'warning' || n.status === 'completed_with_warning') normalizedStatus = 'warning';

      const notification: PipelineNotification = {
        id: `proc-${++nextId}-${Date.now()}`,
        pipelineId: 0,
        projectId: null,
        status: normalizedStatus,
        ref: n.processType,
        webUrl: n.redirectSection + (n.redirectTab ? `#${n.redirectTab}` : ''),
        timestamp: Date.now(),
        read: false,
        title: n.title,
        message: n.summary,
        ...(n.chatSessionId ? { chatSessionId: n.chatSessionId } : {}),
        ...(n.personaId ? { personaId: n.personaId } : {}),
        ...(n.executionId ? { executionId: n.executionId } : {}),
        ...(n.reportId ? { reportId: n.reportId } : {}),
      };
      const updated = [notification, ...get().notifications].slice(0, MAX_NOTIFICATIONS);
      commit(updated);
    },

    markRead: (id) => {
      const updated = get().notifications.map((n) =>
        n.id === id ? { ...n, read: true } : n,
      );
      commit(updated);
    },

    markAllRead: () => {
      const updated = get().notifications.map((n) => ({ ...n, read: true }));
      commit(updated);
    },

    dismiss: (id) => {
      const updated = get().notifications.filter((n) => n.id !== id);
      commit(updated);
    },

    clearAll: () => {
      commit([]);
    },
  };
});
