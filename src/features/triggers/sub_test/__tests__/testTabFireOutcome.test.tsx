/**
 * The Test tab answers "if this event happens, does my agent run?". It used to
 * print the row `test_event_flow` returned the instant it was inserted - status
 * `pending` forever under a green "Event published". It now follows the event
 * to the bus's decision, and gives up honestly after a bounded wait.
 */
import { describe, it, expect, beforeAll, beforeEach, afterEach, vi } from 'vitest';
import { render, screen, fireEvent, waitFor, act } from '@testing-library/react';
import { useEffect, useRef } from 'react';
import type { PersonaEvent } from '@/lib/bindings/PersonaEvent';

const bus = vi.hoisted(() => ({ subscribers: new Set<(e: unknown) => void>() }));

vi.mock('@/hooks/realtime/useEventBusListener', () => ({
  useEventBusListener: (cb: (e: unknown) => void) => {
    const ref = useRef(cb);
    ref.current = cb;
    useEffect(() => {
      const fn = (e: unknown) => ref.current(e);
      bus.subscribers.add(fn);
      return () => { bus.subscribers.delete(fn); };
    }, []);
    return true;
  },
}));

const FIRED: PersonaEvent = {
  id: 'evt-test-1', project_id: 'x', event_type: 'deal.won', source_type: 'test', source_id: 'p1',
  target_persona_id: null, payload: '{"a":1}', status: 'pending', error_message: null,
  processed_at: null, created_at: '2026-12-08T10:00:00Z', use_case_id: null, retry_count: 0,
};

const searchEvents = vi.hoisted(() => vi.fn());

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
  testEventFlow: vi.fn(async () => FIRED),
  searchEvents,
}));

vi.mock('@/api/pipeline/triggers', () => ({ listAllTriggers: vi.fn(async () => []) }));

import { TestTab } from '../TestTab';
import { TEST_FIRE_OUTCOME_WAIT_MS } from '../testFireRouting';
import { useAgentStore } from '@/stores/agentStore';

function emit(evt: Partial<PersonaEvent>) {
  act(() => { for (const fn of bus.subscribers) fn({ ...FIRED, ...evt }); });
}

async function fire() {
  render(<TestTab />);
  const button = await screen.findByRole('button', { name: /publish/i });
  await waitFor(() => expect((button as HTMLButtonElement).disabled).toBe(false));
  fireEvent.click(button);
  return screen.findByTestId('test-fire-outcome');
}

describe('TestTab follows a test fire to its outcome', () => {
  beforeAll(async () => {
    const { preloadSectionsAsync } = await import('@/i18n/useTranslation');
    await preloadSectionsAsync('en', ['triggers', 'status_tokens']);
  });

  beforeEach(() => {
    bus.subscribers.clear();
    searchEvents.mockReset();
    searchEvents.mockResolvedValue({ events: [FIRED], has_more: false });
    useAgentStore.setState({ personas: [{ id: 'p1', name: 'Closer' }] as never });
  });

  afterEach(() => { vi.useRealTimers(); });

  it('starts undecided, not as a green published verdict', async () => {
    const card = await fire();
    expect(card.getAttribute('data-outcome')).toBe('waiting');
    expect(bus.subscribers.size).toBeGreaterThan(0);
  });

  it('ends on skipped with the no-subscriber reason when nothing listened, and releases the listener', async () => {
    const card = await fire();
    emit({ status: 'skipped', error_message: 'no_subscriber' });
    await waitFor(() => expect(card.getAttribute('data-outcome')).toBe('not-ran'));
    expect(card.querySelector('[data-state="warning"]')).not.toBeNull();
    // The reason note renders the bus token through the reason map.
    expect(card.textContent).not.toContain('no_subscriber');
    expect(bus.subscribers.size).toBe(0);
  });

  it('ends on ran when the bus delivered it', async () => {
    const card = await fire();
    emit({ status: 'delivered' });
    await waitFor(() => expect(card.getAttribute('data-outcome')).toBe('ran'));
  });

  it('ignores updates for other events', async () => {
    const card = await fire();
    emit({ id: 'someone-else', status: 'delivered' });
    expect(card.getAttribute('data-outcome')).toBe('waiting');
  });

  it('gives up after a bounded wait with one re-read, never waiting forever', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const card = await fire();
    await act(async () => { await vi.advanceTimersByTimeAsync(TEST_FIRE_OUTCOME_WAIT_MS + 10); });
    vi.useRealTimers();
    await waitFor(() => expect(card.getAttribute('data-outcome')).toBe('no-outcome'));
    expect(searchEvents).toHaveBeenCalledTimes(1);
    expect(bus.subscribers.size).toBe(0);
  });

  it('takes the re-read outcome when the live update was missed', async () => {
    searchEvents.mockResolvedValue({ events: [{ ...FIRED, status: 'skipped', error_message: 'no_subscriber' }], has_more: false });
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const card = await fire();
    await act(async () => { await vi.advanceTimersByTimeAsync(TEST_FIRE_OUTCOME_WAIT_MS + 10); });
    vi.useRealTimers();
    await waitFor(() => expect(card.getAttribute('data-outcome')).toBe('not-ran'));
  });
});
