import { useState, useCallback } from 'react';
import { Eye, EyeOff, Copy, CheckCircle2, RefreshCw } from 'lucide-react';
import { TriggerFieldGroup } from './TriggerFieldGroup';
import { useTranslation } from '@/i18n/useTranslation';
import { useCopyToClipboard } from '@/hooks/utility/interaction/useCopyToClipboard';
import Button from '@/features/shared/components/buttons/Button';
import { Tooltip } from '@/features/shared/components/display/Tooltip';
import { OptionChip } from '@/features/shared/components/forms/OptionChip';
import type { AuthorPolicy } from '@/lib/utils/platform/triggerConstants';

const POLICY_MODES = ['owner', 'listed', 'anyone'] as const;
type PolicyMode = (typeof POLICY_MODES)[number];

function draftToPolicy(mode: PolicyMode, logins: string): AuthorPolicy {
  if (mode === 'listed') return { mode, logins: logins.split(',').map((s) => s.trim()).filter(Boolean) };
  return { mode };
}

function samePolicy(a: AuthorPolicy, b: AuthorPolicy): boolean {
  if (a.mode !== b.mode) return false;
  if (a.mode !== 'listed' || b.mode !== 'listed') return true;
  const norm = (l: string[]) => l.map((s) => s.toLowerCase()).join(',');
  return norm(a.logins) === norm(b.logins);
}

export interface AuthorPolicyFieldProps {
  /** The policy stored on the trigger now. */
  policy: AuthorPolicy;
  /** Persist a new policy. */
  onSave: (policy: AuthorPolicy) => void | Promise<void>;
}

/**
 * Who may wake a webhook trigger from a signed GitHub/GitLab delivery. Edits a
 * draft and saves explicitly, so switching to "Listed people" never writes an
 * empty list (which the engine reads as "nobody") on the way to typing one.
 */
export function AuthorPolicyField({ policy, onSave }: AuthorPolicyFieldProps) {
  const { t } = useTranslation();
  const g = t.triggers.author_gate;
  const [mode, setMode] = useState<PolicyMode>(policy.mode);
  const [logins, setLogins] = useState(policy.mode === 'listed' ? policy.logins.join(', ') : '');
  const draft = draftToPolicy(mode, logins);
  const dirty = !samePolicy(draft, policy);
  const labels: Record<PolicyMode, string> = { owner: g.mode_owner, listed: g.mode_listed, anyone: g.mode_anyone };

  return (
    <TriggerFieldGroup label={g.label} helpText={g.help}>
      <div role="radiogroup" aria-label={g.label} className="flex flex-wrap items-center gap-1.5">
        {POLICY_MODES.map((id) => (
          <OptionChip key={id} role="radio" selected={mode === id} onSelect={() => setMode(id)}>
            {labels[id]}
          </OptionChip>
        ))}
      </div>
      {mode === 'listed' && (
        <input
          type="text"
          value={logins}
          onChange={(e) => setLogins(e.target.value)}
          placeholder={g.logins_placeholder}
          aria-label={g.mode_listed}
          className="w-full px-3 py-2 bg-background/50 border border-hair rounded-modal text-ink-1 placeholder-ink-3 focus-ring focus-visible:border-primary/40 typo-code"
        />
      )}
      {draft.mode === 'listed' && draft.logins.length === 0 && (
        <p className="typo-body text-status-warning">{g.listed_empty}</p>
      )}
      {dirty && (
        <Button type="button" variant="secondary" size="sm" onClick={() => void onSave(draft)}>
          {g.save}
        </Button>
      )}
    </TriggerFieldGroup>
  );
}

export interface WebhookConfigProps {
  hmacSecret: string;
  setHmacSecret: (v: string) => void;
}

export function WebhookConfig({ hmacSecret, setHmacSecret }: WebhookConfigProps) {
  const { t } = useTranslation();
  const [showHmacSecret, setShowHmacSecret] = useState(false);
  const { copied: copiedHmac, copy } = useCopyToClipboard();

  const generateSecret = useCallback(() => {
    const bytes = new Uint8Array(32);
    crypto.getRandomValues(bytes);
    setHmacSecret(Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join(''));
    setShowHmacSecret(true);
  }, [setHmacSecret]);

  const copyHmacSecret = () => {
    if (!hmacSecret) return;
    copy(hmacSecret);
  };

  return (
    <div className="space-y-3">
      <TriggerFieldGroup
        label={t.triggers.hmac_secret_label}
        helpText={t.triggers.hmac_help}
      >
        <div className="relative flex items-center gap-1.5">
          <div className="relative flex-1">
            <input
              type={showHmacSecret ? 'text' : 'password'}
              value={hmacSecret}
              onChange={(e) => setHmacSecret(e.target.value)}
              placeholder={t.triggers.auto_generated_hint}
              className={`w-full px-3 py-2 pr-10 bg-background/50 border border-hair rounded-modal text-ink-1 placeholder-ink-3 focus-ring focus-visible:border-primary/40 transition-all ${showHmacSecret ? 'typo-code' : ''}`}
            />
            <Tooltip content={showHmacSecret ? t.triggers.hide_secret : t.triggers.show_secret}><Button variant="ghost" size="icon-xs" aria-label={showHmacSecret ? t.triggers.hide_secret : t.triggers.show_secret} onClick={() => setShowHmacSecret(!showHmacSecret)} className="absolute right-2.5 top-1/2 -translate-y-1/2">
              {showHmacSecret ? (
                <EyeOff className="w-4 h-4" />
              ) : (
                <Eye className="w-4 h-4" />
              )}
            </Button></Tooltip>
          </div>
          <Button aria-label={t.triggers.generate_secret}
            type="button"
            onClick={generateSecret}
            tooltip={t.triggers.generate_secret}
            variant="secondary"
            size="icon-sm"
            className="flex-shrink-0"
            icon={<RefreshCw className="w-4 h-4" />}
          />
          {hmacSecret && (
            <Tooltip content={copiedHmac ? t.common.copied : t.common.copy}><Button
  type="button"
  onClick={copyHmacSecret}
  variant={copiedHmac ? 'secondary' : 'ghost'}
  size="icon-sm"
  className="flex-shrink-0"
  icon={copiedHmac ? (
                <CheckCircle2 className="w-4 h-4" />
              ) : (
                <Copy className="w-4 h-4" />
              )}
/></Tooltip>
          )}
        </div>
      </TriggerFieldGroup>
      <div className="p-3 bg-background/30 rounded-modal border border-hair">
        <p className="typo-body text-ink-1">{t.triggers.webhook_url_note}</p>
      </div>
    </div>
  );
}
