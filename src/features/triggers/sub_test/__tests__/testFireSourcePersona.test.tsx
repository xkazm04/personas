/**
 * The Test tab requires a source persona ("the persona that will publish this
 * event"). The fire used to drop it, so the event went out with no source_id
 * and a listener with a source filter could never be reached from this tab.
 */
import { describe, it, expect, beforeAll, beforeEach, vi } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { deliveryForListener } from '../testFireRouting';

vi.mock('@/api/overview/events', () => ({
  listKnownEventTypes: vi.fn(async () => [{ eventType: 'deal.won' }]),
  listEvents: vi.fn(async () => [
    {
      id: 'e1', project_id: 'x', event_type: 'deal.won', source_type: 'persona', source_id: 'p1',
      target_persona_id: null, payload: '{"a":1}', status: 'completed', error_message: null,
      processed_at: null, created_at: '2026-10-01T10:00:00Z', use_case_id: null, retry_count: 0,
    },
  ]),
  listAllSubscriptions: vi.fn(async () => []),
  testEventFlow: vi.fn(async (eventType: string, payload?: string, sourceId?: string) => ({
    id: 'fired', project_id: 'default', event_type: eventType, source_type: 'test',
    source_id: sourceId ?? null, target_persona_id: null, payload: payload ?? null,
    status: 'pending', error_message: null, processed_at: null,
    created_at: '2026-10-01T11:00:00Z', use_case_id: null, retry_count: 0,
  })),
}));

import { TestTab } from '../TestTab';
import * as events from '@/api/overview/events';
import { useAgentStore } from '@/stores/agentStore';

describe('TestTab test fire carries the chosen source persona', () => {
  beforeAll(async () => {
    const { preloadSectionsAsync } = await import('@/i18n/useTranslation');
    await preloadSectionsAsync('en', ['triggers']);
  });

  beforeEach(() => {
    vi.mocked(events.testEventFlow).mockClear();
    useAgentStore.setState({
      // Only id + name are read by this tab; the rest of Persona is irrelevant here.
      personas: [{ id: 'p1', name: 'Closer' }] as never,
    });
  });

  it('publishes with the selected persona as source_id', async () => {
    render(<TestTab />);
    const fire = await screen.findByRole('button', { name: /publish/i });
    await waitFor(() => expect((fire as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(fire);
    await waitFor(() => expect(events.testEventFlow).toHaveBeenCalledTimes(1));
    expect(vi.mocked(events.testEventFlow).mock.calls[0]).toEqual(['deal.won', '{"a":1}', 'p1']);
  });

  it('a listener filtered on that persona is no longer reported as unreachable', () => {
    const row = { subscriptionId: 's1', personaId: 'p2', enabled: true, sourceFilter: 'p1' };
    expect(deliveryForListener(row, null, 'p1')).toBe('unknown');
    expect(deliveryForListener(row, null, null)).toBe('not-targeted');
  });
});
