/**
 * The install affordance's cancel door: a running install offers Cancel in the detail form, a
 * cancelled one says so beside the Install press instead of redrawing the bare idle state, and the
 * compact row form stays one control tall.
 */
import { describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';

import type { InstallState } from '@/hooks/utility/data/useAutoInstaller';

// `overview.install_button.cancel` / `.cancelled` are reported to the Director and not yet in
// en.json; the fixture carries their English on top of the real translations.
vi.mock('@/i18n/useTranslation', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/i18n/useTranslation')>();
  return {
    ...actual,
    useTranslation: () => {
      const real = actual.useTranslation();
      return {
        ...real,
        t: {
          ...real.t,
          overview: {
            ...real.t.overview,
            install_button: { ...real.t.overview.install_button, cancel: 'Cancel', cancelled: 'Install cancelled' },
          },
        },
      };
    },
  };
});

import { InstallButton } from '../InstallButton';

const state = (phase: InstallState['phase']): InstallState =>
  ({ phase, progressPct: 40, outputLines: ['fetching'], error: null, manualCommand: null });

describe('InstallButton cancel door', () => {
  it.each(['downloading', 'installing'] as const)('offers Cancel while %s and calls it', (phase) => {
    const onCancel = vi.fn();
    render(<InstallButton checkId="node" status="error" installState={state(phase)} onInstall={vi.fn()} onCancel={onCancel} />);
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it('keeps the compact row form to the progress strip alone', () => {
    render(<InstallButton checkId="node" status="error" installState={state('downloading')} onInstall={vi.fn()} onCancel={vi.fn()} compact />);
    expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull();
  });

  it('says a cancelled install was cancelled, beside the Install press', () => {
    const onInstall = vi.fn();
    render(<InstallButton checkId="claude_cli" status="error" installState={state('cancelled')} onInstall={onInstall} />);
    expect(screen.getByText('Install cancelled')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /Install/ }));
    expect(onInstall).toHaveBeenCalledTimes(1);
  });

  it('draws the idle state without the cancelled line', () => {
    render(<InstallButton checkId="node" status="error" installState={state('idle')} onInstall={vi.fn()} />);
    expect(screen.queryByText('Install cancelled')).toBeNull();
  });
});
