import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, renderHook, screen, waitFor } from '@testing-library/react';

vi.mock('@/api/agents/chat', () => ({
  getChatMessages: vi.fn(),
}));

import { getChatMessages } from '@/api/agents/chat';
import { useAgentStore } from '@/stores/agentStore';
import { useOverviewStore } from '@/stores/overviewStore';
import { useSystemStore } from '@/stores/systemStore';
import { openFeedbackReport, rememberFeedbackSession } from '../feedbackReply';
import { useFeedbackReply } from '../useFeedbackReply';
import { ReportFeedbackReply } from '../../components/ReportFeedbackReply';
import type { BackgroundChatState } from '@/stores/slices/agents/backgroundChatSlice';

/**
 * "Improve with feedback" on a report: the reply used to be routed to the
 * persona chat tab, which no longer exists, so a paid answer was shown as a
 * responsibilities list. It now lives on the report that asked - live while
 * this session tracks the turn, and read back from the session's chat rows
 * after a restart.
 */

const getMessages = vi.mocked(getChatMessages);

function row(role: 'user' | 'assistant', content: string) {
  return { id: `${role}-1`, personaId: 'p1', sessionId: 'bgchat-1-aa', role, content, executionId: null, metadata: null, createdAt: '2026-12-08T10:00:00Z' };
}

function slot(patch: Partial<BackgroundChatState>): BackgroundChatState {
  return {
    feedbackId: 'fb1', personaId: 'p1', sessionId: 'bgchat-1-aa', sourceMessageId: 'rep-1',
    instructionPreview: 'too long', status: 'running', startedAt: 1, ...patch,
  };
}

describe('feedback reply on the report that asked', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    useAgentStore.setState({ backgroundChats: {} });
  });

  it('following the notification opens that report', () => {
    useOverviewStore.setState({ pendingReportFocus: null, overviewTab: 'home' });
    openFeedbackReport('rep-1');
    expect(useOverviewStore.getState().pendingReportFocus).toBe('rep-1');
    expect(useOverviewStore.getState().overviewTab).toBe('messages');
    expect(useSystemStore.getState().sidebarSection).toBe('overview');
  });

  it('renders the reply read back from chat_messages after a restart (no live slot)', async () => {
    rememberFeedbackSession('rep-1', 'p1', 'bgchat-1-aa');
    getMessages.mockResolvedValue([row('user', 'the feedback'), row('assistant', 'I cut the digest to five lines.')]);

    const { result } = renderHook(() => useFeedbackReply('rep-1'));
    await waitFor(() => expect(result.current).toEqual({ kind: 'replied', text: 'I cut the digest to five lines.' }));
    expect(getMessages).toHaveBeenCalledWith('p1', 'bgchat-1-aa');

    render(<ReportFeedbackReply view={result.current} />);
    expect(screen.getByTestId('report-feedback-reply').textContent).toContain('I cut the digest to five lines.');
  });

  it('shows the live reply the moment the run ends, before its row lands', async () => {
    getMessages.mockResolvedValue([]);
    rememberFeedbackSession('rep-1', 'p1', 'bgchat-1-aa');
    useAgentStore.setState({ backgroundChats: { fb1: slot({ status: 'completed', assistantReply: 'Streamed answer.' }) } });

    const { result } = renderHook(() => useFeedbackReply('rep-1'));
    await waitFor(() => expect(result.current).toEqual({ kind: 'replied', text: 'Streamed answer.' }));
  });

  it('shows a failed turn on the same surface as a failure, not as nothing', async () => {
    useAgentStore.setState({ backgroundChats: { fb1: slot({ status: 'failed', terminalStatus: 'failed' }) } });

    const { result } = renderHook(() => useFeedbackReply('rep-1'));
    await waitFor(() => expect(result.current.kind).toBe('failed'));
    render(<ReportFeedbackReply view={result.current} />);
    expect(screen.getByRole('alert')).toBeTruthy();
  });

  it('a report nobody sent feedback on shows no reply section', async () => {
    const { result } = renderHook(() => useFeedbackReply('rep-none'));
    await waitFor(() => expect(result.current).toEqual({ kind: 'none' }));
    const { container } = render(<ReportFeedbackReply view={result.current} />);
    expect(container.firstChild).toBeNull();
    expect(getMessages).not.toHaveBeenCalled();
  });
});
