import { useId, useState } from 'react';
import type { RotationStatus } from '@/api/vault/rotation';
import { listRotationPolicies, updateRotationPolicy } from '@/api/vault/rotation';
import { AccessibleToggle } from '@/features/shared/components/forms/AccessibleToggle';
import { useTranslation } from '@/i18n/useTranslation';
import { extractMessage } from '@/lib/silentCatch';

interface RotationAnomalyToggleProps {
  credentialId: string;
  rotationStatus: RotationStatus;
  onRefresh: () => Promise<void>;
  onError: (message: string | null) => void;
}

/**
 * The per-policy consent for anomaly-driven rotation. Off by default: an
 * anomaly then only notifies. On: the remediation executor may rotate this
 * credential unattended, and History records it as an automatic rotation.
 */
export function RotationAnomalyToggle({ credentialId, rotationStatus, onRefresh, onError }: RotationAnomalyToggleProps) {
  const { t, tx } = useTranslation();
  const r = t.vault.rotation_section;
  const hintId = useId();
  const [busy, setBusy] = useState(false);
  const checked = rotationStatus.auto_rotate_on_anomaly;

  const toggle = async () => {
    setBusy(true);
    onError(null);
    try {
      const policies = await listRotationPolicies(credentialId);
      // One at a time: a credential holds one or two policies.
      for (const p of policies) {
        await updateRotationPolicy(p.id, { auto_rotate_on_anomaly: !checked });
      }
      await onRefresh();
    } catch (err) {
      onError(tx(r.auto_rotate_on_anomaly_failed, { error: extractMessage(err) }));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex items-center gap-2">
      <AccessibleToggle
        checked={checked}
        onChange={() => void toggle()}
        label={r.auto_rotate_on_anomaly}
        disabled={busy}
        size="sm"
        aria-describedby={hintId}
        data-testid="rotation-anomaly-auto-rotate-toggle"
      />
      <div className="typo-body">
        <span className="text-foreground">{r.auto_rotate_on_anomaly}</span>
        <span id={hintId} className="block typo-caption text-ink-2">{r.auto_rotate_on_anomaly_hint}</span>
      </div>
    </div>
  );
}
