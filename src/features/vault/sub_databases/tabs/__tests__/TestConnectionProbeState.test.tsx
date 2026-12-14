import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen } from '@testing-library/react';
import type { HealthResult } from '@/features/vault/shared/hooks/health/useCredentialHealth';

let currentResult: HealthResult | null = null;

vi.mock('@/features/vault/shared/hooks/health/useCredentialHealth', () => ({
  useCredentialHealth: () => ({
    result: currentResult,
    isHealthchecking: false,
    checkStored: vi.fn(),
  }),
}));

import { TestConnectionButton } from '../TableActions';
import { SidebarTestConnection } from '../TableSearch';

const WIDGETS = [
  ['TestConnectionButton', TestConnectionButton],
  ['SidebarTestConnection', SidebarTestConnection],
] as const;

/** The rejected-key treatment is the red error tint; the verified one the green success tint. */
function treatment(): { error: boolean; success: boolean; state: string | null } {
  const banner = screen.getByTestId('health-probe-banner');
  return {
    error: banner.className.includes('status-error'),
    success: banner.className.includes('status-success'),
    state: banner.getAttribute('data-state'),
  };
}

describe.each(WIDGETS)('%s honours the typed probe state', (_name, Widget) => {
  beforeEach(() => {
    currentResult = null;
  });

  it('an unreachable probe is not painted as a rejected key', () => {
    currentResult = { success: false, state: 'unreachable', message: 'timed out' };
    render(<Widget credentialId="c1" />);
    const t = treatment();
    expect(t.state).toBe('unreachable');
    expect(t.error).toBe(false);
  });

  it('an unverifiable probe is not painted as verified', () => {
    currentResult = { success: true, state: 'unverifiable', message: 'no probe' };
    render(<Widget credentialId="c1" />);
    const t = treatment();
    expect(t.state).toBe('unverifiable');
    expect(t.success).toBe(false);
  });

  it('failed and verified keep their red and green treatments', () => {
    currentResult = { success: false, state: 'failed', message: 'bad password' };
    const { unmount } = render(<Widget credentialId="c1" />);
    expect(treatment().error).toBe(true);
    unmount();
    currentResult = { success: true, state: 'verified', message: 'ok' };
    render(<Widget credentialId="c1" />);
    expect(treatment().success).toBe(true);
  });

  it('a legacy result without a state falls back to success', () => {
    currentResult = { success: false, message: 'old' };
    render(<Widget credentialId="c1" />);
    expect(treatment().state).toBe('failed');
  });
});
