/**
 * The "Listeners (N)" panel on the Test tab: who is standing by for the
 * selected event type, and - once fired - what the result actually lets us
 * say about each of them. See `testFireListeners.ts`.
 */
import { useEffect, useState } from 'react';
import { Ear, CheckCircle2, MinusCircle, HelpCircle, PowerOff } from 'lucide-react';
import { useTranslation } from '@/i18n/useTranslation';
import { tokenLabel } from '@/i18n/tokenMaps';
import { searchEvents } from '@/api/overview/events';
import type { PersonaEvent } from '@/lib/types/types';
import { useEventBusListener } from '@/hooks/realtime/useEventBusListener';
import { silentCatch } from '@/lib/silentCatch';
import { StateMark, type StateMarkState } from '@/features/shared/components/display/StateMark';
import { EventReasonNote } from '../lib/EventReasonView';
import type { ListenerDelivery, ListenerRow, TestFireOutcome } from './testFireRouting';
import { deliveryForListener, isDecidedEventStatus, testFireOutcome, TEST_FIRE_OUTCOME_WAIT_MS } from './testFireRouting';

const DELIVERY_ICON = {
  targeted: CheckCircle2,
  'not-targeted': MinusCircle,
  unknown: HelpCircle,
  disabled: PowerOff,
} as const;

const DELIVERY_TONE: Record<ListenerDelivery, string> = {
  targeted: 'text-status-success',
  'not-targeted': 'text-ink-1',
  unknown: 'text-ink-1',
  disabled: 'text-status-warning',
};

interface TestFireListenersProps {
  listeners: ListenerRow[];
  /** Resolve a persona id to its display name. */
  personaName: (personaId: string) => string;
  /** The fired event's target, or null when nothing has been fired yet. */
  targetPersonaId: string | null;
  /** Whether a fire has completed, so the rows may report an outcome. */
  fired: boolean;
  /** The fired event's source_id (null for a test fire), for source-filtered listeners. */
  sourceId?: string | null;
  /** A listener read failed: an empty list here says nothing, so do not claim none. */
  readFailed?: boolean;
}

export function TestFireListeners({
  listeners,
  personaName,
  targetPersonaId,
  fired,
  sourceId = null,
  readFailed = false,
}: TestFireListenersProps) {
  const { t, tx } = useTranslation();
  const tr = t.triggers;

  return (
    <section
      className="rounded-modal border border-hair bg-surface-1 p-4 space-y-2"
      data-testid="test-fire-listeners"
    >
      <h4 className="typo-title flex items-center gap-1.5">
        <Ear className="w-3.5 h-3.5 shrink-0" aria-hidden />
        {tx(tr.test_listeners_header, { count: listeners.length })}
      </h4>

      {listeners.length === 0 ? (
        !readFailed && <p className="typo-caption text-ink-2">{tr.test_listeners_none}</p>
      ) : (
        <ul className="space-y-1">
          {listeners.map((row) => {
            const delivery = fired
              ? deliveryForListener(row, targetPersonaId, sourceId)
              : row.enabled
                ? null
                : 'disabled';
            const Icon = delivery ? DELIVERY_ICON[delivery] : null;
            return (
              <li
                key={row.subscriptionId}
                className="flex items-center gap-2 typo-caption"
                data-testid={`test-fire-listener-${row.personaId}`}
                data-delivery={delivery ?? 'pending'}
              >
                <span className="text-ink-1 font-medium truncate">
                  {personaName(row.personaId)}
                </span>
                {row.sourceFilter && (
                  <span className="text-ink-1 truncate">
                    {tx(tr.test_listeners_filtered, { filter: row.sourceFilter })}
                  </span>
                )}
                {delivery && Icon && (
                  <span className={`inline-flex items-center gap-1 ml-auto ${DELIVERY_TONE[delivery]}`}>
                    <Icon className="w-3 h-3 shrink-0" aria-hidden />
                    {delivery === 'targeted'
                      ? tr.test_listeners_targeted
                      : delivery === 'not-targeted'
                        ? tr.test_listeners_not_targeted
                        : delivery === 'disabled'
                          ? tr.test_listeners_disabled
                          : tr.test_listeners_unknown}
                  </span>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}

const OUTCOME_MARK: Record<TestFireOutcome, StateMarkState> = {
  waiting: 'processing',
  ran: 'success',
  'not-ran': 'warning',
  'no-outcome': 'neutral',
};

/**
 * Mounted only while the fired event is undecided, so the event-bus
 * subscription lives exactly that long. After the bounded wait it re-reads the
 * event once (an outcome can be missed when a bus status write fails) and then
 * stops: the card says "no outcome reported", never a spinner forever.
 */
function OutcomeWatcher({ fired, onEvent, onExpired }: {
  fired: PersonaEvent;
  onEvent: (evt: PersonaEvent) => void;
  onExpired: () => void;
}) {
  useEventBusListener((evt: PersonaEvent) => {
    if (evt?.id === fired.id && isDecidedEventStatus(evt.status)) onEvent(evt);
  });
  useEffect(() => {
    let live = true;
    const timer = setTimeout(() => {
      searchEvents({
        eventType: fired.event_type, sourceType: fired.source_type, status: null, targetPersonaId: null,
        since: fired.created_at, until: null, search: null, limit: BigInt(50),
      })
        .then((page) => {
          const row = page.events.find((e) => e.id === fired.id);
          if (live && row && isDecidedEventStatus(row.status)) onEvent(row);
        })
        .catch(silentCatch('features/triggers/sub_test/TestFireListeners:reread'))
        .finally(() => { if (live) onExpired(); });
    }, TEST_FIRE_OUTCOME_WAIT_MS);
    return () => { live = false; clearTimeout(timer); };
  }, [fired, onEvent, onExpired]);
  return null;
}

/** The result card of a test fire: follows the event to the bus's decision. */
export function TestFireOutcomeCard({ fired, targetName }: { fired: PersonaEvent; targetName: string | null }) {
  const { t } = useTranslation();
  const tr = t.triggers;
  const [event, setEvent] = useState(fired);
  const [expired, setExpired] = useState(false);
  const [handlers] = useState(() => ({ onEvent: setEvent, onExpired: () => setExpired(true) }));
  const outcome = testFireOutcome(event.status, expired);
  const summary = { waiting: tr.test_outcome_waiting, ran: tr.test_outcome_ran, 'not-ran': tr.test_outcome_not_ran, 'no-outcome': tr.test_outcome_none }[outcome];

  return (
    <section className="rounded-modal border border-hair bg-surface-1 p-5 space-y-2" data-testid="test-fire-outcome" data-outcome={outcome}>
      <StateMark state={OUTCOME_MARK[outcome]} label={outcome === 'waiting' || outcome === 'no-outcome' ? tr.event_published : tokenLabel(t, 'event', event.status)} size="md" />
      <p className="typo-body text-ink-1">{summary}</p>
      {outcome === 'not-ran' && <EventReasonNote event={event} />}
      <div className="typo-code text-ink-1 space-y-1">
        <p>{tr.result_id_prefix} {event.id}</p>
        <p>{tr.result_type_prefix} {event.event_type}</p>
        {targetName && <p>{tr.result_target_prefix} {targetName}</p>}
      </div>
      {outcome === 'waiting' && <OutcomeWatcher fired={fired} onEvent={handlers.onEvent} onExpired={handlers.onExpired} />}
    </section>
  );
}
