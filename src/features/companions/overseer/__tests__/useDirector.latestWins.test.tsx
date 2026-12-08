import { describe, it, expect, vi, beforeEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';

const getDirectorPortfolio = vi.fn();
const listDirectorVerdicts = vi.fn();

vi.mock('@/api/director', () => ({
  getDirectorPortfolio: (...a: unknown[]) => getDirectorPortfolio(...a),
  listDirectorVerdicts: (...a: unknown[]) => listDirectorVerdicts(...a),
  getDirectorBrainEnabled: () => Promise.resolve(false),
  setDirectorBrainEnabled: () => Promise.resolve(),
  runDirectorBatch: () => Promise.resolve({}),
  runDirectorOnPersona: () => Promise.resolve(),
}));
vi.mock('@/api/obsidianBrain', () => ({
  obsidianAvailable: () => Promise.resolve({ vaultConfigured: false }),
}));

import { useDirector } from '../useDirector';

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const portfolio = (tag: string) => ({ tag }) as never;

describe('useDirector latest-wins', () => {
  beforeEach(() => {
    getDirectorPortfolio.mockReset();
    listDirectorVerdicts.mockReset();
  });

  it('an older portfolio reply landing last does not overwrite the newer one, nor end refreshing early', async () => {
    const first = deferred<unknown>();
    const second = deferred<unknown>();
    getDirectorPortfolio.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    const v1 = deferred<unknown[]>();
    const v2 = deferred<unknown[]>();
    listDirectorVerdicts.mockReturnValueOnce(v1.promise).mockReturnValueOnce(v2.promise);

    const { result } = renderHook(() => useDirector());
    // Mount fired the first read; switch the window to fire the second.
    act(() => result.current.setPeriod(7));
    expect(getDirectorPortfolio).toHaveBeenCalledTimes(2);

    // The superseded reply lands first: it writes nothing and refreshing stays on.
    await act(async () => {
      first.resolve(portfolio('30d'));
      v1.reject(new Error('stale verdicts failure'));
      await first.promise;
      await v1.promise.catch(() => {});
    });
    expect(result.current.portfolio).toBeNull();
    expect(result.current.refreshing).toBe(true);
    expect(result.current.verdictsError).toBe(false);

    await act(async () => {
      second.resolve(portfolio('7d'));
      v2.resolve([]);
      await second.promise;
    });
    expect(result.current.portfolio).toEqual({ tag: '7d' });
    expect(result.current.refreshing).toBe(false);
    expect(result.current.ready).toBe(true);
  });

  it('reverse order: the second call wins even when the first resolves after it', async () => {
    const first = deferred<unknown>();
    const second = deferred<unknown>();
    getDirectorPortfolio.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    listDirectorVerdicts.mockResolvedValue([]);

    const { result } = renderHook(() => useDirector());
    act(() => result.current.setPeriod(7));

    await act(async () => {
      second.resolve(portfolio('7d'));
      await second.promise;
    });
    await act(async () => {
      first.resolve(portfolio('30d'));
      await first.promise;
    });
    expect(result.current.portfolio).toEqual({ tag: '7d' });
    expect(result.current.portfolioError).toBe(false);
  });
});
