/**
 * Remediation Action Executor
 *
 * Executes remediation actions dispatched by the remediation bus:
 *   - auto_rotate: calls rotateCredentialOnAnomaly(), which rotates only when
 *     the credential's rotation policy opted in (off by default) and records
 *     the rotation as automatic; otherwise the paired notify action stands
 *   - auto_disable: disables the rotation policy via updateRotationPolicy()
 *   - notify_*: fires OS notification + credential alert in the alert system
 *   - backoff: logs only (backoff is handled at the engine/scheduler level)
 *
 * Each action is idempotent and updates the bus event outcome on completion.
 */

import { rotateCredentialOnAnomaly, listRotationPolicies, updateRotationPolicy } from '@/api/vault/rotation';
import { sendOsNotification } from '@/lib/utils/platform/osNotification';
import { remediationBus, type RemediationEvent, type RemediationAction } from './remediationBus';
import { extractMessage } from '@/lib/silentCatch';
import { getActiveTranslations, interpolate as tx, preloadSectionsAsync } from '@/i18n/useTranslation';
import { useI18nStore } from '@/stores/i18nStore';
import { useVaultStore } from '@/stores/vaultStore';

/**
 * The notification copy, after its section has landed. `vault` is lazy since
 * 2026-10-25 (it left the eager English core), and remediation can fire before
 * the idle background load has brought it in; an unloaded section resolves to
 * blanks, which would send an OS notification with an empty title.
 */
async function remediationCopy() {
  await preloadSectionsAsync(useI18nStore.getState().language, ['vault']);
  return getActiveTranslations().vault.remediation_notify;
}

// The rotation IPC rejects with a serialized AppError OBJECT, never an Error:
// `err instanceof Error` turned every refusal into the bare fallback, so the
// OS notification and the outcome log never carried the backend's reason.
function reasonOf(err: unknown, fallback: string): string {
  return extractMessage(err) || fallback;
}

/** The backend's consent gate refusal (typed `kind`, never message text). */
function isNotOptedIn(err: unknown): boolean {
  return typeof err === 'object' && err !== null && (err as { kind?: unknown }).kind === 'forbidden';
}

// -- Action Handlers -------------------------------------------------

async function executeAutoRotate(event: RemediationEvent): Promise<void> {
  try {
    const detail = await rotateCredentialOnAnomaly(event.credentialId, event.reason);
    remediationBus.updateOutcome(event.id, 'success', detail);
    // The store's rotation status was stale after an automatic rotation: the
    // executor calls the API module, not the store action that refreshes it.
    await useVaultStore.getState().fetchRotationStatus(event.credentialId);
  } catch (err) {
    const message = reasonOf(err, 'Rotation failed');
    if (isNotOptedIn(err)) {
      // The policy has not opted in to anomaly rotation: nothing was rotated.
      // The notify action dispatched beside this one is what tells the person.
      remediationBus.updateOutcome(event.id, 'skipped', message);
      return;
    }
    remediationBus.updateOutcome(event.id, 'failed', message);
    // Rotation failure triggers a notification
    const rn = await remediationCopy();
    void sendOsNotification(rn.rotation_failed_title, `${event.credentialName}: ${message}`);
  }
}

async function executeAutoDisable(event: RemediationEvent): Promise<void> {
  try {
    const policies = await listRotationPolicies(event.credentialId);
    const enabledPolicies = policies.filter((p) => p.enabled);

    if (enabledPolicies.length === 0) {
      remediationBus.updateOutcome(event.id, 'skipped', 'No enabled policies to disable');
      return;
    }

    for (const policy of enabledPolicies) {
      await updateRotationPolicy(policy.id, { enabled: false, rotation_interval_days: null });
    }

    remediationBus.updateOutcome(
      event.id,
      'success',
      `Disabled ${enabledPolicies.length} rotation ${enabledPolicies.length === 1 ? 'policy' : 'policies'}`,
    );

    const rn = await remediationCopy();
    void sendOsNotification(rn.auto_disabled_title, tx(rn.auto_disabled_body, { name: event.credentialName }));
  } catch (err) {
    const message = reasonOf(err, 'Disable failed');
    remediationBus.updateOutcome(event.id, 'failed', message);
  }
}

async function executeNotify(event: RemediationEvent): Promise<void> {
  const severity = event.action === 'notify_critical' ? 'Critical' : 'Warning';
  const rn = await remediationCopy();
  const title = event.action === 'notify_drift'
    ? rn.drift_title
    : event.action === 'notify_critical' ? rn.critical_title : rn.warning_title;

  void sendOsNotification(title, `${event.credentialName}: ${event.reason}`);
  remediationBus.updateOutcome(event.id, 'success', `${severity} notification sent`);
}

function executeBackoff(event: RemediationEvent): void {
  // Backoff is handled at the engine/scheduler level (Rust).
  // We just log it for visibility.
  remediationBus.updateOutcome(event.id, 'success', 'Backoff signal recorded');
}

// -- Executor Dispatch -----------------------------------------------

const ACTION_HANDLERS: Record<RemediationAction, (event: RemediationEvent) => void | Promise<void>> = {
  auto_rotate: executeAutoRotate,
  auto_disable: executeAutoDisable,
  notify_drift: executeNotify,
  notify_degraded: executeNotify,
  notify_critical: executeNotify,
  backoff: executeBackoff,
};

/**
 * Execute a remediation event's action.
 * Called by the evaluator hook after dispatching an event through the bus.
 */
export async function executeRemediationAction(event: RemediationEvent): Promise<void> {
  const handler = ACTION_HANDLERS[event.action];
  if (!handler) {
    remediationBus.updateOutcome(event.id, 'skipped', `Unknown action: ${event.action}`);
    return;
  }

  try {
    await handler(event);
  } catch (err) {
    remediationBus.updateOutcome(
      event.id,
      'failed',
      reasonOf(err, 'Execution error'),
    );
  }
}
