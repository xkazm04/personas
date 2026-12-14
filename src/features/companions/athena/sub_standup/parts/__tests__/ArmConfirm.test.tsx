import { describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';

import en from '@/i18n/locales/en.json';

// The real strings first, then the confirm's keys (reported to the Director,
// not yet in en.json) with their exact English.
const ARM_CONFIRM = {
  title: 'Arm revision {n}?',
  plan: '{directions} directions and {runs} runs tonight.',
  proposed: '{n} cards are still proposed and stay off tonight.',
  all_decided: 'Every card is decided.',
  effect: 'Arming updates charters, queues the runs and lets the autopilot approve delegated worker requests. It cannot be undone.',
  nothing: 'Nothing is decided yet, so there is nothing to arm.',
  confirm: 'Arm',
};
const t = { ...en, athena: { ...en.athena, standup: { ...en.athena.standup, arm_confirm: ARM_CONFIRM } } };
const tx = (tpl: string, vars: Record<string, string | number>) =>
  tpl.replace(/\{(\w+)\}/g, (_m, k: string) => String(vars[k] ?? `{${k}}`));
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({ t, tx, language: 'en' }),
  getActiveTranslations: () => t,
}));

import { buildFixture } from '../../fixture/standupFixture';
import { buildView } from '../../model/buildView';
import type { StandupView } from '../../model/types';
import { ArmConfirm } from '../ArmConfirm';

const decide = buildView(buildFixture('decide'));

describe('the arm confirm states the plan in figures', () => {
  it('names the directions, the runs and how many cards are still proposed', () => {
    render(<ArmConfirm view={decide} open busy={false} onArm={vi.fn()} onCancel={vi.fn()} />);
    const box = screen.getByTestId('standup-arm-confirm');
    expect(box.textContent).toContain(`${decide.plannedDirections} directions and ${decide.plannedRuns} runs tonight.`);
    expect(box.textContent).toContain(`${decide.counts.proposed} cards are still proposed`);
  });

  it('puts Arm first so it takes the initial focus (Enter arms), and Cancel cancels', () => {
    const onArm = vi.fn();
    const onCancel = vi.fn();
    render(<ArmConfirm view={decide} open busy={false} onArm={onArm} onCancel={onCancel} />);
    const buttons = screen.getByTestId('standup-arm-confirm').querySelectorAll('button');
    expect(buttons[0]).toBe(screen.getByTestId('standup-arm-confirm-go'));
    expect(buttons[0]!.hasAttribute('data-standup-arm-confirm')).toBe(true);
    fireEvent.click(buttons[1]!);
    expect(onCancel).toHaveBeenCalledTimes(1);
    expect(onArm).not.toHaveBeenCalled();
    fireEvent.click(buttons[0]!);
    expect(onArm).toHaveBeenCalledTimes(1);
  });

  it('with nothing decided it says so and offers no Arm press', () => {
    const empty: StandupView = { ...decide, plannedDirections: 0, plannedRuns: 0 };
    render(<ArmConfirm view={empty} open busy={false} onArm={vi.fn()} onCancel={vi.fn()} />);
    expect(screen.getByTestId('standup-arm-confirm').textContent).toContain(ARM_CONFIRM.nothing);
    expect(screen.queryByTestId('standup-arm-confirm-go')).toBeNull();
  });
});
