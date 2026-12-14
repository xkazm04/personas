// Cycle-time forecast for the Ship layer. PURE: given the project's
// dev_milestones rows, it answers the question the exit criteria cannot,
// "when does the next one land?", from the project's own history.
//
// `cut_at` and `shipped_at` are stamped on every lifecycle transition and were
// previously read only for a date label. Every shipped milestone that carries
// both is one observed cut-to-ship cycle, so a project's real pace is already
// in the rows.
//
// Two rules keep this honest:
//  1. MEDIAN, never mean. One milestone that sat for 90 days must not drag the
//     forecast for every well-behaved one.
//  2. Below MIN_SAMPLES observed cycles there is NO forecast, and the caller is
//     expected to say so plainly. A single data point is an anecdote.
import type { DevMilestone } from '@/lib/bindings/DevMilestone';

export const MS_PER_DAY = 86_400_000;

/** Fewer observed cycles than this and we decline to guess. */
export const MIN_SAMPLES = 2;

export interface ShipForecast {
  milestoneId: string;
  milestoneName: string;
  /**
   * `cut` = counted forward from the milestone's real `cut_at`.
   * `today` = it has not been cut yet, so the clock can only start now.
   */
  basis: 'cut' | 'today';
  /** Forecast ship day, `yyyy-mm-dd`. */
  date: string;
  /** The declared target, when one exists. */
  targetDate: string | null;
  /** The forecast lands after the declared target. Worth saying, quietly. */
  late: boolean;
  /** The projected day is already behind today: the milestone has outrun the
   *  project's usual cycle, and `date` is no longer a prediction. Surfaces
   *  render `overdueDays` instead of the date. Never true for `basis: 'today'`. */
  overdue: boolean;
  /** Whole days past the projected day; 0 when not overdue. */
  overdueDays: number;
}

/** A ship day projected from a cut stamp and a median cycle. */
export interface ProjectedShipDay {
  basis: 'cut' | 'today';
  /** `yyyy-mm-dd`. */
  date: string;
  overdue: boolean;
  overdueDays: number;
}

export interface ShipVelocity {
  /** Median observed cut-to-ship cycle, in whole days. */
  medianDays: number;
  /** How many shipped milestones the median rests on. */
  sampleSize: number;
  /** Null when every milestone is already shipped. */
  forecast: ShipForecast | null;
}

const parseMs = (iso: string | null): number | null => {
  if (!iso) return null;
  const ms = Date.parse(iso);
  return Number.isNaN(ms) ? null : ms;
};

/** `yyyy-mm-dd` for an epoch ms. Exported so every surface that projects a ship
 *  day formats it identically — a forecast that reads one way in the plan pane
 *  and another on the desk is two forecasts. */
export const isoDay = (ms: number): string => new Date(ms).toISOString().slice(0, 10);

/** Epoch ms for an ISO stamp, or null when it is absent or unparseable. */
export const cycleMs = (iso: string | null): number | null => parseMs(iso);

/**
 * `cut + medianDays`, and whether that day has already gone by.
 *
 * The one place a ship day is projected, so the plan pane, the cover and the
 * desk cannot disagree on it. "Today" is `isoDay(now)`, the same UTC day
 * convention as the projected date, so a milestone does not flip overdue a few
 * hours early or late by timezone. An uncut milestone counts from today and so
 * can never be overdue.
 */
export function projectShipDay(cutAt: string | null, medianDays: number, now: Date): ProjectedShipDay {
  const cut = parseMs(cutAt);
  const basis: ProjectedShipDay['basis'] = cut === null ? 'today' : 'cut';
  const date = isoDay((cut ?? now.getTime()) + medianDays * MS_PER_DAY);
  const today = isoDay(now.getTime());
  // Both sides are yyyy-mm-dd, so a lexicographic compare is a date compare.
  const overdue = basis === 'cut' && date < today;
  const overdueDays = overdue ? Math.round((Date.parse(today) - Date.parse(date)) / MS_PER_DAY) : 0;
  return { basis, date, overdue, overdueDays };
}

/** Middle value; the average of the two middles for an even sample. */
export function median(values: number[]): number {
  const sorted = [...values].sort((a, b) => a - b);
  const mid = sorted.length >> 1;
  const upper = sorted[mid] ?? 0;
  return sorted.length % 2 === 1 ? upper : ((sorted[mid - 1] ?? 0) + upper) / 2;
}

/**
 * The three fields a cycle is evidence from.
 *
 * Structural rather than `DevMilestone`, because the SAME evidence reaches this
 * function from two shapes: the milestone row the Ship layer holds, and the
 * `NotePlanSummary` the notepad desk holds (which carries the two stamps and the
 * status but no `order_index` / `name`). Widening the parameter is the honest
 * way to share it — the alternative was an `as unknown as DevMilestone[]` at the
 * desk, a data-boundary cast with no invariant anyone could name.
 */
export interface CycleRow {
  status: string;
  cutAt: string | null;
  shippedAt: string | null;
}

/**
 * Observed cut-to-ship cycles, in days, one per shipped milestone that carries
 * both stamps. Rows with a `shipped_at` before their `cut_at` (clock skew or a
 * hand-edited row) are not evidence and are dropped.
 */
export function observedCycles(rows: readonly CycleRow[]): number[] {
  const out: number[] = [];
  for (const m of rows) {
    if (m.status !== 'shipped') continue;
    const cut = parseMs(m.cutAt);
    const shipped = parseMs(m.shippedAt);
    if (cut === null || shipped === null) continue;
    const days = (shipped - cut) / MS_PER_DAY;
    if (days < 0) continue;
    out.push(days);
  }
  return out;
}

/** The milestone a forecast is about: the active cut, else the first planned. */
export function nextUnshipped(rows: DevMilestone[]): DevMilestone | null {
  const ordered = [...rows].sort((a, b) => a.orderIndex - b.orderIndex);
  return ordered.find((m) => m.status === 'active')
    ?? ordered.find((m) => m.status !== 'shipped')
    ?? null;
}

/**
 * The project's cycle time and the next milestone's forecast date.
 * Returns null when the evidence bar is not met (see MIN_SAMPLES) so callers
 * cannot accidentally render a forecast built on one data point.
 */
export function deriveShipVelocity(rows: DevMilestone[], now: Date = new Date()): ShipVelocity | null {
  const cycles = observedCycles(rows);
  if (cycles.length < MIN_SAMPLES) return null;

  // Rounded once, up front, so the forecast date is exactly the displayed
  // number of days out. An off-by-one between the two reads as a bug.
  const medianDays = Math.round(median(cycles));
  const target = nextUnshipped(rows);
  let forecast: ShipForecast | null = null;

  if (target) {
    const { basis, date, overdue, overdueDays } = projectShipDay(target.cutAt, medianDays, now);
    forecast = {
      milestoneId: target.id,
      milestoneName: target.name,
      basis,
      date,
      targetDate: target.targetDate,
      // Both sides are yyyy-mm-dd, so a lexicographic compare is a date compare.
      late: Boolean(target.targetDate) && date > (target.targetDate as string),
      overdue,
      overdueDays,
    };
  }

  return { medianDays, sampleSize: cycles.length, forecast };
}
