import { describe, it, expect, vi } from 'vitest';
import { renderHook, act, render, screen } from '@testing-library/react';

/**
 * The design-flow probe has four outcomes and used to spell two of them
 * `success: false`. A skipped probe ("Claude found no reliable test
 * endpoint") told the user to save while Save stayed locked, and an offline
 * probe read as a rejected key. The backend now returns a typed `state`;
 * these pin that it reaches the save gate and the result display.
 */

const testCredentialDesignHealthcheck = vi.fn();
vi.mock('@/api/overview/healthcheckApi', () => ({
  testCredentialDesignHealthcheck: (...a: unknown[]) => testCredentialDesignHealthcheck(...a),
}));
vi.mock('@/api/vault/credentials', () => ({
  healthcheckCredential: vi.fn(),
  healthcheckCredentialPreview: vi.fn(),
  patchCredentialMetadata: vi.fn(),
}));
vi.mock('@/stores/vaultStore', () => ({
  useVaultStore: { getState: () => ({ credentials: [] }), setState: vi.fn() },
}));

import { isSaveReady, designProbeOutcome } from '../CredentialDesignHelpers';
import { useCredentialHealth } from '@/features/vault/shared/hooks/health/useCredentialHealth';
import { HealthcheckResultDisplay } from '@/features/vault/sub_credentials/components/forms/HealthcheckResultDisplay';

const API_KEY = { kind: 'api_key' } as const;
const CONFIG = { endpoint: 'https://api.example.com/me' };

describe('design probe - typed outcome reaches the save gate', () => {
  it.each([
    ['verified with the tested config', { success: true, state: 'verified' }, CONFIG, true],
    ['legacy pass without a state', { success: true }, CONFIG, true],
    ['skipped: no reliable test endpoint', { success: false, state: 'unverifiable' }, null, true],
    ['the service rejected the key (HTTP 401)', { success: false, state: 'failed' }, CONFIG, false],
    ['the request never reached the service', { success: false, state: 'unreachable' }, CONFIG, false],
    ['no probe ran', null, null, false],
  ] as const)('api key, %s -> save %s', (_name, probe, config, expected) => {
    expect(isSaveReady(API_KEY, {}, probe, config)).toBe(expected);
  });

  it('a provider with a built-in probe still needs a verified one', () => {
    const flow = { kind: 'provider_oauth', providerId: 'github', providerLabel: 'GitHub' } as const;
    const values = { oauth_session_ref: 'ref' };
    expect(isSaveReady(flow, values, { success: false, state: 'unverifiable' }, null)).toBe(false);
    expect(isSaveReady(flow, values, { success: true, state: 'verified' }, null)).toBe(true);
  });

  it('only a verified outcome is the one a save asks the backend to re-probe', () => {
    expect(designProbeOutcome({ success: false, state: 'unverifiable' })).toBe('unverifiable');
    expect(designProbeOutcome({ success: false, state: 'unreachable' })).toBe('unreachable');
    expect(designProbeOutcome(null)).toBeNull();
  });
});

describe('design probe - checkDesign keeps the state', () => {
  it('a transport error resolves to unreachable and renders the neutral could-not-reach treatment', async () => {
    testCredentialDesignHealthcheck.mockResolvedValue({
      success: false,
      state: 'unreachable',
      message: 'Claude healthcheck request failed: operation timed out',
      healthcheck_config: CONFIG,
    });
    const { result } = renderHook(() => useCredentialHealth('design-probe-unreachable'));
    await act(async () => { await result.current.checkDesign('svc', { name: 'svc' }, { api_key: 'k' }); });
    const r = result.current.result;
    expect(r?.state).toBe('unreachable');

    render(<HealthcheckResultDisplay success={r!.success} message={r!.message} state={r!.state} />);
    const node = screen.getByTestId('healthcheck-result');
    expect(node.getAttribute('data-state')).toBe('unreachable');
    expect(node.className).not.toContain('status-error');
  });

  it('a skipped probe is cached as unverifiable without a config to persist', async () => {
    testCredentialDesignHealthcheck.mockResolvedValue({
      success: false,
      state: 'unverifiable',
      message: 'Claude skipped automatic healthcheck: no endpoint',
      healthcheck_config: { skip: true, reason: 'no endpoint' },
    });
    const { result } = renderHook(() => useCredentialHealth('design-probe-skipped'));
    await act(async () => { await result.current.checkDesign('svc', { name: 'svc' }, { api_key: 'k' }); });
    expect(result.current.result?.state).toBe('unverifiable');
    expect(result.current.result?.healthcheckConfig ?? null).toBeNull();
    expect(isSaveReady(API_KEY, {}, result.current.result, result.current.result?.healthcheckConfig ?? null)).toBe(true);
  });
});
