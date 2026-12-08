import { describe, it, expect, vi, beforeAll } from 'vitest';
import { render, screen } from '@testing-library/react';
import type { ReactNode } from 'react';
import type { HealthResult } from '@/features/vault/shared/hooks/health/useCredentialHealth';

/**
 * With no live result in the session cache, the playground falls back to the
 * credential's persisted health. That fallback used to rebuild from
 * `healthcheck_last_success` alone, which the backend sets to `true` for a
 * connector with no live probe, so a stored `unverifiable` credential read as
 * a green "verified (stored)".
 */

vi.mock('@/lib/ui/BaseModal', () => ({
  BaseModal: ({ children }: { children: ReactNode }) => <div>{children}</div>,
}));
vi.mock('../PlaygroundHeader', () => ({ PlaygroundHeader: () => null }));
vi.mock('../PlaygroundTabContent', async () => {
  const { HealthProbeBanner } = await import('../tabs/HealthProbeBanner');
  return {
    PlaygroundTabContent: ({ effectiveHealthcheckResult }: { effectiveHealthcheckResult: HealthResult | null }) =>
      effectiveHealthcheckResult ? <HealthProbeBanner result={effectiveHealthcheckResult} /> : <div>no-result</div>,
  };
});
vi.mock('@/features/vault/shared/hooks/health/useCredentialHealth', () => ({
  useCredentialHealth: () => ({ result: null, isHealthchecking: false }),
}));
vi.mock('@/features/vault/shared/hooks/useGoogleOAuth', () => ({
  useGoogleOAuth: () => ({ startConsent: vi.fn() }),
}));
vi.mock('@/features/vault/shared/hooks/useRotationTicker', () => ({
  useRotationTicker: () => 0,
  formatCountdown: () => null,
}));
vi.mock('@/api/vault/rotation', () => ({
  getRotationStatus: () => Promise.resolve(null),
}));

import { CredentialPlaygroundModal } from '../CredentialPlaygroundModal';
import type { CredentialMetadata } from '@/lib/types/types';
import { preloadSectionsAsync, getActiveTranslations } from '@/i18n/useTranslation';

beforeAll(() => preloadSectionsAsync('en', ['vault']));

function credential(state: string | null, success: boolean | null): CredentialMetadata {
  return {
    id: 'cred-1', name: 'Acme', service_type: 'acme',
    healthcheck_last_success: success,
    healthcheck_last_message: 'stored',
    metadata: state ? JSON.stringify({ healthcheck_last_state: state }) : null,
  } as CredentialMetadata;
}

function renderModal(cred: CredentialMetadata) {
  render(<CredentialPlaygroundModal credential={cred} connector={undefined} onClose={vi.fn()} onDelete={vi.fn()} />);
}

describe('CredentialPlaygroundModal - stored health fallback keeps its type', () => {
  it('a stored unverifiable credential renders the neutral banner, not verified', () => {
    const sh = getActiveTranslations().vault.shared;
    renderModal(credential('unverifiable', true));
    expect(screen.getByText(sh.health_unverifiable, { exact: false })).toBeTruthy();
    expect(screen.queryByText(sh.health_verified, { exact: false })).toBeNull();
  });

  it('a stored verified credential still reads verified', () => {
    const sh = getActiveTranslations().vault.shared;
    renderModal(credential('verified', true));
    expect(screen.getByText(sh.health_verified, { exact: false })).toBeTruthy();
  });

  it('a never-probed credential has no stored result', () => {
    renderModal(credential(null, null));
    expect(screen.getByText('no-result')).toBeTruthy();
  });
});
