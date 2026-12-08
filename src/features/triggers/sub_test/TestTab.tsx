import { useEffect, useId, useMemo, useRef, useState } from 'react';
import { Info, RotateCcw, Sparkles, Zap } from 'lucide-react';
import { useAgentStore } from '@/stores/agentStore';
import { listAllSubscriptions, listEvents, listKnownEventTypes, testEventFlow } from '@/api/overview/events';
import type { PersonaEvent, PersonaTrigger } from '@/lib/types/types';
import { listAllTriggers } from '@/api/pipeline/triggers';
import type { EventVocabularyEntry } from '@/lib/bindings/EventVocabularyEntry';
import type { PersonaEventSubscription } from '@/lib/bindings/PersonaEventSubscription';
import { useTranslation } from '@/i18n/useTranslation';
import { PersonaSelector } from '@/features/agents/components/PersonaSelector';
import { ThemedSelect, type ThemedSelectOption } from '@/features/shared/components/forms/ThemedSelect';
import { findTemplateByEventType } from '@/features/triggers/lib/eventSourceTemplates';
import { formatRelativeTime } from '@/lib/utils/formatters';
import { silentCatch, toastCatch } from '@/lib/silentCatch';
import { ContentBody } from '@/features/shared/components/layout/ContentLayout';
import { TestFireListeners } from './TestFireListeners';
import { listenersForEventType } from './testFireRouting';
import Button from '@/features/shared/components/buttons/Button';

const FALLBACK_PAYLOAD = '{}';
const CUSTOM_EVENT_VALUE = '__custom__';

export function TestTab() {
  const { t, tx } = useTranslation();
  const payloadId = useId();
  const personas = useAgentStore((s) => s.personas);

  const [recentEvents, setRecentEvents] = useState<PersonaEvent[]>([]);
  const [knownTypes, setKnownTypes] = useState<EventVocabularyEntry[]>([]);
  // Standing listeners, read only for the test-fire preview. Bounded: the
  // preview names who would receive a fire, it is not the subscription list.
  const [subscriptions, setSubscriptions] = useState<PersonaEventSubscription[]>([]);
  const [triggers, setTriggers] = useState<PersonaTrigger[]>([]);
  const [listenerReadFailed, setListenerReadFailed] = useState(false);
  const [vocabLoading, setVocabLoading] = useState(true);

  const [selectedPersonaId, setSelectedPersonaId] = useState<string>('');
  const [selectedEventType, setSelectedEventType] = useState<string>('');
  const [customEventType, setCustomEventType] = useState<string>('');
  const [payload, setPayload] = useState<string>(FALLBACK_PAYLOAD);
  const [payloadSource, setPayloadSource] = useState<'history' | 'fallback'>('fallback');
  const [historyEvent, setHistoryEvent] = useState<PersonaEvent | null>(null);

  const [testResult, setTestResult] = useState<PersonaEvent | null>(null);
  const [isTesting, setIsTesting] = useState(false);
  // Synchronous guard: two clicks inside one frame both see isTesting=false.
  const firingRef = useRef(false);

  // Id of the event most recently appended to `recentEvents` by our own test
  // fire. The prefill effect below reruns whenever `recentEvents` changes so
  // it can pick up freshly-loaded history — but a self-inflicted append
  // shouldn't reset the editor and clobber payload edits made after firing.
  const lastFiredIdRef = useRef<string | null>(null);

  // Vocabulary for the dropdown (cheap distinct types) lands independently of
  // a small recent-events page used only for payload prefill / auto-pick.
  useEffect(() => {
    let stale = false;
    listKnownEventTypes()
      .then((rows) => { if (!stale) setKnownTypes(rows); })
      .catch(silentCatch("features/triggers/sub_test/TestTab:listKnownEventTypes"))
      .finally(() => { if (!stale) setVocabLoading(false); });
    listEvents(50)
      .then((events) => { if (!stale) setRecentEvents(events); })
      .catch(silentCatch("features/triggers/sub_test/TestTab:listEvents"));
    listAllSubscriptions(500)
      .then((subs) => { if (!stale) setSubscriptions(subs); })
      .catch((err) => {
        silentCatch("features/triggers/sub_test/TestTab:listAllSubscriptions")(err);
        if (!stale) setListenerReadFailed(true);
      });
    listAllTriggers(500)
      .then((rows) => { if (!stale) setTriggers(rows); })
      .catch((err) => {
        silentCatch("features/triggers/sub_test/TestTab:listAllTriggers")(err);
        if (!stale) setListenerReadFailed(true);
      });
    return () => { stale = true; };
  }, []);

  const personaIdSet = useMemo(() => new Set(personas.map(p => p.id)), [personas]);

  // Default-pick the persona that pushed the most recent event in the system,
  // so the form opens with a useful state. Runs once after first load.
  const didAutoPickRef = useRef(false);
  useEffect(() => {
    if (didAutoPickRef.current) return;
    if (recentEvents.length === 0 || personas.length === 0) return;

    const primary = recentEvents
      .filter(e => e.source_id && personaIdSet.has(e.source_id))
      .sort((a, b) => b.created_at.localeCompare(a.created_at))[0];

    if (primary?.source_id) {
      setSelectedPersonaId(primary.source_id);
      setSelectedEventType(primary.event_type);
    }
    didAutoPickRef.current = true;
  }, [recentEvents, personas, personaIdSet]);

  const eventOptions = useMemo<ThemedSelectOption[]>(() => {
    if (!selectedPersonaId) return [];
    const types = new Set(knownTypes.map((v) => v.eventType));
    for (const evt of recentEvents) {
      if (evt.source_id === selectedPersonaId) types.add(evt.event_type);
    }
    const sorted = Array.from(types).sort();
    const opts: ThemedSelectOption[] = sorted.map((et) => {
      const tmpl = findTemplateByEventType(et);
      return { value: et, label: tmpl ? `${tmpl.label} · ${et}` : et };
    });
    opts.push({ value: CUSTOM_EVENT_VALUE, label: t.triggers.test_custom_event_option });
    return opts;
  }, [selectedPersonaId, knownTypes, recentEvents, t]);

  // Resolve the active event type the user actually wants to publish.
  const activeEventType = selectedEventType === CUSTOM_EVENT_VALUE
    ? customEventType.trim()
    : selectedEventType;

  // Find the most recent event from this persona for this event type — the
  // "primary source last pushed event" — and use its payload as the prefill.
  const refreshPrefill = (personaId: string, eventType: string) => {
    if (!personaId || !eventType) {
      setHistoryEvent(null);
      setPayload(FALLBACK_PAYLOAD);
      setPayloadSource('fallback');
      return;
    }
    const last = recentEvents
      .filter(e => e.source_id === personaId && e.event_type === eventType)
      .sort((a, b) => b.created_at.localeCompare(a.created_at))[0] ?? null;

    setHistoryEvent(last);

    if (last && last.payload) {
      try {
        setPayload(JSON.stringify(JSON.parse(last.payload), null, 2));
      } catch {
        setPayload(last.payload);
      }
      setPayloadSource('history');
    } else {
      setPayload(FALLBACK_PAYLOAD);
      setPayloadSource('fallback');
    }
  };

  // Re-run prefill whenever the (persona, event) tuple changes, including
  // when recent events finish loading and the auto-pick lands.
  useEffect(() => {
    // Skip the reset triggered by our own test-fire appending to recentEvents.
    if (lastFiredIdRef.current && recentEvents[0]?.id === lastFiredIdRef.current) {
      lastFiredIdRef.current = null;
      return;
    }
    refreshPrefill(selectedPersonaId, activeEventType);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selectedPersonaId, activeEventType, recentEvents]);

  const handlePersonaChange = (id: string) => {
    setSelectedPersonaId(id);
    setSelectedEventType('');
    setCustomEventType('');
    setTestResult(null);
  };

  const handleEventChange = (et: string) => {
    setSelectedEventType(et);
    setCustomEventType('');
    setTestResult(null);
  };

  const getPersona = (id: string | null) => (id ? personas.find(p => p.id === id) : null);

  const eventOptionsAvailable = eventOptions.length > 1; // 1 = always-present custom row
  const hasPersona = !!selectedPersonaId;
  const isCustomPicked = selectedEventType === CUSTOM_EVENT_VALUE;

  // Validate JSON. Invalid payload BLOCKS submit — previously the textarea
  // showed an amber hint but the button was still active, and `handleTestFire`
  // dropped the payload (`normalised = undefined`) on parse failure. Users
  // saw a green "event published" with empty input and blamed their persona
  // logic for not handling input it never received. The hint stays visible
  // so the cause is obvious; the test fire is only enabled once it parses.
  const isInvalidJson = useMemo(() => {
    if (!payload.trim()) return false;
    try { JSON.parse(payload); return false; } catch { return true; }
  }, [payload]);

  const canFire = !!activeEventType && hasPersona && !isTesting && !isInvalidJson;

  // Standing listeners for the selected type. The subscription list was
  // already loaded here and read only from the EMITTER side; this is the other
  // half of the same data, and it is what makes a test fire diagnose routing
  // instead of only proving the bus accepted a payload.
  const listeners = useMemo(
    () => listenersForEventType(subscriptions, activeEventType || null, (et) => !!findTemplateByEventType(et), triggers),
    [subscriptions, activeEventType, triggers],
  );

  const handleTestFire = async () => {
    if (!activeEventType) return;
    // Defense in depth: the disabled `canFire` check prevents this in practice,
    // but keyboard "Enter" inside the textarea or other corner cases could still
    // route here. Refuse to silently drop the payload.
    if (isInvalidJson || firingRef.current) return;
    firingRef.current = true;
    setIsTesting(true);
    setTestResult(null);
    try {
      // Empty textarea → omit payload entirely. Otherwise send the normalized
      // (re-stringified) JSON so the backend sees canonical form.
      const normalised = payload.trim()
        ? JSON.stringify(JSON.parse(payload))
        : undefined;
      // The chosen persona is the publisher: it travels as the event's
      // source_id, which is what a listener's source filter matches on.
      const result = await testEventFlow(activeEventType, normalised, selectedPersonaId || undefined);
      setTestResult(result);
      // Append the new event so the next prefill refresh sees it as history.
      lastFiredIdRef.current = result.id;
      setRecentEvents(prev => [result, ...prev]);
    } catch (err) {
      // The user pressed Publish: a failure is owed to them, not to the console.
      toastCatch("features/triggers/sub_test/TestTab:testFire")(err);
    } finally {
      firingRef.current = false;
      setIsTesting(false);
    }
  };

  // The page shell (TriggersPage) already renders the ContentBox + tab-level
  // ContentHeader (title/subtitle from TAB_HEADERS.test) — this tab only owns
  // the scrollable body, so it uses ContentBody alone rather than re-wrapping
  // in a second header.
  return (
    <ContentBody centered>
      <div className="mx-auto w-full max-w-6xl space-y-5">
        <p className="typo-body text-ink-1">{t.triggers.publish_test_desc}</p>

        <div className="grid grid-cols-1 gap-5 md:grid-cols-2">
          {/* Config card — who fires it, and which event */}
          <section className="rounded-modal border border-primary/8 bg-surface-1 p-5 space-y-4">
            <div>
              <label className="block typo-caption text-ink-2 mb-1.5">
                {t.triggers.test_source_persona_label}
              </label>
              <PersonaSelector
                value={selectedPersonaId}
                onChange={handlePersonaChange}
                personas={personas}
                showAll={false}
                showDescription={false}
                placeholder={t.triggers.test_select_persona_placeholder}
              />
              <p className="typo-caption text-ink-2">{t.triggers.test_source_persona_help}</p>
            </div>

            <div>
              <label className="block typo-caption text-ink-2 mb-1.5">
                {t.triggers.test_output_event_label}
              </label>
              <ThemedSelect
                filterable
                options={eventOptions}
                value={selectedEventType}
                onValueChange={handleEventChange}
                placeholder={t.triggers.test_select_event_placeholder}
                wrapperClassName={`w-full ${hasPersona ? '' : 'opacity-50 pointer-events-none'}`}
              />
              <p className="typo-caption text-ink-2">{t.triggers.test_output_event_help}</p>
              {hasPersona && !vocabLoading && !eventOptionsAvailable && (
                <p className="typo-caption text-status-warning mt-1.5 flex items-start gap-1.5">
                  <Info className="w-3 h-3 mt-0.5 flex-shrink-0" />
                  <span>{t.triggers.test_no_emitted_events}</span>
                </p>
              )}
            </div>

            {isCustomPicked && (
              <div>
                <label className="block typo-caption text-ink-2 mb-1.5">
                  {t.triggers.test_custom_event_label}
                </label>
                <input
                  type="text"
                  value={customEventType}
                  onChange={(e) => setCustomEventType(e.target.value)}
                  placeholder={t.triggers.test_event_type_placeholder}
                  className="w-full px-3 py-2 typo-body rounded-card border border-hair bg-surface-1 text-ink-1 placeholder:text-ink-3 focus:outline-none focus:ring-1 focus:ring-primary/40"
                />
              </div>
            )}
          </section>

          {/* Payload card — edit + fire */}
          <section className="rounded-modal border border-primary/8 bg-surface-1 p-5 space-y-4">
            <div>
              <div className="flex items-center justify-between mb-1.5">
                <label htmlFor={payloadId} className="typo-caption text-ink-2">{t.triggers.payload_json_label}</label>
                {payloadSource === 'history' && historyEvent && (
                  <Button
                    type="button"
                    onClick={() => refreshPrefill(selectedPersonaId, activeEventType)}
                    tooltip={t.triggers.test_payload_reset}
                    variant="ghost"
                    size="sm"
                    icon={<RotateCcw className="w-3 h-3" />}
                  >{t.triggers.test_payload_reset}</Button>
                )}
              </div>
              <textarea
                id={payloadId}
                aria-invalid={isInvalidJson || undefined}
                aria-describedby={isInvalidJson ? `${payloadId}-error` : undefined}
                value={payload}
                onChange={(e) => setPayload(e.target.value)}
                rows={8}
                className="w-full px-3 py-2 typo-code rounded-card border border-hair bg-surface-1 text-ink-1 placeholder:text-ink-3 focus:outline-none focus:ring-1 focus:ring-primary/40 resize-y"
              />
              <div className="mt-1.5 typo-caption flex items-start gap-1.5">
                {payloadSource === 'history' && historyEvent ? (
                  <span className="text-status-success flex items-start gap-1.5">
                    <Sparkles className="w-3 h-3 mt-0.5 flex-shrink-0" />
                    {tx(t.triggers.test_payload_from_history, { ago: formatRelativeTime(historyEvent.created_at) })}
                  </span>
                ) : (
                  <span className="text-ink-1 flex items-start gap-1.5">
                    <Info className="w-3 h-3 mt-0.5 flex-shrink-0" />
                    {t.triggers.test_payload_no_history}
                  </span>
                )}
              </div>
              {isInvalidJson && (
                <p id={`${payloadId}-error`} className="typo-caption text-status-warning mt-1">{t.triggers.test_payload_invalid_json}</p>
              )}
            </div>

            <Button
              type="button"
              onClick={handleTestFire}
              disabled={!canFire}
              variant="accent"
              tone="success"
              size="md"
              icon={<Zap className={`w-3.5 h-3.5 ${isTesting ? 'animate-pulse' : ''}`} />}
            >{isTesting ? t.triggers.publishing_label : t.triggers.publish_event}</Button>
          </section>
        </div>

        <TestFireListeners
          listeners={listeners}
          personaName={(id) => getPersona(id)?.name ?? id}
          targetPersonaId={testResult?.target_persona_id ?? null}
          sourceId={testResult?.source_id ?? null}
          readFailed={listenerReadFailed}
          fired={!!testResult && testResult.event_type === activeEventType}
        />

        {testResult && (
          <section className="rounded-modal border border-status-success/20 bg-surface-1 p-5 space-y-2">
            <p className="typo-body text-status-success">{t.triggers.event_published}</p>
            <div className="typo-code text-ink-1 space-y-1">
              <p>{t.triggers.result_id_prefix} {testResult.id}</p>
              <p>{t.triggers.result_type_prefix} {testResult.event_type}</p>
              <p>{t.triggers.result_status_prefix} {testResult.status}</p>
              {testResult.target_persona_id && (
                <p>{t.triggers.result_target_prefix} {getPersona(testResult.target_persona_id)?.name ?? testResult.target_persona_id}</p>
              )}
            </div>
          </section>
        )}
      </div>
    </ContentBody>
  );
}
