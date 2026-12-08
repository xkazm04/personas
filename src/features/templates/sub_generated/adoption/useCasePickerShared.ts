/**
 * Shared trigger-selection helpers + types for template adoption
 * (ChronologyAdoptionView and the persona-layout composer). The
 * use-case picker these were first written for was retired 2026-12-08.
 *
 * The trigger model has two *independent* families: Time and Event. A
 * capability can enable neither (Manual), one, or BOTH at the same
 * time. Choosing Time does not disable Event and vice versa. The
 * promote step materializes whichever families are populated into the
 * persona's trigger list.
 *
 *   Time  = one of { hourly | daily | weekly } with sub-state
 *           (hourOfDay, weekday) preserved across preset switches so
 *           the user can flip Daily ↔ Hourly ↔ Weekly without losing
 *           the hour or weekday they typed earlier.
 *   Event = listens for an emitted event across capabilities (any UC
 *           in the template can be the emitter, enabled or not).
 *
 * Custom cron is retained on the type as an escape hatch for templates
 * whose author wrote a cron the preset parser can't classify, but it
 * is intentionally NOT exposed in the UI.
 */
/** Normalize trigger type aliases to the canonical enum values the backend expects.
 *  Single source of truth for both adoption surfaces (ChronologyAdoptionView and
 *  useUseCaseChronology) — previously duplicated and had drifted. */
const TRIGGER_TYPE_ALIASES: Record<string, string> = {
  event: 'event_listener', event_bus: 'event_listener', event_sub: 'event_listener', event_subscription: 'event_listener',
  cron: 'schedule', scheduled: 'schedule', timer: 'schedule',
  poll: 'polling', hook: 'webhook', http: 'webhook', web_hook: 'webhook',
  watcher: 'file_watcher', fs_watcher: 'file_watcher', watch: 'file_watcher',
  focus: 'app_focus', window_focus: 'app_focus',
};

export function normalizeTriggerType(raw: string): string {
  return TRIGGER_TYPE_ALIASES[raw] ?? raw;
}

type TimePreset = 'hourly' | 'daily' | 'weekly';

interface TimeTriggerSelection {
  preset: TimePreset;
  /** Hour-of-day, 0-23. Used by daily + weekly; ignored for hourly but
   *  kept on the object so switching presets preserves the value. */
  hourOfDay?: number;
  /** Weekday 0-6 (Sun..Sat). Used by weekly only; preserved across
   *  preset switches. */
  weekday?: number;
}

interface EventTriggerSelection {
  eventType: string;
}

/**
 * User's trigger choice for a single capability. Both `time` and
 * `event` are optional and independent. Manual state = both undefined.
 */
export interface TriggerSelection {
  time?: TimeTriggerSelection;
  event?: EventTriggerSelection;
  /** Internal escape hatch when the template ships a cron the preset
   *  parser can't classify. Not exposed in the picker UI. */
  customCron?: string;
}

export interface UseCaseOption {
  id: string;
  name: string;
  description?: string;
  capability_summary?: string;
  /** Inferred from the template's suggested_trigger at load time. */
  defaultSelection?: TriggerSelection;
}

/** Stable i18n-key identifiers for weekdays (Sun=0 … Sat=6).
 *  Resolve display labels via t.templates.adoption.weekdays[key]. */
export const WEEKDAYS = ['sun', 'mon', 'tue', 'wed', 'thu', 'fri', 'sat'] as const;

/**
 * Build a TriggerSelection with the Time family set to a specific
 * sub-preset, reusing any previously-set hour/weekday from the same
 * selection (even across Hourly switches — so Daily 8am → Hourly →
 * Daily preserves the 8am). Other families (Event) are untouched.
 */
export function selectionForTimePreset(
  key: TimePreset,
  prev: TriggerSelection | undefined,
): TriggerSelection {
  // Pull persistent time metadata off the previous Time selection so
  // flipping between hourly/daily/weekly doesn't reset the user's
  // hour-of-day or weekday inputs.
  const prevTime = prev?.time;
  const hourOfDay = prevTime?.hourOfDay ?? 9;
  const weekday = prevTime?.weekday ?? 1;
  const nextTime: TimeTriggerSelection = (() => {
    switch (key) {
      case 'hourly':
        // Preserve hour/weekday so the user doesn't lose them on the
        // round trip Hourly → Daily.
        return { preset: 'hourly', hourOfDay, weekday };
      case 'daily':
        return { preset: 'daily', hourOfDay };
      case 'weekly':
        return { preset: 'weekly', hourOfDay, weekday };
    }
  })();
  return { ...(prev ?? {}), time: nextTime };
}

/** Reset to Manual — both families off; preserve customCron if the
 *  template author set one so we don't lose it silently. */
export function manualSelection(prev?: TriggerSelection): TriggerSelection {
  return prev?.customCron ? { customCron: prev.customCron } : {};
}

/** Patch only the Time sub-object, leaving Event untouched. */
export function updateTime(
  prev: TriggerSelection | undefined,
  patch: Partial<TimeTriggerSelection>,
): TriggerSelection {
  const base = prev?.time ?? { preset: 'daily' as TimePreset };
  return { ...(prev ?? {}), time: { ...base, ...patch } };
}

export function clampHour(raw: string): number {
  const n = parseInt(raw, 10);
  if (Number.isNaN(n)) return 0;
  return Math.max(0, Math.min(23, n));
}

