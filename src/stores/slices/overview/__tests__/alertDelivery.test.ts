/**
 * ONE evaluator decides whether an alert rule fires: the Rust loop
 * (alert_evaluator.rs, 1-day window scoped to the rule's persona). The client
 * used to evaluate the same rules over an 8-day fleet-wide window, at mount,
 * 30 s before the server's first pass, and its persisted fire muted the
 * server's alert for an hour. These tests pin that the client only DELIVERS
 * what the server fired.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { renderHook, act } from '@testing-library/react';
import type { AlertRule } from '@/lib/bindings/AlertRule';
import type { FiredAlert } from '@/lib/bindings/FiredAlert';

const api = vi.hoisted(() => ({
  listAlertRules: vi.fn(),
  listFiredAlerts: vi.fn(),
  createFiredAlert: vi.fn(),
  getOverviewBundle: vi.fn(),
}));

vi.mock('@/api/overview/observability', async (importOriginal) => {
  const real = await importOriginal<Record<string, unknown>>();
  return { ...real, ...api };
});

import { useOverviewStore } from '@/stores/overviewStore';
import { useGlobalAlertEvaluator } from '@/features/overview/sub_observability/libs/useGlobalAlertEvaluator';

// A persona-scoped cost rule whose 1-day persona value is under the threshold
// while the 8-day fleet total the old client loop read is far over it.
const RULE: AlertRule = {
  id: 'r1', name: 'Agent A spend', metric: 'cost', operator: '>', threshold: 5, severity: 'warning',
  persona_id: 'persona-a', enabled: true, created_at: '2026-10-01T00:00:00Z', updated_at: '2026-10-01T00:00:00Z',
};

const FLEET_8_DAY_BUNDLE = {
  metricsSummary: { totalExecutions: 900, successfulExecutions: 800, failedExecutions: 100, totalCostUsd: 250 },
  metricsChartData: { chart_points: [{ cost: 30 }, { cost: 31 }, { cost: 32 }] },
};

function fired(id: string, firedAt: string, dismissed = false): FiredAlert {
  return {
    id, rule_id: 'r1', rule_name: 'Agent A spend', metric: 'cost', severity: 'warning',
    message: 'Cost is $6.00 (threshold: > $5)', value: 6, threshold: 5, persona_id: 'persona-a',
    fired_at: firedAt, dismissed,
  };
}

async function tick() {
  const hook = renderHook(() => useGlobalAlertEvaluator());
  // The mount tick is async (history read, then delivery).
  await act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve(); });
  hook.unmount();
}

beforeEach(() => {
  for (const fn of Object.values(api)) fn.mockReset();
  api.listAlertRules.mockResolvedValue([RULE]);
  api.listFiredAlerts.mockResolvedValue([]);
  api.createFiredAlert.mockResolvedValue(undefined);
  api.getOverviewBundle.mockResolvedValue(FLEET_8_DAY_BUNDLE);
  useOverviewStore.setState({
    alertRules: [RULE],
    alertHistory: [],
    activeToasts: [],
    _toastedAlertIds: new Set<string>(),
    _alertSessionStartedAt: Date.parse('2026-12-08T10:00:00Z'),
    _alertRulesFetchedAt: 0,
    _alertHistoryFetchedAt: 0,
  });
});

describe('client alert loop defers to the server evaluator', () => {
  it('never fires an alert of its own, whatever window the fleet total covers', async () => {
    await tick();
    expect(api.createFiredAlert).not.toHaveBeenCalled();
    expect(useOverviewStore.getState().activeToasts).toEqual([]);
  });

  it('exposes no client-side rule evaluator a view could call', () => {
    expect('evaluateAlertRules' in useOverviewStore.getState()).toBe(false);
  });

  it('turns a server-fired alert into a toast within one tick', async () => {
    api.listFiredAlerts.mockResolvedValue([fired('fa-1', '2026-12-08T10:05:00Z')]);
    await tick();
    expect(useOverviewStore.getState().activeToasts.map((a) => a.id)).toEqual(['fa-1']);
    expect(useOverviewStore.getState().alertEvalHealth.lastError).toBeNull();
  });

  it('does not toast the same fired alert twice across two ticks', async () => {
    api.listFiredAlerts.mockResolvedValue([fired('fa-1', '2026-12-08T10:05:00Z')]);
    await tick();
    await tick();
    expect(useOverviewStore.getState().activeToasts.map((a) => a.id)).toEqual(['fa-1']);
  });

  it('does not toast alerts fired before this session, or dismissed ones', async () => {
    api.listFiredAlerts.mockResolvedValue([
      fired('fa-new-dismissed', '2026-12-08T10:06:00Z', true),
      fired('fa-old', '2026-12-08T09:00:00Z'),
    ]);
    await tick();
    expect(useOverviewStore.getState().activeToasts).toEqual([]);
  });

  it('reports a failed history read as a failed delivery pass, not as all clear', async () => {
    api.listFiredAlerts.mockRejectedValue({ error: 'database is locked', kind: 'Database' });
    await tick();
    expect(useOverviewStore.getState().alertEvalHealth.lastError).toBeTruthy();
    expect(useOverviewStore.getState().activeToasts).toEqual([]);
  });
});
