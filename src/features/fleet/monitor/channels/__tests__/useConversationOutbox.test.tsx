import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, renderHook, waitFor } from '@testing-library/react';

/**
 * AN ACCEPTED PROMPT SURVIVES A PROJECT SWITCH.
 *
 * The composer clears its draft the moment Enter is pressed and promises the
 * prompt is queued. A `[teamId]` effect then emptied the whole outbox on every
 * project switch, so prompts typed behind an in-flight post, and any `failed`
 * row the operator owned, vanished with no row and no toast. Each prompt now
 * carries the team it was typed in and drains there.
 */

(globalThis as Record<string, unknown>).__IPC_TOKEN = 'test-token';

vi.mock('@/api/pipeline/assignments', () => ({
  decomposeTeamAssignmentGoal: vi.fn(),
  createTeamAssignment: vi.fn(),
  startTeamAssignment: vi.fn(),
}));
vi.mock('@/api/pipeline/teamDeliberations', () => ({
  listTeamDeliberations: () => Promise.resolve([]),
}));
vi.mock('@/lib/silentCatch', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/silentCatch')>()),
  toastCatch: () => () => {},
  silentCatch: () => () => {},
}));

const send = vi.fn();
const storeState: Record<string, unknown> = {
  channels: {},
  subscribeChannel: () => () => {},
  loadOlderChannel: vi.fn(),
  sendChannelDirective: (...a: unknown[]) => send(...a),
  markChannelSeen: vi.fn(),
  refreshChannel: vi.fn().mockResolvedValue(undefined),
};
vi.mock('@/stores/pipelineStore', () => ({
  usePipelineStore: (selector: (s: Record<string, unknown>) => unknown) => selector(storeState),
}));

async function mountHook(teamId: string) {
  const { useConversation } = await import('../useConversation');
  return renderHook(({ id }: { id: string }) => useConversation(id), { initialProps: { id: teamId } });
}

function queuedRows(rows: ReadonlyArray<{ kind: string }>) {
  return rows.filter((r) => r.kind === 'queued') as Array<{
    kind: 'queued';
    prompt: { text: string; phase: string };
  }>;
}

/** A post the test settles by hand. */
function deferred() {
  let resolve!: () => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

beforeEach(() => {
  send.mockReset();
});

describe('useConversation outbox across a project switch', () => {
  it('posts every accepted prompt to the team it was typed in, in order', async () => {
    const first = deferred();
    send.mockReturnValueOnce(first.promise).mockResolvedValue(undefined);
    const hook = await mountHook('team-a');

    act(() => {
      hook.result.current.enqueue('first', false);
    });
    await waitFor(() => expect(send).toHaveBeenCalledTimes(1));
    act(() => {
      hook.result.current.enqueue('second', false);
      hook.result.current.enqueue('third', false);
    });

    hook.rerender({ id: 'team-b' });
    // Team B's thread shows none of team A's outbox.
    expect(queuedRows(hook.result.current.rows)).toHaveLength(0);

    await act(async () => {
      first.resolve();
    });
    await waitFor(() => expect(send).toHaveBeenCalledTimes(2));
    expect(send.mock.calls).toEqual([
      ['team-a', 'first'],
      ['team-a', 'second\n\nthird'],
    ]);
    for (const call of send.mock.calls) expect(call[0]).toBe('team-a');
  });

  it('keeps a prompt that fails after the switch as a failed row on its own team', async () => {
    const first = deferred();
    send.mockReturnValueOnce(first.promise);
    const hook = await mountHook('team-a');
    act(() => {
      hook.result.current.enqueue('doomed', false);
    });
    await waitFor(() => expect(send).toHaveBeenCalledTimes(1));

    hook.rerender({ id: 'team-b' });
    await act(async () => {
      first.reject({ error: 'channel offline', kind: 'Internal' });
    });
    expect(queuedRows(hook.result.current.rows)).toHaveLength(0);

    hook.rerender({ id: 'team-a' });
    const rows = queuedRows(hook.result.current.rows);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.prompt).toMatchObject({ text: 'doomed', phase: 'failed' });
  });

  it('shows a still-queued prompt again when the operator returns to its team', async () => {
    send.mockReturnValue(new Promise<void>(() => {}));
    const hook = await mountHook('team-a');
    act(() => {
      hook.result.current.enqueue('in flight', false);
    });
    await waitFor(() => expect(send).toHaveBeenCalledTimes(1));
    act(() => {
      hook.result.current.enqueue('waiting', false);
    });

    hook.rerender({ id: 'team-b' });
    expect(queuedRows(hook.result.current.rows)).toHaveLength(0);
    hook.rerender({ id: 'team-a' });
    expect(queuedRows(hook.result.current.rows).map((r) => r.prompt.text)).toEqual(['in flight', 'waiting']);
  });
});
