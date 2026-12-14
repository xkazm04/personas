/**
 * The Home decisions panel reads the Decision Center roster: its count is the
 * lanes' total (Breach + Sign + Accept + Talk), named only once the first
 * lanes read settled; its rows are the roster's items in the roster's order,
 * and a verdict in its drawer writes through the roster's own `decide`.
 */
import { describe, expect, it, vi, beforeEach } from 'vitest';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';

import type { DecisionItem } from '@/features/decision-center/model/decisionModel';
import {
  approvalToDecision,
  incidentToDecision,
} from '@/features/decision-center/roster/decisionAdapters';
import { DEFAULT_DECISION_COPY } from '@/features/decision-center/roster/decisionCopy';
import { approvalRow, incidentRow, item } from '@/features/decision-center/__tests__/rosterFixtures';

const roster = {
  items: [] as DecisionItem[],
  total: 0,
  laneTotal: null as number | null,
  errors: {} as Record<string, string>,
  loading: false,
  decide: vi.fn(async () => undefined),
  refresh: vi.fn(),
};
const useDecisionRoster = vi.fn((_options: unknown) => roster);

vi.mock('@/features/decision-center/useDecisionRoster', () => ({
  useDecisionRoster: (options: unknown) => useDecisionRoster(options),
}));

import en from '@/i18n/locales/en.json';
import { DecisionsPanelWidget } from '../DecisionsPanelWidget';

const c = DEFAULT_DECISION_COPY;
const incident = incidentToDecision(incidentRow({ severity: 'critical' }), c);
const approval = approvalToDecision(approvalRow(), 'low', c);
const question = item({ id: 'question:q-1', kind: 'question', title: 'Which region?' });

beforeEach(() => {
  vi.clearAllMocks();
  roster.items = [incident, approval];
  roster.total = 12;
  roster.laneTotal = 9;
  roster.errors = {};
  roster.loading = false;
});

describe('DecisionsPanelWidget', () => {
  it('loads every chip and shows the roster rows against the lanes total', () => {
    render(<DecisionsPanelWidget />);

    expect(useDecisionRoster).toHaveBeenCalledWith({ load: 'all' });
    const table = screen.getByTestId('cockpit-decisions-panel-table');
    expect(within(table).getByText(incident.title)).toBeTruthy();
    expect(within(table).getByText(approval.title)).toBeTruthy();
    // Two rows of the lanes' nine: the count says so rather than "2".
    expect(screen.getByTestId('cockpit-widget-decisions_panel').textContent).toContain('2');
    expect(screen.getByTestId('cockpit-widget-decisions_panel').textContent).toContain('9');
  });

  it('names no count before the first lanes read settles, never the roster total', () => {
    roster.laneTotal = null;

    render(<DecisionsPanelWidget />);

    const head = screen.getByTestId('cockpit-widget-decisions_panel').querySelector('.k-count');
    // No count at all: neither the roster's 12 nor a guessed 0.
    expect(head).toBeNull();
  });

  it('writes a drawer verdict through the roster\'s decide', async () => {
    render(<DecisionsPanelWidget />);

    fireEvent.click(screen.getByText(approval.title));
    fireEvent.click(await screen.findByRole('button', { name: approval.verdictLabels.accept }));

    await waitFor(() =>
      expect(roster.decide).toHaveBeenCalledWith({ item: approval, verdict: 'accept', reason: undefined }),
    );
  });

  it('offers no verdict on a build question — it is answered in the hub', async () => {
    roster.items = [question];
    render(<DecisionsPanelWidget />);

    fireEvent.click(screen.getByText(question.title));

    await screen.findByRole('dialog');
    expect(screen.queryByRole('button', { name: question.verdictLabels.accept })).toBeNull();
  });

  it('does not call a failed read "nothing waiting"', () => {
    roster.items = [];
    roster.total = 0;
    roster.errors = { incidents: 'database is locked' };

    render(<DecisionsPanelWidget />);

    expect(screen.queryByText(/nothing waiting/i)).toBeNull();
  });

  it('names a dark source beside the rows it does have, with a retry', () => {
    roster.errors = { approvals: 'x' };

    render(<DecisionsPanelWidget />);

    const notice = screen.getByTestId('cockpit-decisions-partial');
    expect(notice.textContent).toContain(en.monitor.dc_consumers_load_failed);
    // The rows it has are still shown, and the head count is still the lanes' total.
    expect(screen.getByText(incident.title)).toBeTruthy();
    expect(screen.getByTestId('cockpit-widget-decisions_panel').textContent).toContain('9');
    fireEvent.click(screen.getByTestId('cockpit-decisions-partial-retry'));
    expect(roster.refresh).toHaveBeenCalledTimes(1);
  });

  it('shows no notice when every source answered', () => {
    render(<DecisionsPanelWidget />);
    expect(screen.queryByTestId('cockpit-decisions-partial')).toBeNull();
  });

  it('keeps the empty title, not the notice, when every source failed and there are no rows', () => {
    roster.items = [];
    roster.errors = { approvals: 'x', incidents: 'y' };
    render(<DecisionsPanelWidget />);
    expect(screen.queryByTestId('cockpit-decisions-partial')).toBeNull();
    expect(screen.getByText(en.monitor.dc_consumers_load_failed)).toBeTruthy();
  });
});
