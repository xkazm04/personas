import { describe, it, expect, vi, beforeEach } from 'vitest';

// The rotation wrappers go through invokeWithTimeout, which rejects with a
// serialized AppError OBJECT, never an Error.
const appError = { error: 'Provider refused the new key: 403', kind: 'Forbidden' };

const rotation = vi.hoisted(() => ({
  rotateCredentialNow: vi.fn(),
  rotateCredentialOnAnomaly: vi.fn(),
  listRotationPolicies: vi.fn(),
  updateRotationPolicy: vi.fn(),
}));
vi.mock('@/api/vault/rotation', () => rotation);

const fetchRotationStatus = vi.hoisted(() => vi.fn(() => Promise.resolve(null)));
vi.mock('@/stores/vaultStore', () => ({
  useVaultStore: { getState: () => ({ fetchRotationStatus }) },
}));

const sendOsNotification = vi.fn(() => Promise.resolve());
vi.mock('@/lib/utils/platform/osNotification', () => ({ sendOsNotification }));

const { executeRemediationAction } = await import('../remediationExecutor');
const { remediationBus } = await import('../remediationBus');

function dispatch(action: 'auto_rotate' | 'auto_disable') {
  const event = remediationBus.dispatch({
    credentialId: `cred-${action}`,
    credentialName: 'Stripe',
    action,
    remediation: 'RotateThenAlert',
    reason: 'test',
    anomalyScore: null,
  });
  if (!event) throw new Error('dispatch was deduplicated');
  return event;
}

describe('remediationExecutor reports the backend reason of an IPC refusal', () => {
  beforeEach(() => {
    remediationBus.resetCooldowns();
    remediationBus.clearLog();
    sendOsNotification.mockClear();
    rotation.rotateCredentialNow.mockReset();
    rotation.rotateCredentialOnAnomaly.mockReset().mockImplementation(() => Promise.reject(appError));
    rotation.listRotationPolicies.mockReset().mockImplementation(() => Promise.reject(appError));
  });

  it('auto_rotate: outcome and OS notification carry the AppError text', async () => {
    const event = dispatch('auto_rotate');
    await executeRemediationAction(event);
    const logged = remediationBus.log.find((e) => e.id === event.id);
    expect(logged?.outcome).toBe('failed');
    expect(logged?.outcomeDetail).toBe(appError.error);
    expect(sendOsNotification).toHaveBeenCalledWith('Credential Rotation Failed', `Stripe: ${appError.error}`);
  });

  it('auto_disable: outcome carries the AppError text', async () => {
    const event = dispatch('auto_disable');
    await executeRemediationAction(event);
    const logged = remediationBus.log.find((e) => e.id === event.id);
    expect(logged?.outcome).toBe('failed');
    expect(logged?.outcomeDetail).toBe(appError.error);
  });
});

// F7 unattended-auto-rotate: an anomaly used to call rotate-now with no
// consent, and the audit row said "manual". The executor now asks the backend
// gate, which rotates only for an opted-in policy and records it as automatic.
describe('remediationExecutor auto_rotate is opt-in', () => {
  beforeEach(() => {
    remediationBus.resetCooldowns();
    remediationBus.clearLog();
    sendOsNotification.mockClear();
    fetchRotationStatus.mockClear();
    rotation.rotateCredentialNow.mockReset();
    rotation.rotateCredentialOnAnomaly.mockReset();
  });

  it('never calls the manual rotate-now command, and passes the anomaly reason', async () => {
    rotation.rotateCredentialOnAnomaly.mockResolvedValue('rotated');
    const event = dispatch('auto_rotate');
    await executeRemediationAction(event);
    expect(rotation.rotateCredentialNow).not.toHaveBeenCalled();
    expect(rotation.rotateCredentialOnAnomaly).toHaveBeenCalledWith('cred-auto_rotate', 'test');
  });

  it('with the policy not opted in: skipped, nothing rotated, no rotation notification', async () => {
    rotation.rotateCredentialOnAnomaly.mockRejectedValue({
      error: 'Forbidden: automatic rotation on anomaly is off for this credential',
      kind: 'forbidden',
    });
    const event = dispatch('auto_rotate');
    await executeRemediationAction(event);
    const logged = remediationBus.log.find((e) => e.id === event.id);
    expect(logged?.outcome).toBe('skipped');
    expect(fetchRotationStatus).not.toHaveBeenCalled();
    expect(sendOsNotification).not.toHaveBeenCalled();
  });

  it('after an automatic rotation the store re-reads that credential', async () => {
    rotation.rotateCredentialOnAnomaly.mockResolvedValue('rotated');
    const event = dispatch('auto_rotate');
    await executeRemediationAction(event);
    const logged = remediationBus.log.find((e) => e.id === event.id);
    expect(logged?.outcome).toBe('success');
    expect(fetchRotationStatus).toHaveBeenCalledWith('cred-auto_rotate');
  });
});
