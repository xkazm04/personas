/**
 * Which personas a test fire would actually reach.
 *
 * TestTab already loaded `listAllSubscriptions()` - it used them only to infer
 * which event types a persona EMITS, and then ignored listeners at fire time.
 * So the tab built to answer "did anyone run?" published an event, printed the
 * new event's id and status, and never named a single standing listener: it
 * proved the bus accepted a JSON blob and nothing more.
 */
import type { PersonaEventSubscription } from '@/lib/bindings/PersonaEventSubscription';
import type { PersonaTrigger } from '@/lib/types/types';
import { parseTriggerConfig } from '@/lib/utils/platform/triggerConstants';

export interface ListenerRow {
  /** The subscription's id, or the trigger's for an `event_listener` trigger. */
  subscriptionId: string;
  personaId: string;
  /** Subscriptions can be disabled; a disabled one would not have run. */
  enabled: boolean;
  /** The subscription's source filter, when it narrows further than the type. */
  sourceFilter: string | null;
}

/**
 * Separator-insensitive form of an event type, mirroring the bus's
 * `canonical_event_type` (src-tauri/engine/src/bus.rs): trim, lowercase, and
 * collapse runs of `-`, `_` and `.` to one `.`, dropping leading and
 * trailing separators. The bus matches listeners on THIS form, so the preview
 * must too, or it reports "nobody listens" for a separator-variant listener
 * the fire actually reaches.
 */
export function canonicalEventType(eventType: string): string {
  let out = '';
  let lastSep = false;
  for (const ch of eventType.trim()) {
    if (ch === '-' || ch === '_' || ch === '.') {
      if (!lastSep && out.length > 0) out += '.';
      lastSep = true;
    } else {
      out += ch.toLowerCase();
      lastSep = false;
    }
  }
  return out.replace(/\.+$/, '');
}

/**
 * Standing listeners for one event type.
 *
 * `isCatalogEventType` is passed in rather than imported so this stays pure:
 * a catalog event type is a connector-provided template, not a persona-to-
 * persona route, and TestTab already excludes those when it reads the same
 * subscription list from the emitter side.
 *
 * The bus dispatches `event_listener` triggers as well as subscriptions, and a
 * listener built in Chain Studio has no subscription row at all, so `triggers`
 * count too. The catalog filter is for subscriptions only: the bus's trigger
 * eligibility has no catalog check, and a feed wired to a catalog type does run.
 */
export function listenersForEventType(
  subscriptions: readonly PersonaEventSubscription[],
  eventType: string | null,
  isCatalogEventType: (eventType: string) => boolean,
  triggers: readonly PersonaTrigger[] = [],
): ListenerRow[] {
  if (!eventType) return [];
  const wanted = canonicalEventType(eventType);
  const rows: ListenerRow[] = subscriptions
    .filter((s) => canonicalEventType(s.event_type) === wanted && !isCatalogEventType(s.event_type))
    .map((s) => ({
      subscriptionId: s.id,
      personaId: s.persona_id,
      enabled: s.enabled,
      sourceFilter: s.source_filter,
    }));
  // A subscription-backed listener is dual-written: name that persona once.
  const listed = new Set(rows.map((r) => r.personaId));
  for (const trigger of triggers) {
    if (trigger.trigger_type !== 'event_listener' || listed.has(trigger.persona_id)) continue;
    const config = parseTriggerConfig(trigger.trigger_type, trigger.config);
    if (config.type !== 'event_listener' || !config.listen_event_type) continue;
    if (canonicalEventType(config.listen_event_type) !== wanted) continue;
    listed.add(trigger.persona_id);
    rows.push({
      subscriptionId: trigger.id,
      personaId: trigger.persona_id,
      enabled: trigger.enabled,
      sourceFilter: config.source_filter ?? null,
    });
  }
  return rows;
}

/**
 * What a fire's result lets us say about one listener - and no more.
 *
 * `testEventFlow` returns a PersonaEvent whose `target_persona_id` is OPTIONAL.
 * When it is set, the fire was addressed and every other listener was not
 * reached. When it is absent, the event was a broadcast and the result carries
 * no per-listener delivery record, so the honest answer is `unknown`, never a
 * fabricated "delivered".
 */
export type ListenerDelivery = 'targeted' | 'not-targeted' | 'unknown' | 'disabled';

export function deliveryForListener(
  row: ListenerRow,
  targetPersonaId: string | null | undefined,
  sourceId?: string | null,
): ListenerDelivery {
  if (!row.enabled) return 'disabled';
  if (targetPersonaId) {
    return row.personaId === targetPersonaId ? 'targeted' : 'not-targeted';
  }
  // A filtered listener only matches a fire whose source passes the filter
  // (bus.rs match_event; source_filter_matches is false for a missing source).
  // A test fire carries no source_id, so such a listener is certainly NOT
  // reached - saying "delivery not reported" there hid the reason nothing ran.
  if (row.sourceFilter && !sourceFilterMatches(row.sourceFilter, sourceId)) return 'not-targeted';
  return 'unknown';
}

/** Mirror of engine/src/bus.rs `source_filter_matches`: exact, or a trailing-`*` prefix. */
export function sourceFilterMatches(filter: string, sourceId: string | null | undefined): boolean {
  if (!sourceId) return false;
  return filter.endsWith('*') ? sourceId.startsWith(filter.slice(0, -1)) : sourceId === filter;
}

/**
 * What the bus finally decided about a fired event, as the Test tab reports it.
 *
 * `test_event_flow` returns the row the instant it was inserted (`pending`).
 * The bus later writes one outcome and CDC re-emits the FULL row (status and
 * the `error_message` reason tokens) on the event-bus channel:
 * - `skipped` with `no_subscriber` when no listener matched
 *   (engine/background/event_bus.rs, "No consumers -> Skipped");
 * - `delivered` (or `completed`) once listeners were dispatched;
 * - `failed` / `dead_letter` when a dispatch failed or a handoff stalled;
 * - `discarded` after a manual discard.
 * Two bus paths only log a failed status write, so an outcome can be missed:
 * the tab waits a bounded time, re-reads once, and then says "no outcome
 * reported" instead of waiting forever.
 */
export type TestFireOutcome = 'waiting' | 'ran' | 'not-ran' | 'no-outcome';

const RAN_STATUSES: ReadonlySet<string> = new Set(['delivered', 'completed']);
const NOT_RAN_STATUSES: ReadonlySet<string> = new Set(['skipped', 'failed', 'dead_letter', 'discarded']);

/** How long the tab waits for the bus before re-reading and giving up. */
export const TEST_FIRE_OUTCOME_WAIT_MS = 20_000;

/** True once the event carries an outcome the bus decided. */
export function isDecidedEventStatus(status: string): boolean {
  return RAN_STATUSES.has(status) || NOT_RAN_STATUSES.has(status);
}

export function testFireOutcome(status: string, waitExpired: boolean): TestFireOutcome {
  if (RAN_STATUSES.has(status)) return 'ran';
  if (NOT_RAN_STATUSES.has(status)) return 'not-ran';
  return waitExpired ? 'no-outcome' : 'waiting';
}
