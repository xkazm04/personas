import { BaseModal } from '@/lib/ui/BaseModal';
import { useTranslation } from '@/i18n/useTranslation';
import { canArm } from '../model/keymap';
import type { StandupView } from '../model/types';
import { Figs, Press } from './prims';

/** Marks the confirm's Arm press: the page keymap routes Enter to "arm" only from here or from no control. */
export const ARM_CONFIRM_ATTR = 'data-standup-arm-confirm';

/**
 * The go-gate's second key. Arming amends charters, queues the night's runs and
 * lets the autopilot approve delegated worker requests: the one irreversible
 * press on the page. G (or the footer press) opens this; Enter arms; Escape
 * cancels. It states the plan in figures, including how many cards are still
 * proposed and will stay off.
 *
 * Built on BaseModal rather than `feedback/ConfirmDialog`: ConfirmDialog puts
 * Cancel first and BaseModal focuses the first control, so Enter would cancel
 * - the opposite of the page's "G then Enter". Here Arm is first in the DOM
 * (it takes the initial focus) and is drawn on the right.
 */
export function ArmConfirm({ view, open, busy, onArm, onCancel }: {
  view: StandupView;
  open: boolean;
  busy: boolean;
  onArm: () => void;
  onCancel: () => void;
}) {
  const { t, tx } = useTranslation();
  const s = t.athena.standup.arm_confirm;
  const armable = canArm(view);
  const proposed = view.counts.proposed;
  return (
    <BaseModal
      isOpen={open}
      onClose={onCancel}
      titleId="standup-arm-confirm"
      size="sm"
      panelClassName="rounded-modal border border-hair bg-surface-1 shadow-elevation-3 p-4"
      portal
    >
      <div data-testid="standup-arm-confirm">
        <h2 id="standup-arm-confirm" className="typo-section-title mb-2">{tx(s.title, { n: view.revision })}</h2>
        {armable ? (
          <div className="space-y-2 mb-4">
            <p className="typo-body text-ink-1">
              <Figs text={tx(s.plan, { directions: view.plannedDirections, runs: view.plannedRuns })} />
            </p>
            <p className="typo-body text-ink-1">
              {proposed > 0 ? <Figs text={tx(s.proposed, { n: proposed })} /> : s.all_decided}
            </p>
            <p className="typo-body text-ink-2">{s.effect}</p>
          </div>
        ) : (
          <p className="typo-body text-ink-1 mb-4">{s.nothing}</p>
        )}
        {/* Arm first in the DOM so it takes the initial focus; row-reverse draws it on the right. */}
        <div className="flex flex-row-reverse items-center justify-start gap-2">
          {armable && (
            <Press tone="solid" k="↵" busy={busy} onClick={onArm} data-testid="standup-arm-confirm-go" data-standup-arm-confirm="">
              {s.confirm}
            </Press>
          )}
          <Press tone="ghost" k="Esc" onClick={onCancel}>{t.common.cancel}</Press>
        </div>
      </div>
    </BaseModal>
  );
}
