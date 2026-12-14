/**
 * A Director sweep continues past one failed review and says who failed.
 *
 * The loop used to sit in `try { ... } finally` with no catch: review 2 of 9
 * rejecting ended the sweep, the button returned to idle, and nothing said that
 * seven agents were never reviewed or why.
 */
import { describe, expect, it, vi } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import { MAX_CONSECUTIVE_FAILURES, useSequentialReview } from '../useSequentialReview';

vi.mock('@/lib/silentCatch', () => ({ silentCatch: () => () => undefined }));

const targets = (...ids: string[]) => ids.map((id) => ({ personaId: id, name: `Agent ${id}` }));

describe('useSequentialReview', () => {
  it('continues past a failed review and names it in the outcome', async () => {
    const onReview = vi.fn(async (id: string) => {
      if (id === 'b') throw new Error('runner timed out');
    });
    const { result } = renderHook(() => useSequentialReview(onReview));

    let returned: unknown;
    await act(async () => {
      returned = await result.current.run(targets('a', 'b', 'c'));
    });

    expect(onReview.mock.calls.map((c) => c[0])).toEqual(['a', 'b', 'c']);
    const expected = { reviewed: 2, failed: ['Agent b'], notReached: 0 };
    expect(returned).toEqual(expected);
    expect(result.current.outcome).toEqual(expected);
    expect(result.current.running).toBe(false);
  });

  it('stops after consecutive failures and counts the agents never reached', async () => {
    expect(MAX_CONSECUTIVE_FAILURES).toBe(2);
    const onReview = vi.fn(async (id: string) => {
      if (id !== 'a') throw new Error('runner down');
    });
    const { result } = renderHook(() => useSequentialReview(onReview));

    await act(async () => {
      await result.current.run(targets('a', 'b', 'c', 'd', 'e'));
    });

    expect(onReview).toHaveBeenCalledTimes(3);
    expect(result.current.outcome).toEqual({ reviewed: 1, failed: ['Agent b', 'Agent c'], notReached: 2 });
  });

  it('never rejects, so the pressed button has nothing unhandled', async () => {
    const onReview = vi.fn(async () => {
      throw new Error('boom');
    });
    const { result } = renderHook(() => useSequentialReview(onReview));
    await act(async () => {
      await expect(result.current.run(targets('a'))).resolves.toEqual({
        reviewed: 0,
        failed: ['Agent a'],
        notReached: 0,
      });
    });
  });
});
