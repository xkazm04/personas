// @vitest-environment node
//
// isExecutionReady must agree with the run gate (`credential_is_usable` in
// connector_readiness.rs): a credential whose last healthcheck FAILED is refused
// outright, so the panel must not call it ready-but-flaky.
import { describe, expect, it } from 'vitest';
import type { ConnectorStatus, ConnectorTestResult } from '../connectorTypes';
import { isExecutionReady } from '../connectorTypes';

function status(result: ConnectorTestResult | null, credentialId: string | null = 'cred-1'): ConnectorStatus {
  return {
    name: 'github',
    credentialId,
    credentialName: 'GitHub PAT',
    testing: false,
    result,
    linkError: null,
  };
}

describe('isExecutionReady follows the run gate', () => {
  it('is false for a failed healthcheck (unhealthy)', () => {
    expect(isExecutionReady(status({ success: false, message: '401', state: 'failed' }))).toBe(false);
  });

  it('is false with no linked credential', () => {
    expect(isExecutionReady(status(null, null))).toBe(false);
  });

  it('is true for linked_untested, unverifiable, healthy and unreachable', () => {
    expect(isExecutionReady(status(null))).toBe(true);
    expect(isExecutionReady(status({ success: true, message: '', state: 'unverifiable' }))).toBe(true);
    expect(isExecutionReady(status({ success: true, message: '', state: 'verified' }))).toBe(true);
    expect(isExecutionReady(status({ success: false, message: 'timeout', state: 'unreachable' }))).toBe(true);
  });
});
