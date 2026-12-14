/**
 * "Mark read" on an attention nudge keeps the decision up when the read write fails.
 *
 * The option used to swallow a failed `markReportRead` into silentCatch and then
 * engage the nudge, so the orb cleared the decision as resolved while the message
 * stayed unread. Its sibling `dismiss` already rethrows; this pins the same.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

import type { ProactiveMessage } from '@/api/companion';

const proactive: ProactiveMessage[] = [];
const engageSpy = vi.fn(async () => undefined);
const markReadSpy = vi.fn(async () => {
  throw new Error('database is locked');
});

vi.mock('@/api/companion', async (orig) => ({
  ...(await orig<typeof import('@/api/companion')>()),
  companionListProactiveMessages: vi.fn(async () => proactive),
  companionDismissProactive: vi.fn(async () => undefined),
  companionEngageProactive: (...args: unknown[]) => engageSpy(...(args as [])),
  companionRecordUxSignal: vi.fn(),
}));
vi.mock('@/api/overview/reports', () => ({
  markReportRead: (...args: unknown[]) => markReadSpy(...(args as [])),
}));
vi.mock('@/api/fleet/claudeAccounts', () => ({
  listClaudeAccounts: vi.fn(async () => ({ accounts: [] })),
  reloginClaudeAccount: vi.fn(),
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock('@/lib/eventRegistry', async (orig) => ({
  ...(await orig<typeof import('@/lib/eventRegistry')>()),
  typedListen: vi.fn(async () => () => undefined),
}));

import { useAthenaStore } from '../../athenaStore';
import { resetDecisionDeferrals } from '../decisionDeferral';
import { runDecisionOption } from '../resolveDecision';
import { buildDecisionQueueForTest } from '../useDecisionQueue';

beforeEach(() => {
  resetDecisionDeferrals();
  useAthenaStore.getState().clearPendingDecision();
  engageSpy.mockClear();
  markReadSpy.mockClear();
  proactive.length = 0;
  proactive.push({
    id: 'm-1',
    triggerKind: 'message_attention',
    triggerRef: 'msg-1',
    message: 'read this',
    status: 'delivered',
    createdAt: '2026-10-18T10:00:00Z',
    deliveredAt: null,
    resolvedAt: null,
  } as ProactiveMessage);
});

describe('mark_read on an attention nudge', () => {
  it('rejects and does not engage when markReportRead fails', async () => {
    const queue = await buildDecisionQueueForTest({ items: [], decide: vi.fn() });
    const d = queue.find((q) => q.id === 'message:m-1')!;
    const option = d.options.find((o) => o.key === 'mark_read')!;

    await expect(option.run()).rejects.toThrow('database is locked');
    expect(markReadSpy).toHaveBeenCalledWith('msg-1');
    expect(engageSpy).not.toHaveBeenCalled();
  });

  it('keeps the decision on the orb with its error', async () => {
    const queue = await buildDecisionQueueForTest({ items: [], decide: vi.fn() });
    const d = queue.find((q) => q.id === 'message:m-1')!;
    useAthenaStore.getState().setPendingDecision(d);
    await runDecisionOption(d.options.find((o) => o.key === 'mark_read')!);

    const s = useAthenaStore.getState();
    expect(s.pendingDecision?.id).toBe('message:m-1');
    expect(s.decisionError).toBe('run-failed');
    expect(engageSpy).not.toHaveBeenCalled();
  });
});
