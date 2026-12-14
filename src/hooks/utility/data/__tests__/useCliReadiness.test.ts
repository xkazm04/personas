import { describe, expect, it, vi, beforeEach, afterEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';

const probeCliCapabilities = vi.fn();
vi.mock('@/api/agents/evolution', () => ({
  probeCliCapabilities: (...args: unknown[]) => probeCliCapabilities(...args),
}));

import { classifyCliProbeFailure, useCliReadiness } from '../useCliReadiness';

// The probe returns a free-form string, so these are the EXACT machine markers
// the backend writes:
//  - engine/src/cli_process.rs  -> spawn_temp: "Failed to spawn CLI: {io error}"
//  - engine/src/cli_capabilities.rs -> "probe: CLI exited before emitting an
//    init event" / "probe: timed out waiting for CLI init event"
//  - engine/src/cli_capabilities.rs -> "probe: failed to capture CLI stdout"
//  - engine/src/cli_process.rs  -> spawn_temp: "Failed to create temp dir: {e}"
// A failed spawn means the binary is not there; an exit before init means it
// started and produced no session; anything else means the check did not
// complete, which is NOT evidence of a sign-out.
describe('classifyCliProbeFailure', () => {
  it('reads a failed spawn as a missing binary', () => {
    expect(
      classifyCliProbeFailure({ error: 'Internal error: Failed to spawn CLI: program not found (os error 2)' }),
    ).toBe('missing_binary');
    expect(classifyCliProbeFailure(new Error('spawn claude ENOENT'))).toBe('missing_binary');
  });

  it('reads a started-but-sessionless probe as signed out', () => {
    expect(classifyCliProbeFailure({ error: 'probe: CLI exited before emitting an init event' })).toBe('no_session');
    expect(classifyCliProbeFailure('Invalid API key · Please run /login')).toBe('no_session');
  });

  it('does not tell a signed-in user on a slow machine that they are signed out', () => {
    expect(classifyCliProbeFailure({ error: 'probe: timed out waiting for CLI init event' })).not.toBe('no_session');
    expect(classifyCliProbeFailure({ error: 'probe: timed out waiting for CLI init event' })).toBe('unverified');
  });

  it('reads an internal probe failure as unverified, not as signed out or not installed', () => {
    expect(classifyCliProbeFailure({ error: 'probe: failed to capture CLI stdout' })).toBe('unverified');
    expect(classifyCliProbeFailure({ error: 'Failed to create temp dir: Access is denied. (os error 5)' })).toBe('unverified');
    expect(classifyCliProbeFailure(null)).toBe('unverified');
  });
});

describe('useCliReadiness', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    probeCliCapabilities.mockReset();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  // Fire the 3.5s deferral, then let the probe promise settle. `waitFor`
  // cannot be used here: it polls on real timers, which fake timers freeze.
  const runDeferredProbe = async () => {
    await act(async () => {
      vi.advanceTimersByTime(4000);
      await Promise.resolve();
      await Promise.resolve();
    });
  };

  it('starts in checking and resolves to ready on a successful probe', async () => {
    probeCliCapabilities.mockResolvedValue({ served_from_cache: false });
    const { result } = renderHook(() => useCliReadiness());
    expect(result.current.status).toBe('checking');
    await runDeferredProbe();
    expect(result.current.status).toBe('ready');
  });

  it('reports missing_binary and no_session as distinct statuses', async () => {
    probeCliCapabilities.mockRejectedValue({ error: 'Failed to spawn CLI: program not found' });
    const missing = renderHook(() => useCliReadiness());
    await runDeferredProbe();
    expect(missing.result.current.status).toBe('missing_binary');

    probeCliCapabilities.mockRejectedValue({ error: 'probe: CLI exited before emitting an init event' });
    const signedOut = renderHook(() => useCliReadiness());
    await runDeferredProbe();
    expect(signedOut.result.current.status).toBe('no_session');
  });

  it('reports a timed-out probe as unverified, and a retry can still land ready', async () => {
    probeCliCapabilities.mockRejectedValueOnce({ error: 'probe: timed out waiting for CLI init event' });
    const { result } = renderHook(() => useCliReadiness());
    await runDeferredProbe();
    expect(result.current.status).toBe('unverified');

    probeCliCapabilities.mockResolvedValueOnce({ served_from_cache: false });
    await act(async () => {
      await result.current.retry();
    });
    expect(result.current.status).toBe('ready');
  });
});
