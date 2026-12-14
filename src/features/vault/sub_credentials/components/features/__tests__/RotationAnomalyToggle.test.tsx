import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import type { RotationStatus } from '@/api/vault/rotation';

// F7 unattended-auto-rotate: anomaly-driven rotation is opt-in per rotation
// policy, off by default. This is the switch that opts a credential in.

const rotation = vi.hoisted(() => ({
  listRotationPolicies: vi.fn(),
  updateRotationPolicy: vi.fn(),
}));
vi.mock('@/api/vault/rotation', () => rotation);

import { RotationAnomalyToggle } from '../RotationAnomalyToggle';

function status(auto: boolean): RotationStatus {
  return {
    has_policy: true,
    policy_enabled: true,
    rotation_interval_days: 90,
    next_rotation_at: null,
    last_rotated_at: null,
    last_status: null,
    policy_type: 'scheduled',
    anomaly_detected: false,
    consecutive_failures: 0,
    recent_history: [],
    anomaly_score: null,
    anomaly_tolerance: 0.8,
    healthcheck_corrupted: false,
    auto_rotate_on_anomaly: auto,
  };
}

const toggle = () => screen.getByTestId('rotation-anomaly-auto-rotate-toggle');

describe('RotationAnomalyToggle', () => {
  beforeEach(() => {
    rotation.listRotationPolicies.mockReset().mockResolvedValue([{ id: 'p1' }, { id: 'p2' }]);
    rotation.updateRotationPolicy.mockReset().mockResolvedValue({});
  });

  it('reads off when the policy has not opted in', () => {
    render(<RotationAnomalyToggle credentialId="c1" rotationStatus={status(false)} onRefresh={async () => {}} onError={() => {}} />);
    expect(toggle().getAttribute('aria-checked')).toBe('false');
  });

  it('turning it on opts every policy of the credential in, then re-reads', async () => {
    const onRefresh = vi.fn(async () => {});
    render(<RotationAnomalyToggle credentialId="c1" rotationStatus={status(false)} onRefresh={onRefresh} onError={() => {}} />);
    fireEvent.click(toggle());
    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1));
    expect(rotation.listRotationPolicies).toHaveBeenCalledWith('c1');
    for (const id of ['p1', 'p2']) {
      // Only the changed field: the period and enabled state are left alone.
      expect(rotation.updateRotationPolicy).toHaveBeenCalledWith(id, { auto_rotate_on_anomaly: true });
    }
  });

  it('turning it off sends false', async () => {
    render(<RotationAnomalyToggle credentialId="c1" rotationStatus={status(true)} onRefresh={async () => {}} onError={() => {}} />);
    expect(toggle().getAttribute('aria-checked')).toBe('true');
    fireEvent.click(toggle());
    await waitFor(() =>
      expect(rotation.updateRotationPolicy).toHaveBeenCalledWith('p1', expect.objectContaining({ auto_rotate_on_anomaly: false })),
    );
  });
});
