/**
 * Where "improve with feedback" keeps its answer: on the report that asked.
 *
 * The feedback turn runs in Rust (`start_chat_turn`), which writes the reply as
 * a `chat_messages` row of the turn's session when the run ends. The persona
 * chat tab that used to show that session is gone, so the report's feedback
 * section reads the row itself. Two halves make that survive a restart:
 *
 * - the report -> session link, remembered here when the turn starts (the
 *   session id must keep the `bgchat-<ms>-<hex>` shape cloud sync accepts, so
 *   the report id cannot ride inside it);
 * - the reply, read back from `chat_messages` by that session, never from the
 *   background slice's memory.
 *
 * Every notification and activity row for a feedback chat opens the report
 * through `openFeedbackReport`.
 */
import { getChatMessages } from '@/api/agents/chat';
import { safeLocalGet, safeLocalSet, jsonOr } from '@/lib/safeLocalStorage';
import { openReportInReports } from './openReportInReports';
import { useOverviewStore } from '@/stores/overviewStore';
import { useSystemStore } from '@/stores/systemStore';

const LINKS_KEY = 'report_feedback_sessions';
/** Newest links kept; an older report simply shows no reply section. */
const MAX_LINKS = 100;

export interface FeedbackSessionLink {
  personaId: string;
  sessionId: string;
  at: number;
}

type LinkMap = Record<string, FeedbackSessionLink>;

function isLink(v: unknown): v is FeedbackSessionLink {
  if (!v || typeof v !== 'object') return false;
  const o = v as Record<string, unknown>;
  return typeof o.personaId === 'string' && typeof o.sessionId === 'string' && typeof o.at === 'number';
}

function readLinks(): LinkMap {
  // Coerced field by field: the blob may come from an older build.
  const raw = jsonOr<unknown>(safeLocalGet(LINKS_KEY, 'feedbackReply:read'), {});
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return {};
  const out: LinkMap = {};
  for (const [reportId, link] of Object.entries(raw as Record<string, unknown>)) {
    if (isLink(link)) out[reportId] = link;
  }
  return out;
}

/** Remember which chat session answered feedback on `reportId`. */
export function rememberFeedbackSession(reportId: string, personaId: string, sessionId: string): void {
  const links = readLinks();
  links[reportId] = { personaId, sessionId, at: Date.now() };
  const kept = Object.entries(links)
    .sort((a, b) => b[1].at - a[1].at)
    .slice(0, MAX_LINKS);
  safeLocalSet(LINKS_KEY, JSON.stringify(Object.fromEntries(kept)), 'feedbackReply:write');
}

/** The session that answered feedback on `reportId`, if this device started one. */
export function feedbackSessionFor(reportId: string): FeedbackSessionLink | null {
  return readLinks()[reportId] ?? null;
}

/** The newest assistant row of the session, or null while none has landed. */
export async function readFeedbackReply(link: FeedbackSessionLink): Promise<string | null> {
  const rows = await getChatMessages(link.personaId, link.sessionId);
  for (let i = rows.length - 1; i >= 0; i--) {
    const row = rows[i]!;
    if (row.role === 'assistant' && row.content.trim()) return row.content;
  }
  return null;
}

/**
 * Open the report a feedback chat answered. Without a report id (a notification
 * written by an older build) land on the Reports list rather than nowhere.
 */
export function openFeedbackReport(reportId: string | null | undefined): void {
  if (reportId) {
    openReportInReports(reportId);
    return;
  }
  useOverviewStore.getState().setOverviewTab('messages');
  useSystemStore.getState().setSidebarSection('overview');
}
