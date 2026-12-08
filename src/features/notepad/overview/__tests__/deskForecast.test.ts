import { describe, expect, it } from 'vitest';

import type { DevNote } from '@/lib/bindings/DevNote';
import type { NotePlanSummary } from '@/lib/bindings/NotePlanSummary';

import { deskForecasts } from '../deskForecast';

// deskForecasts reads only `id` and `projectId` from a note, and only the
// status and the two stamps from a summary.
const note = (id: string) => ({ id, projectId: 'p1' }) as unknown as DevNote;
const summary = (noteId: string, milestoneStatus: string, cutAt: string | null, shippedAt: string | null = null) =>
  ({ noteId, milestoneId: `m-${noteId}`, milestoneStatus, cutAt, shippedAt }) as unknown as NotePlanSummary;

const NOW = new Date('2026-03-01T12:00:00Z');
const notes = [note('s1'), note('s2'), note('live')];

describe('deskForecasts overdue', () => {
  it('marks a card whose projected day has gone by, with the days past it', () => {
    const out = deskForecasts(notes, {
      s1: summary('s1', 'shipped', '2026-01-01T00:00:00Z', '2026-01-11T00:00:00Z'),
      s2: summary('s2', 'shipped', '2026-01-15T00:00:00Z', '2026-01-25T00:00:00Z'),
      // Cut 30 days before NOW, median 10.
      live: summary('live', 'active', '2026-01-30T00:00:00Z'),
    }, NOW);
    expect(out.live).toMatchObject({ basis: 'cut', date: '2026-02-09', overdue: true, overdueDays: 20 });
  });

  it('keeps a card still within its cycle as a plain forecast', () => {
    const out = deskForecasts(notes, {
      s1: summary('s1', 'shipped', '2026-01-01T00:00:00Z', '2026-01-11T00:00:00Z'),
      s2: summary('s2', 'shipped', '2026-01-15T00:00:00Z', '2026-01-25T00:00:00Z'),
      live: summary('live', 'active', '2026-02-25T00:00:00Z'),
    }, NOW);
    expect(out.live).toEqual({ basis: 'cut', date: '2026-03-07', overdue: false, overdueDays: 0, medianDays: 10, sampleSize: 2 });
  });

  it('never marks an uncut card overdue', () => {
    const out = deskForecasts(notes, {
      s1: summary('s1', 'shipped', '2026-01-01T00:00:00Z', '2026-01-11T00:00:00Z'),
      s2: summary('s2', 'shipped', '2026-01-15T00:00:00Z', '2026-01-25T00:00:00Z'),
      live: summary('live', 'planned', null),
    }, NOW);
    expect(out.live).toMatchObject({ basis: 'today', overdue: false, overdueDays: 0 });
  });
});
