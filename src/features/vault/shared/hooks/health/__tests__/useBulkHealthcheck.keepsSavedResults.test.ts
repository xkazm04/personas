import { describe, it, expect, beforeEach, vi } from 'vitest';
import { renderHook, act } from '@testing-library/react';

const healthcheckAllCredentials = vi.fn();
const fetchCredentials = vi.fn();
const setHealthResultStatic = vi.fn();

vi.mock('@/api/vault/credentials', () => ({
  healthcheckAllCredentials: (...a: unknown[]) => healthcheckAllCredentials(...a),
}));
vi.mock('@/stores/vaultStore', () => ({
  useVaultStore: { getState: () => ({ fetchCredentials }) },
}));
vi.mock('../useCredentialHealth', () => ({
  setHealthResultStatic: (...a: unknown[]) => setHealthResultStatic(...a),
}));

import { useBulkHealthcheck } from '../useBulkHealthcheck';

const sweep = {
  total: 1,
  passed: 1,
  failed: 0,
  unverifiable: 0,
  completedAt: '2026-11-11T00:00:00Z',
  results: [
    { credentialId: 'cred-1', credentialName: 'GitHub', success: true, state: 'verified', message: 'ok', durationMs: 12 },
  ],
};

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

describe('useBulkHealthcheck: results the server already saved are kept', () => {
  beforeEach(() => {
    healthcheckAllCredentials.mockReset();
    fetchCredentials.mockReset();
    setHealthResultStatic.mockReset();
  });

  it('refreshes the health and summary caches when the page unmounts mid-sweep', async () => {
    const call = deferred<typeof sweep>();
    healthcheckAllCredentials.mockReturnValue(call.promise);
    const first = renderHook(() => useBulkHealthcheck());
    let running!: Promise<void>;
    act(() => {
      running = first.result.current.run([]);
    });
    first.unmount();
    await act(async () => {
      call.resolve(sweep);
      await running;
    });

    expect(setHealthResultStatic).toHaveBeenCalledWith('cred-1', { success: true, message: 'ok', state: 'verified' });
    expect(fetchCredentials).toHaveBeenCalledTimes(1);
    // A fresh mount (the user comes back) sees the saved summary.
    const second = renderHook(() => useBulkHealthcheck());
    expect(second.result.current.summary?.passed).toBe(1);
    act(() => second.result.current.dismiss());
  });

  it('keeps the results when the user cancels mid-sweep', async () => {
    const call = deferred<typeof sweep>();
    healthcheckAllCredentials.mockReturnValue(call.promise);
    const { result } = renderHook(() => useBulkHealthcheck());
    let running!: Promise<void>;
    act(() => {
      running = result.current.run([]);
    });
    act(() => result.current.cancel());
    expect(result.current.isRunning).toBe(false);
    await act(async () => {
      call.resolve(sweep);
      await running;
    });

    expect(setHealthResultStatic).toHaveBeenCalledTimes(1);
    expect(fetchCredentials).toHaveBeenCalledTimes(1);
    expect(result.current.summary?.total).toBe(1);
    act(() => result.current.dismiss());
  });
});

describe('useBulkHealthcheck: each outcome keeps its typed state in the health cache', () => {
  beforeEach(() => {
    healthcheckAllCredentials.mockReset();
    fetchCredentials.mockReset();
    setHealthResultStatic.mockReset();
  });

  // The cache is authoritative for the session: without `state`, a connector
  // with no probe (success: true) read as a green "verified" banner and one the
  // sweep could not reach (success: false) as a red "failed" one.
  it.each([
    [true, 'unverifiable'],
    [false, 'unreachable'],
  ] as const)('a sweep outcome {success: %s, state: %s} is cached with its state', async (success, state) => {
    healthcheckAllCredentials.mockResolvedValue({
      ...sweep,
      results: [{ credentialId: 'cred-1', credentialName: 'Acme', success, state, message: 'm', durationMs: 5 }],
    });
    const { result } = renderHook(() => useBulkHealthcheck());
    await act(async () => { await result.current.run([]); });
    expect(setHealthResultStatic).toHaveBeenCalledWith('cred-1', { success, message: 'm', state });
    act(() => result.current.dismiss());
  });
});
