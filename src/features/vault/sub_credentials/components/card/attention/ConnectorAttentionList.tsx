import { useEffect, useState } from 'react';
import { AlertTriangle } from 'lucide-react';
import { useTranslation } from '@/i18n/useTranslation';
import { listCliSpecs, refreshCredentialCliNow, type CliSpecInfo } from '@/api/auth/cliCapture';
import { silentCatch, toastCatch } from '@/lib/silentCatch';
import { useToastStore } from '@/stores/toastStore';
import { useVaultStore } from '@/stores/vaultStore';
import { STATUS_PALETTE } from '@/lib/design/statusTokens';
import type { ConnectorAttentionItem } from '@/lib/credentials/connectorAttention';
import { useConnectorAttention } from './useConnectorAttention';
import { ConnectorAttentionRow } from './ConnectorAttentionRow';

/**
 * Structured "needs attention" list at the top of the Connections list.
 *
 * Replaced the stack of one-yellow-alert-per-credential re-auth banners
 * (ReauthBanner). Items are derived from persisted credential state
 * (`deriveConnectorAttention`), so there is no dismiss: a row leaves the list
 * when its connector is healthy again or deleted. The same derivation feeds
 * the pinned section of the notification tray, so the two never disagree.
 * A revoked Google grant reconnects in its row, bound to the same account.
 */
export function ConnectorAttentionList({ onOpen }: { onOpen: (credentialId: string) => void }) {
  const { t } = useTranslation();
  const a = t.vault.connector_attention;
  const items = useConnectorAttention();

  // Lazily fetch CLI specs the first time a CLI-sourced item appears, so the
  // row can show the spec's login instruction (e.g. "Run `gcloud auth login`").
  const [cliSpecs, setCliSpecs] = useState<CliSpecInfo[] | null>(null);
  const hasCliItem = items.some((i) => i.kind === 'cli_expired');
  useEffect(() => {
    if (!hasCliItem || cliSpecs !== null) return;
    listCliSpecs().then(setCliSpecs).catch((e) => {
      silentCatch('ConnectorAttentionList:listCliSpecs')(e);
      setCliSpecs([]);
    });
  }, [hasCliItem, cliSpecs]);

  // An armed reconnect (`autoReconnectCredentialId`) is consumed by the row of
  // its credential. When the credential is loaded but needs no attention, no
  // row will ever consume it: drop it, so it cannot fire on a LATER revocation.
  const armedId = useVaultStore((s) => s.autoReconnectCredentialId);
  const armedIsLoaded = useVaultStore((s) => armedId !== null && s.credentials.some((c) => c.id === armedId));
  const armedHasRow = armedId !== null && items.some((i) => i.credentialId === armedId);
  useEffect(() => {
    if (armedIsLoaded && !armedHasRow) useVaultStore.getState().setAutoReconnectCredentialId(null);
  }, [armedIsLoaded, armedHasRow]);

  if (items.length === 0) return null;

  const retryCliCapture = async (item: ConnectorAttentionItem) => {
    try {
      await refreshCredentialCliNow(item.credentialId);
      useToastStore.getState().addToast(a.retry_success, 'success', 4000);
      await useVaultStore.getState().fetchCredentials({ force: true });
    } catch (err) {
      toastCatch('ConnectorAttentionList:retryCliCapture')(err);
    }
  };

  return (
    <section
      aria-label={a.title}
      data-testid="connector-attention-list"
      className="mb-3 rounded-card border border-status-warning/20 bg-surface-1 overflow-hidden"
    >
      <header className="flex items-center gap-2 px-4 py-2.5 border-b border-hair">
        <AlertTriangle className={`w-4 h-4 shrink-0 ${STATUS_PALETTE.warning.text}`} />
        <h3 className="typo-title">{a.title}</h3>
        <span className={`ml-1 px-1.5 rounded-full typo-label tabular-nums ${STATUS_PALETTE.warning.bg} ${STATUS_PALETTE.warning.text}`}>
          {items.length}
        </span>
        <span className="ml-auto typo-caption text-foreground">{a.subtitle}</span>
      </header>
      <ul className="divide-y divide-primary/5">
        {items.map((item) => (
          <ConnectorAttentionRow
            key={item.credentialId}
            item={item}
            cliSpec={item.kind === 'cli_expired'
              ? cliSpecs?.find((s) => s.service_type === item.serviceType) ?? null
              : null}
            onOpen={onOpen}
            onRetryCli={retryCliCapture}
          />
        ))}
      </ul>
    </section>
  );
}
