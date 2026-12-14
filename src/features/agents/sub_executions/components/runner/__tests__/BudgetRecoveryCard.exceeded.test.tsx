import { describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';
import { create } from 'zustand';

vi.mock('@/api/overview/observability', () => ({
  getAllMonthlySpend: vi.fn(async () => ({ items: [] })),
}));

import { BudgetRecoveryCard } from '../BudgetRecoveryCard';
import {
  createBudgetEnforcementSlice,
  type BudgetEnforcementSlice,
  type PersonaBudgetState,
} from '@/stores/slices/agents/budgetEnforcementSlice';
import type { StateCreator } from 'zustand';

/**
 * An over-budget agent: the backend's `execute_persona` refuses every run
 * whose monthly spend has reached the budget and takes no override. So no
 * control on the runner may lead to such a run - the only way forward is
 * raising the budget. The stale-data override is a different case (the
 * client cannot tell; the server gate decides on fresh numbers) and stays.
 */

const exceeded: PersonaBudgetState = {
  personaId: 'p1', name: 'Agent', spend: 12, maxBudget: 10, ratio: 1.2, status: 'exceeded',
};

function makeSlice() {
  // The slice reads and writes only its own fields; the wider AgentStore
  // type is the StateCreator's declared host, not something it touches.
  return create<BudgetEnforcementSlice>()(
    createBudgetEnforcementSlice as unknown as StateCreator<BudgetEnforcementSlice>,
  );
}

describe('over-budget runner', () => {
  it('offers no run override on the exceeded card, only raising the budget', () => {
    render(
      <BudgetRecoveryCard
        budgetStatus="exceeded"
        budgetEntry={exceeded}
        isBudgetBlocked
        onOverrideStale={() => undefined}
      />,
    );
    const buttons = screen.getAllByRole('button');
    expect(buttons).toHaveLength(1);
    expect(screen.queryByTestId('runner-budget-override')).toBeNull();
  });

  it('keeps an exceeded persona blocked: the slice exposes no override for it', () => {
    const store = makeSlice();
    store.setState({ budgetSpendMap: new Map([['p1', exceeded]]), budgetLastFetchedAt: Date.now(), budgetStale: false });
    expect(store.getState().isBudgetBlocked('p1')).toBe(true);
    expect('overrideBudgetPause' in store.getState()).toBe(false);
    // The stale override does not unblock an exceeded persona either.
    store.getState().overrideStaleBudget('p1');
    expect(store.getState().isBudgetBlocked('p1')).toBe(true);
  });

  it('still lets the stale-data override through', () => {
    const store = makeSlice();
    store.setState({ budgetStale: true });
    expect(store.getState().isBudgetBlocked('p1')).toBe(true);
    store.getState().overrideStaleBudget('p1');
    expect(store.getState().isBudgetBlocked('p1')).toBe(false);
  });

  it('the stale card still renders its run-anyway press', () => {
    const onOverrideStale = vi.fn();
    render(
      <BudgetRecoveryCard budgetStatus="stale" budgetEntry={undefined} isBudgetBlocked onOverrideStale={onOverrideStale} />,
    );
    fireEvent.click(screen.getByRole('button'));
    expect(onOverrideStale).toHaveBeenCalledTimes(1);
  });
});
