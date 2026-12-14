import { describe, expect, it, vi, beforeEach } from 'vitest';
import { act, renderHook } from '@testing-library/react';

/**
 * THE RAIL'S VERBS SAY WHEN THEY FAIL.
 *
 * Advance had a `finally` and no `catch`; Approve and Dismiss had no `try` at
 * all. All three are fired as `void d.verb(id)`, so a refused IPC escaped as an
 * unhandled rejection (recorded as a crash, never shown) and the rail simply
 * did not change. Approve and Dismiss also had no in-flight guard, so a double
 * click posted twice and the second press was the refusal.
 */

const api = vi.hoisted(() => ({
  getTeamDeliberation: vi.fn(),
  listDeliberationAgenda: vi.fn(),
  listDeliberationTurns: vi.fn(),
  listDeliberationTracks: vi.fn(),
  listTeamDeliberations: vi.fn(),
  advanceTeamDeliberation: vi.fn(),
  approveDeliberationProposal: vi.fn(),
  dismissDeliberationProposal: vi.fn(),
}));
vi.mock('@/api/pipeline/teamDeliberations', () => ({
  ...api,
  approveDeliberationAction: vi.fn(),
  createTeamDeliberation: vi.fn(),
  mergeDeliberationTracks: vi.fn(),
  pollDeliberationAction: vi.fn(),
  resolveDeliberationEscalation: vi.fn(),
  skipDeliberationAction: vi.fn(),
  splitTeamDeliberation: vi.fn(),
}));

const toasted = vi.hoisted(() => vi.fn());
vi.mock('@/lib/silentCatch', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/silentCatch')>()),
  toastCatch: (context: string) => (e: unknown) => toasted(context, e),
}));

import { useTeamDeliberations } from '../useTeamDeliberations';

const REFUSED = { error: 'This proposal was already approved or is no longer pending', kind: 'Validation' };

beforeEach(() => {
  for (const f of Object.values(api)) f.mockReset();
  toasted.mockReset();
  api.listTeamDeliberations.mockResolvedValue([]);
  api.getTeamDeliberation.mockResolvedValue({ id: 'd1', status: 'resolved' });
  api.listDeliberationAgenda.mockResolvedValue([]);
  api.listDeliberationTurns.mockResolvedValue([]);
  api.listDeliberationTracks.mockResolvedValue([]);
});

async function mount() {
  const hook = renderHook(() => useTeamDeliberations('t1'));
  await act(async () => {});
  return hook;
}

describe('useTeamDeliberations verbs on failure', () => {
  it('advance: a refused advance toasts and nothing escapes', async () => {
    api.advanceTeamDeliberation.mockRejectedValue(new Error('stalled'));
    const { result } = await mount();
    await act(async () => {
      await expect(result.current.advance('d1')).resolves.toBeUndefined();
    });
    expect(toasted).toHaveBeenCalledWith('useTeamDeliberations.advance', expect.anything());
    expect(result.current.advancing).toBe(false);
  });

  it('approve: a refused approve toasts and nothing escapes', async () => {
    api.approveDeliberationProposal.mockRejectedValue(REFUSED);
    const { result } = await mount();
    await act(async () => {
      await expect(result.current.approve('d1')).resolves.toBeUndefined();
    });
    expect(toasted).toHaveBeenCalledWith('useTeamDeliberations.approve', REFUSED);
  });

  it('dismiss: a refused dismiss toasts and nothing escapes', async () => {
    api.dismissDeliberationProposal.mockRejectedValue(REFUSED);
    const { result } = await mount();
    await act(async () => {
      await expect(result.current.dismiss('d1')).resolves.toBeUndefined();
    });
    expect(toasted).toHaveBeenCalledWith('useTeamDeliberations.dismiss', REFUSED);
  });

  it('approve and dismiss cannot fire twice while one is in flight', async () => {
    let finish!: () => void;
    api.approveDeliberationProposal.mockReturnValue(new Promise<void>((r) => { finish = r; }));
    api.dismissDeliberationProposal.mockResolvedValue(undefined);
    const { result } = await mount();

    let first!: Promise<void>;
    await act(async () => {
      first = result.current.approve('d1');
      void result.current.approve('d1');
      void result.current.dismiss('d1');
    });
    expect(result.current.proposalBusy).toBe(true);
    expect(api.approveDeliberationProposal).toHaveBeenCalledTimes(1);
    expect(api.dismissDeliberationProposal).not.toHaveBeenCalled();

    await act(async () => {
      finish();
      await first;
    });
    expect(result.current.proposalBusy).toBe(false);
    // Free again once the first one settled.
    await act(async () => {
      await result.current.dismiss('d1');
    });
    expect(api.dismissDeliberationProposal).toHaveBeenCalledTimes(1);
  });
});
