import { useEffect, useState } from 'react';
import { useAgentStore } from '@/stores/agentStore';
import { silentCatch } from '@/lib/silentCatch';
import type { BackgroundChatState } from '@/stores/slices/agents/backgroundChatSlice';
import { feedbackSessionFor, readFeedbackReply } from './feedbackReply';

/** What the report's feedback section shows about the reply to its feedback. */
export type FeedbackReplyView =
  | { kind: 'none' }
  | { kind: 'running' }
  | { kind: 'replied'; text: string }
  | { kind: 'failed'; terminalStatus?: string; errorMessage?: string }
  /** A session is linked but no reply row has landed (the run may still be
   *  going after a restart, or it ended without one). */
  | { kind: 'awaiting' };

/** The newest background feedback chat this session started for `reportId`. */
function latestSlot(chats: Record<string, BackgroundChatState>, reportId: string): BackgroundChatState | undefined {
  let best: BackgroundChatState | undefined;
  for (const slot of Object.values(chats)) {
    if (slot.sourceMessageId !== reportId) continue;
    if (!best || slot.startedAt > best.startedAt) best = slot;
  }
  return best;
}

/**
 * The reply to "improve with feedback" on one report. While this session
 * tracks the turn, the live slot answers (running, failed, or the streamed
 * reply); otherwise the reply is read from the linked session's
 * `chat_messages` rows, so it is still there after a restart.
 */
export function useFeedbackReply(reportId: string): FeedbackReplyView {
  const live = useAgentStore((s) => latestSlot(s.backgroundChats, reportId));
  const [stored, setStored] = useState<{ reportId: string; linked: boolean; reply: string | null } | null>(null);
  const liveStatus = live?.status;
  // A chat row landed somewhere (`chat-changed`): the reply row is written by
  // the Rust completion hook after the run's terminal status, so re-read.
  const rowsVersion = useAgentStore((s) => s.chatRowsVersion);

  useEffect(() => {
    const link = feedbackSessionFor(reportId);
    if (!link) {
      setStored({ reportId, linked: false, reply: null });
      return;
    }
    let cancelled = false;
    readFeedbackReply(link)
      .then((reply) => { if (!cancelled) setStored({ reportId, linked: true, reply }); })
      .catch((err) => {
        silentCatch('useFeedbackReply:readFeedbackReply')(err);
        if (!cancelled) setStored({ reportId, linked: true, reply: null });
      });
    return () => { cancelled = true; };
    // Re-read when the live turn changes state or a chat row lands.
  }, [reportId, liveStatus, rowsVersion]);

  const persisted = stored && stored.reportId === reportId ? stored : null;

  if (live && (live.status === 'starting' || live.status === 'running')) return { kind: 'running' };
  if (live && live.status === 'failed') {
    return { kind: 'failed', terminalStatus: live.terminalStatus, errorMessage: live.errorMessage };
  }
  const text = persisted?.reply ?? live?.assistantReply;
  if (text) return { kind: 'replied', text };
  if (persisted?.linked) return { kind: 'awaiting' };
  return { kind: 'none' };
}
