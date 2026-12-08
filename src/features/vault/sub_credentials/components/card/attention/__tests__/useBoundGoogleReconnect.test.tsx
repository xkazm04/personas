import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, act, cleanup } from '@testing-library/react';
import { useVaultStore } from '@/stores/vaultStore';
import type { CredentialMetadata } from '@/lib/types/types';

// Capture the hook's callbacks so a test can drive the OAuth round-trip
// deterministically instead of waiting on a real consent window.
let oauthOptions: {
  onSuccess?: (d: { oauth_session_ref: string; scope: string | null }) => void;
  onError?: (m: string) => void;
} = {};
const startConsent = vi.fn();
vi.mock('@/features/vault/shared/hooks/useGoogleOAuth', () => ({
  useGoogleOAuth: (options: typeof oauthOptions) => {
    oauthOptions = options;
    return {
      isAuthorizing: false,
      completedAt: null,
      message: null,
      getValues: () => ({}),
      valuesVersion: 0,
      startConsent,
      reset: vi.fn(),
    };
  },
}));

const { ConnectorAttentionList } = await import('../ConnectorAttentionList');

const updateCredential = vi.fn();

function seed() {
  // Test fixture: only the fields the derivation and the row read matter.
  const credential = {
    id: 'cred-1',
    name: 'Work Drive',
    service_type: 'google_drive',
    metadata: JSON.stringify({ needs_reauth: true, account_email: 'ops@acme.com' }),
    healthcheck_last_success: null,
    healthcheck_last_message: null,
  } as unknown as CredentialMetadata;
  useVaultStore.setState({
    credentials: [credential],
    connectorDefinitions: [],
    pendingDeleteCredentialIds: new Set<string>(),
    autoReconnectCredentialId: null,
    updateCredential,
  });
}

beforeEach(() => {
  cleanup();
  updateCredential.mockReset().mockResolvedValue(undefined);
  startConsent.mockReset();
  oauthOptions = {};
  seed();
});

describe('bound reconnect - the consent result', () => {
  it('mounts the status region empty, so a later refusal is announced', () => {
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    expect(screen.getByTestId('reauth-row-error').textContent).toBe('');
  });

  it('saves the session ref through the store on a matching account', async () => {
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    fireEvent.click(screen.getByTestId('reauth-reconnect-now'));
    expect(startConsent).toHaveBeenCalledWith('google_drive', undefined, 'cred-1');

    await act(async () => {
      oauthOptions.onSuccess?.({ oauth_session_ref: 'sess-ref-1', scope: 'drive.readonly' });
    });
    expect(updateCredential).toHaveBeenCalledWith('cred-1', {
      data: { oauth_session_ref: 'sess-ref-1', scopes: 'drive.readonly' },
    });
    expect(screen.getByTestId('reauth-row-error').textContent).toBe('');
  });

  it('shows a different-account refusal inline and keeps the item listed', async () => {
    updateCredential.mockRejectedValue(new Error('oauth_account_mismatch: consent returned other@acme.com'));
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    fireEvent.click(screen.getByTestId('reauth-reconnect-now'));

    await act(async () => {
      oauthOptions.onSuccess?.({ oauth_session_ref: 'sess-ref-1', scope: null });
    });

    const status = screen.getByTestId('reauth-row-error');
    expect(status.textContent).toContain('different account');
    expect(status.textContent).toContain('other@acme.com');
    expect(screen.getAllByTestId('connector-attention-row')).toHaveLength(1);
  });

  it('shows a consent failure inline', async () => {
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    fireEvent.click(screen.getByTestId('reauth-reconnect-now'));
    await act(async () => {
      oauthOptions.onError?.('');
    });
    expect(screen.getByTestId('reauth-row-error').textContent).not.toBe('');
    expect(updateCredential).not.toHaveBeenCalled();
  });
});
