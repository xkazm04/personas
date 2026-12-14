import { describe, it, expect, vi } from 'vitest';
import { render, screen } from '@testing-library/react';

// A probe that could not complete must not be rendered as "signed out" (or
// "not installed"): it gets its own "could not check" copy and a Retry.

const state = vi.hoisted(() => ({ status: 'unverified' as string }));

vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({
    t: {
      chrome: new Proxy({}, { get: (_t, key) => `chrome.${String(key)}` }),
      common: { dismiss: 'common.dismiss' },
    },
  }),
}));
vi.mock('@/hooks/utility/data/useCliReadiness', () => ({
  useCliReadiness: () => ({ status: state.status, dismissed: false, retry: vi.fn(), dismiss: vi.fn() }),
}));

import CliReadinessBanner from '../CliReadinessBanner';

describe('CliReadinessBanner', () => {
  it('shows the could-not-check copy with Retry for an unverified probe', () => {
    state.status = 'unverified';
    render(<CliReadinessBanner />);
    expect(screen.getByTestId('cli-readiness-banner').getAttribute('data-cli-status')).toBe('unverified');
    expect(screen.getByText('chrome.cli_unverified_title')).toBeTruthy();
    expect(screen.getByText('chrome.cli_unverified_detail')).toBeTruthy();
    expect(screen.queryByText('chrome.cli_signed_out_title')).toBeNull();
    expect(screen.queryByText('chrome.cli_missing_title')).toBeNull();
    expect(screen.getByText('chrome.cli_not_ready_retry')).toBeTruthy();
  });

  it('keeps the signed-out copy for a positive sign-out', () => {
    state.status = 'no_session';
    render(<CliReadinessBanner />);
    expect(screen.getByText('chrome.cli_signed_out_title')).toBeTruthy();
  });

  it('renders nothing while checking or ready', () => {
    state.status = 'ready';
    const { container } = render(<CliReadinessBanner />);
    expect(container.firstChild).toBeNull();
  });
});
