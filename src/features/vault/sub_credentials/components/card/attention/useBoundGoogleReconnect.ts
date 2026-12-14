import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from '@/i18n/useTranslation';
import { useVaultStore } from '@/stores/vaultStore';
import { silentCatch, extractMessage } from '@/lib/silentCatch';
import { resolveError } from '@/lib/errors/errorRegistry';
import { OAUTH_FIELD } from '@/features/vault/sub_catalog/components/design/CredentialDesignHelpers';
import { useGoogleOAuth, type GoogleOAuthTokenData } from '@/features/vault/shared/hooks/useGoogleOAuth';
import { isGoogleReauthTarget, parseAccountMismatch } from '@/features/vault/shared/credentialAccount';
import type { ConnectorAttentionItem } from '@/lib/credentials/connectorAttention';

export interface BoundGoogleReconnect {
  /** A revoked Google OAuth grant: reconnect runs here, bound to the credential. */
  canReconnectInPlace: boolean;
  /** Start the bound consent; resolves when the round-trip (consent + save) settles. */
  reconnect: () => Promise<void>;
  busy: boolean;
  /** Inline refusal or failure; null while nothing went wrong. */
  rowError: string | null;
}

/**
 * The account-bound reconnect of one revoked Google credential, for the
 * attention list row that shows it.
 *
 * Consent is launched with the credential id as `reconnectCredentialId`, so
 * the backend adds a login hint for the recorded account and refuses, at
 * save, a session that redeemed a DIFFERENT account (old token kept,
 * `needs_reauth` stays set). The returned one-time session ref is saved
 * through the store's update path; the backend redeems it, clears
 * `needs_reauth` and emits `credential-reauth-resolved`, which is what removes
 * the row. There is no success state here on purpose: that removal is the proof.
 *
 * Also the single consumer of `autoReconnectCredentialId` (Athena's
 * "Reconnect now"): when it names this credential, the flag is cleared FIRST
 * and the consent started after, so a remount cannot fire it twice.
 */
export function useBoundGoogleReconnect(item: ConnectorAttentionItem): BoundGoogleReconnect {
  const { t } = useTranslation();
  const a = t.vault.connector_attention;
  const [rowError, setRowError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const updateCredential = useVaultStore((s) => s.updateCredential);
  const connector = useVaultStore(
    (s) => s.connectorDefinitions.find((d) => d.name === item.serviceType),
  );
  const canReconnectInPlace = item.kind === 'reauth' && isGoogleReauthTarget(connector, item.serviceType);

  const settleRef = useRef<(() => void) | null>(null);
  const settle = useCallback(() => {
    setBusy(false);
    settleRef.current?.();
    settleRef.current = null;
  }, []);

  const persist = useCallback(async (data: GoogleOAuthTokenData) => {
    try {
      const fields: Record<string, string> = { [OAUTH_FIELD.SESSION_REF]: data.oauth_session_ref };
      if (data.scope) fields.scopes = data.scope;
      await updateCredential(item.credentialId, { data: fields });
      setRowError(null);
    } catch (err) {
      const mismatch = parseAccountMismatch(err);
      if (mismatch) {
        setRowError(mismatch.detail ? `${a.account_mismatch} (${mismatch.detail})` : a.account_mismatch);
      } else {
        setRowError(resolveError(extractMessage(err)).message);
        silentCatch('useBoundGoogleReconnect:persist')(err);
      }
    } finally {
      settle();
    }
  }, [item.credentialId, a.account_mismatch, settle, updateCredential]);

  const oauth = useGoogleOAuth({
    onSuccess: (data) => { void persist(data); },
    onError: (message) => { setRowError(message || a.reconnect_failed); settle(); },
  });

  const connectorName = connector?.name || item.serviceType;
  const { startConsent } = oauth;
  const reconnect = useCallback(() => new Promise<void>((resolve) => {
    setRowError(null);
    setBusy(true);
    settleRef.current = resolve;
    startConsent(connectorName, undefined, item.credentialId);
  }), [connectorName, item.credentialId, startConsent]);

  // Armed reconnect. Read the LIVE store, not the render's snapshot: a
  // re-run effect (StrictMode, a remount) must see the already-cleared flag.
  const armed = useVaultStore((s) => s.autoReconnectCredentialId === item.credentialId);
  useEffect(() => {
    if (!armed) return;
    const vault = useVaultStore.getState();
    if (vault.autoReconnectCredentialId !== item.credentialId) return;
    vault.setAutoReconnectCredentialId(null);
    if (canReconnectInPlace) void reconnect();
  }, [armed, canReconnectInPlace, item.credentialId, reconnect]);

  return { canReconnectInPlace, reconnect, busy, rowError };
}
