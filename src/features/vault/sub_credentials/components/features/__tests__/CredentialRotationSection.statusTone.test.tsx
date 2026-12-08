import { describe, it, expect, vi } from 'vitest';
import { render, screen } from '@testing-library/react';
import type { RotationStatus } from '@/api/vault/rotation';

vi.mock('@/features/vault/sub_credentials/components/features/RotationPolicyControls', () => ({
  RotationPolicyControls: () => null,
}));

import { CredentialRotationSection, rotationStatusTone } from '../CredentialRotationSection';

/**
 * A rotation the engine deliberately skipped is a first-class outcome
 * (`RotationEntryStatus::Skipped`), not a failure. The summary line used to
 * paint every non-success status red while the timeline below painted the same
 * status amber.
 */
function makeStatus(last_status: RotationStatus['last_status']): RotationStatus {
  return {
    has_policy: true,
    policy_enabled: true,
    rotation_interval_days: 30,
    next_rotation_at: null,
    last_rotated_at: new Date().toISOString(),
    last_status,
    policy_type: null,
    anomaly_detected: false,
    consecutive_failures: 0,
    recent_history: [
      {
        id: 'h1',
        credential_id: 'c1',
        rotation_type: 'scheduled',
        status: last_status ?? 'success',
        detail: null,
        created_at: new Date().toISOString(),
      },
    ],
    anomaly_score: null,
    anomaly_tolerance: 0.8,
    healthcheck_corrupted: false,
    auto_rotate_on_anomaly: false,
  };
}

function renderSection(status: RotationStatus) {
  return render(
    <CredentialRotationSection
      credentialId="c1"
      rotationStatus={status}
      rotationCountdown={null}
      onRefresh={async () => {}}
      onHealthcheck={() => {}}
    />,
  );
}

describe('CredentialRotationSection status tone', () => {
  it('does not paint a skipped rotation as a failure', () => {
    renderSection(makeStatus('skipped'));
    const summary = screen.getByTestId('rotation-last-status');
    expect(summary.className).not.toContain('text-status-error');
    expect(summary.className).toContain('text-status-warning');
  });

  it('keeps failed red and success green', () => {
    const { unmount } = renderSection(makeStatus('failed'));
    expect(screen.getByTestId('rotation-last-status').className).toContain('text-status-error');
    unmount();
    renderSection(makeStatus('success'));
    expect(screen.getByTestId('rotation-last-status').className).toContain('text-status-success');
  });

  it('summary and timeline derive tone from one function', () => {
    for (const s of ['success', 'failed', 'skipped'] as const) {
      const tone = rotationStatusTone(s);
      const colour = tone.text.replace('/60', '').replace('text-', '');
      expect(tone.dot).toContain(`text-${colour}`);
    }
  });
});
