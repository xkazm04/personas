import { describe, it, expect, vi, beforeEach, beforeAll } from 'vitest';
import { render, screen, waitFor, fireEvent } from '@testing-library/react';

/**
 * The Intelligence panel is where a user checks who uses a key before
 * rotating or deleting it. A failed read went to Sentry only and the tab
 * rendered "No known dependents" (and "no audit entries", and four permanent
 * dashes for stats): a safety-relevant fact nobody checked.
 */

const api = {
  getCredentialUsageStats: vi.fn(),
  getCredentialDependents: vi.fn(),
  getCredentialAuditLog: vi.fn(),
};
vi.mock('@/api/vault/credentials', () => ({
  getCredentialUsageStats: (...a: unknown[]) => api.getCredentialUsageStats(...a),
  getCredentialDependents: (...a: unknown[]) => api.getCredentialDependents(...a),
  getCredentialAuditLog: (...a: unknown[]) => api.getCredentialAuditLog(...a),
}));
vi.mock('@/lib/silentCatch', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/silentCatch')>()),
  silentCatch: () => () => {},
}));

import { CredentialIntelligence } from '../CredentialIntelligence';
import { preloadSectionsAsync, getActiveTranslations } from '@/i18n/useTranslation';

// `vault` left the eager English core; the route preload lands it in the app.
beforeAll(() => preloadSectionsAsync('en', ['vault']));

const STATS = {
  totalAccesses: 3, distinctPersonas: 1, accessesLast24h: 1, accessesLast7d: 3,
  firstAccessedAt: null, lastAccessedAt: null,
};
const dbLocked = () => Promise.reject({ error: 'database is locked', kind: 'Database' });
const retryButton = () => screen.queryByRole('button', { name: /retry/i });

function openTab(name: RegExp) {
  fireEvent.click(screen.getByRole('button', { name }));
}

describe('CredentialIntelligence - a failed read is not an empty one', () => {
  beforeEach(() => {
    api.getCredentialUsageStats.mockReset().mockResolvedValue(STATS);
    api.getCredentialDependents.mockReset().mockResolvedValue([]);
    api.getCredentialAuditLog.mockReset().mockResolvedValue([]);
  });

  it('a failed dependents read shows an error with Retry, never "No known dependents"; retry recovers', async () => {
    const it_ = getActiveTranslations().vault.intelligence_tab;
    api.getCredentialDependents.mockImplementationOnce(dbLocked).mockResolvedValueOnce([
      { persona_id: 'p1', persona_name: 'Researcher', link_type: 'tool_connector', via_connector: null, last_used_at: null },
    ]);
    render(<CredentialIntelligence credentialId="cred-1" />);
    openTab(/dependents/i);
    await waitFor(() => expect(retryButton()).toBeTruthy());
    expect(screen.queryByText(it_.no_dependents)).toBeNull();

    fireEvent.click(retryButton()!);
    await waitFor(() => expect(screen.getByText('Researcher')).toBeTruthy());
    expect(api.getCredentialDependents).toHaveBeenCalledTimes(2);
    expect(retryButton()).toBeNull();
  });

  it('a dependents read that returned nothing keeps the honest empty state', async () => {
    const it_ = getActiveTranslations().vault.intelligence_tab;
    render(<CredentialIntelligence credentialId="cred-1" />);
    openTab(/dependents/i);
    await waitFor(() => expect(screen.getByText(it_.no_dependents)).toBeTruthy());
    expect(retryButton()).toBeNull();
  });

  it('a failed audit read shows an error with Retry, not the empty audit log', async () => {
    api.getCredentialAuditLog.mockImplementation(dbLocked);
    render(<CredentialIntelligence credentialId="cred-1" />);
    openTab(/audit/i);
    await waitFor(() => expect(retryButton()).toBeTruthy());
    expect(screen.queryByTestId('audit-log-empty')).toBeNull();
    fireEvent.click(retryButton()!);
    await waitFor(() => expect(api.getCredentialAuditLog).toHaveBeenCalledTimes(2));
  });

  it('a failed stats read shows an error with Retry; a later success fills the figures', async () => {
    api.getCredentialUsageStats.mockReset().mockImplementationOnce(dbLocked).mockResolvedValueOnce({ ...STATS, totalAccesses: 42 });
    render(<CredentialIntelligence credentialId="cred-1" />);
    await waitFor(() => expect(retryButton()).toBeTruthy());
    fireEvent.click(retryButton()!);
    await waitFor(() => expect(screen.getByText('42')).toBeTruthy());
    expect(retryButton()).toBeNull();
  });
});
