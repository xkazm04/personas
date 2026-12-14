import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen } from '@testing-library/react';
import { AthenaChatAlerts } from '../chat/AthenaChatAlerts';
import { useAthenaStore } from '../athenaStore';
import { useSystemStore } from '@/stores/systemStore';
import { DEFAULT_EXPANDED_KINDS } from '../attention/attentionKinds';
import type { ProactiveMessage } from '@/api/companion';

// The sibling strips are unrelated to which group is expanded; stub them so
// this test pins only the nudge-card path.
vi.mock('../orchestration/LiveOpsStrip', () => ({ LiveOpsStrip: () => null }));
vi.mock('../mcp/McpRequestPanel', () => ({ McpRequestPanel: () => null }));
vi.mock('../decision/ChatDecisionCard', () => ({ ChatDecisionCard: () => null }));
vi.mock('../AthenaAssignmentCards', () => ({ AthenaAssignmentCards: () => null }));
vi.mock('../AthenaActionsStrip', () => ({ AthenaActionsStrip: () => null }));
vi.mock('../ProactiveCard', () => ({
  ProactiveCard: ({ message }: { message: ProactiveMessage }) => (
    <div data-testid="nudge-card">{message.message}</div>
  ),
}));

const goalNudge = {
  id: 'n1',
  message: 'goal stalled card',
  triggerKind: 'dev_goal_stalled',
  triggerRef: 'g1',
  status: 'delivered',
  createdAt: '2026-12-11T10:00:00Z',
} as ProactiveMessage;

beforeEach(() => {
  useAthenaStore.setState({ proactive: [goalNudge] });
});

describe('AthenaChatAlerts default expansion', () => {
  it('shows Athena\'s goal nudge as a card with the default expanded kinds', () => {
    useSystemStore.setState({ athenaAlertsExpanded: DEFAULT_EXPANDED_KINDS });
    render(<AthenaChatAlerts onEngage={() => {}} />);
    expect(screen.getByTestId('nudge-card').textContent).toBe('goal stalled card');
  });

  it('a store that has never been touched starts with the nudge group expanded', () => {
    expect(useSystemStore.getInitialState().athenaAlertsExpanded).toContain('nudges');
  });

  it('a persisted choice that collapsed the group keeps the card hidden', () => {
    useSystemStore.setState({ athenaAlertsExpanded: ['blocked'] });
    render(<AthenaChatAlerts onEngage={() => {}} />);
    expect(screen.queryByTestId('nudge-card')).toBeNull();
  });
});
