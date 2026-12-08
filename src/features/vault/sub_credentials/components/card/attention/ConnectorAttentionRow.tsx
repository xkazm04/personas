import { AlertTriangle, ChevronRight, KeyRound, RefreshCw, Terminal, UserCheck } from 'lucide-react';
import { useTranslation } from '@/i18n/useTranslation';
import type { CliSpecInfo } from '@/api/auth/cliCapture';
import { STATUS_PALETTE, type StatusToken } from '@/lib/design/statusTokens';
import AsyncButton from '@/features/shared/components/buttons/AsyncButton';
import Button from '@/features/shared/components/buttons/Button';
import { ATTENTION_REASON_KEY, type ConnectorAttentionItem, type ConnectorAttentionKind } from '@/lib/credentials/connectorAttention';
import { useBoundGoogleReconnect } from './useBoundGoogleReconnect';

const KIND_TONE: Record<ConnectorAttentionKind, StatusToken> = {
  reauth: STATUS_PALETTE.error,
  cli_expired: STATUS_PALETTE.warning,
  healthcheck_failed: STATUS_PALETTE.warning,
};

const KIND_ICON: Record<ConnectorAttentionKind, typeof AlertTriangle> = {
  reauth: KeyRound,
  cli_expired: Terminal,
  healthcheck_failed: AlertTriangle,
};

interface ConnectorAttentionRowProps {
  item: ConnectorAttentionItem;
  /** CLI spec for a `cli_expired` item: carries the login instruction. */
  cliSpec: CliSpecInfo | null;
  onOpen: (credentialId: string) => void;
  onRetryCli: (item: ConnectorAttentionItem) => Promise<void>;
}

/**
 * One connector in the attention list. A revoked Google OAuth grant
 * reconnects IN PLACE, bound to the same account (`useBoundGoogleReconnect`);
 * every other item opens the credential, or retries a CLI capture.
 */
export function ConnectorAttentionRow({ item, cliSpec, onOpen, onRetryCli }: ConnectorAttentionRowProps) {
  const { t, tx } = useTranslation();
  const a = t.vault.connector_attention;
  const bound = useBoundGoogleReconnect(item);
  const tone = KIND_TONE[item.kind];
  const Icon = KIND_ICON[item.kind];

  return (
    <li
      data-testid="connector-attention-row"
      className="flex items-start gap-3 px-4 py-2.5"
    >
      <span className={`mt-0.5 shrink-0 p-1 rounded-interactive ${tone.bg}`}>
        <Icon className={`w-3.5 h-3.5 ${tone.text}`} />
      </span>
      <div className="min-w-0 flex-1">
        <div className="flex items-baseline gap-2 min-w-0">
          <span className="typo-card-label truncate">{item.credentialName}</span>
          <span className="typo-caption text-foreground truncate">{item.serviceType}</span>
        </div>
        <div className={`typo-caption ${tone.text}`}>{a[ATTENTION_REASON_KEY[item.kind]]}</div>
        {item.detail && (
          <div className="typo-caption text-foreground break-words line-clamp-2">{item.detail}</div>
        )}
        {cliSpec && <div className="typo-caption text-foreground">{cliSpec.auth_instruction}</div>}
        {bound.canReconnectInPlace && (
          <>
            <div className="flex items-center gap-1.5 typo-caption text-foreground">
              <UserCheck className="w-3 h-3 shrink-0" aria-hidden="true" />
              <span data-testid="reauth-account-line">
                {item.accountEmail ? tx(a.signed_in_as, { email: item.accountEmail }) : a.account_not_recorded}
              </span>
            </div>
            {/* Mounted empty so a refusal is ANNOUNCED when it arrives (a
                region born with its message is not read out). */}
            <div role="status" className={`typo-caption ${STATUS_PALETTE.error.text}`} data-testid="reauth-row-error">
              {bound.rowError}
            </div>
          </>
        )}
      </div>
      <div className="shrink-0 self-center flex items-center gap-1.5">
        {item.kind === 'cli_expired' ? (
          <AsyncButton
            size="xs"
            variant="secondary"
            icon={<RefreshCw className="w-3 h-3" />}
            className="whitespace-nowrap"
            onClick={() => onRetryCli(item)}
          >
            {a.retry_capture}
          </AsyncButton>
        ) : (
          <>
            {bound.canReconnectInPlace && (
              <AsyncButton
                size="xs"
                variant="primary"
                icon={<RefreshCw className="w-3 h-3" />}
                isLoading={bound.busy}
                loadingText={a.reconnecting}
                className="whitespace-nowrap"
                onClick={bound.reconnect}
                data-testid="reauth-reconnect-now"
              >
                {a.reconnect_now}
              </AsyncButton>
            )}
            <Button
              size="xs"
              variant="secondary"
              iconRight={<ChevronRight className="w-3 h-3" />}
              className="whitespace-nowrap"
              onClick={() => onOpen(item.credentialId)}
              data-testid="reauth-reconnect"
              aria-label={tx(a.open_aria, { name: item.credentialName })}
            >
              {bound.canReconnectInPlace ? a.open_in_vault : item.kind === 'reauth' ? a.reconnect : a.review}
            </Button>
          </>
        )}
      </div>
    </li>
  );
}
