import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, act, cleanup } from '@testing-library/react';
import { useVaultStore } from '@/stores/vaultStore';
import type { CredentialMetadata } from '@/lib/types/types';

// The IPC door the consent starts through. It never resolves here: the test
// is about WHAT the consent is started with, not the browser round-trip.
const startGoogleCredentialOAuth = vi.fn((..._args: unknown[]) => new Promise<never>(() => {}));
vi.mock('@/api/vault/oauthGatewayApi', () => ({
  startGoogleCredentialOAuth: (...args: unknown[]) => startGoogleCredentialOAuth(...args),
  getGoogleCredentialOAuthStatus: vi.fn(),
}));

const { ConnectorAttentionList } = await import('../ConnectorAttentionList');

function cred(over: Partial<CredentialMetadata> & { meta?: Record<string, unknown> }): CredentialMetadata {
  const { meta, ...rest } = over;
  // Test fixture: only the fields the attention derivation and the row read
  // are meaningful; the rest of the credential shape is irrelevant here.
  return {
    id: 'cred-1',
    name: 'Work Drive',
    service_type: 'google_drive',
    metadata: meta ? JSON.stringify(meta) : null,
    healthcheck_last_success: null,
    healthcheck_last_message: null,
    ...rest,
  } as unknown as CredentialMetadata;
}

const REVOKED = { needs_reauth: true, account_email: 'ops@acme.com' };

function seed(credentials: CredentialMetadata[], armed: string | null = null) {
  useVaultStore.setState({
    credentials,
    connectorDefinitions: [],
    pendingDeleteCredentialIds: new Set<string>(),
    autoReconnectCredentialId: armed,
  });
}

beforeEach(() => {
  cleanup();
  startGoogleCredentialOAuth.mockClear();
});

describe('ConnectorAttentionList - a revoked Google grant reconnects bound to its account', () => {
  it('pressing Reconnect now starts consent WITH the credential id as reconnectCredentialId', () => {
    seed([cred({ meta: REVOKED })]);
    const onOpen = vi.fn();
    render(<ConnectorAttentionList onOpen={onOpen} />);

    fireEvent.click(screen.getByTestId('reauth-reconnect-now'));

    expect(startGoogleCredentialOAuth).toHaveBeenCalledTimes(1);
    expect(startGoogleCredentialOAuth.mock.calls[0]).toEqual([undefined, undefined, 'google_drive', undefined, 'cred-1']);
    expect(onOpen).not.toHaveBeenCalled();
  });

  it('names the account the reconnect is bound to', () => {
    seed([cred({ meta: REVOKED })]);
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    expect(screen.getByTestId('reauth-account-line').textContent).toContain('ops@acme.com');
  });

  it('keeps open-the-credential for a non-Google revoked grant', () => {
    seed([cred({ service_type: 'notion', meta: { needs_reauth: true } })]);
    const onOpen = vi.fn();
    render(<ConnectorAttentionList onOpen={onOpen} />);

    expect(screen.queryByTestId('reauth-reconnect-now')).toBeNull();
    fireEvent.click(screen.getByTestId('reauth-reconnect'));
    expect(onOpen).toHaveBeenCalledWith('cred-1');
    expect(startGoogleCredentialOAuth).not.toHaveBeenCalled();
  });

  it('keeps retry-capture for a CLI-sourced Google credential', () => {
    seed([cred({ meta: { needs_reauth: true, source: 'cli' } })]);
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    expect(screen.queryByTestId('reauth-reconnect-now')).toBeNull();
    expect(screen.queryByTestId('reauth-reconnect')).toBeNull();
  });
});

describe('ConnectorAttentionList - the armed reconnect (Athena "Reconnect now")', () => {
  it('starts the bound consent without a click, once, and clears the flag', () => {
    seed([cred({ meta: REVOKED })], 'cred-1');
    const { unmount } = render(<ConnectorAttentionList onOpen={vi.fn()} />);

    expect(startGoogleCredentialOAuth).toHaveBeenCalledTimes(1);
    expect(startGoogleCredentialOAuth.mock.calls[0]?.[4]).toBe('cred-1');
    expect(useVaultStore.getState().autoReconnectCredentialId).toBeNull();

    unmount();
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    expect(startGoogleCredentialOAuth).toHaveBeenCalledTimes(1);
  });

  it('clears an armed flag for a loaded credential that needs no reconnect, without a consent', () => {
    seed([cred({ meta: REVOKED }), cred({ id: 'cred-ok', name: 'Fine', meta: {} })], 'cred-ok');
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    expect(useVaultStore.getState().autoReconnectCredentialId).toBeNull();
    expect(startGoogleCredentialOAuth).not.toHaveBeenCalled();
  });

  it('consumes an armed non-Google item without starting a Google consent', () => {
    seed([cred({ service_type: 'notion', meta: { needs_reauth: true } })], 'cred-1');
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    expect(useVaultStore.getState().autoReconnectCredentialId).toBeNull();
    expect(startGoogleCredentialOAuth).not.toHaveBeenCalled();
  });

  it('leaves the flag armed while its credential has not loaded yet', async () => {
    seed([cred({ id: 'other', meta: REVOKED })], 'cred-1');
    render(<ConnectorAttentionList onOpen={vi.fn()} />);
    expect(useVaultStore.getState().autoReconnectCredentialId).toBe('cred-1');
    expect(startGoogleCredentialOAuth).not.toHaveBeenCalled();

    // The credential arrives (the vault's fetch resolves): now it fires.
    await act(async () => {
      useVaultStore.setState({ credentials: [cred({ id: 'other', meta: REVOKED }), cred({ meta: REVOKED })] });
    });
    expect(startGoogleCredentialOAuth).toHaveBeenCalledTimes(1);
    expect(startGoogleCredentialOAuth.mock.calls[0]?.[4]).toBe('cred-1');
  });
});
