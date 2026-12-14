// The three surfaces that print a ship forecast (plan pane, L1 cover, desk
// card) must not hand a reader a day that has already gone by labelled as a
// forecast. Each renders the model's `overdue` / `overdueDays`; none derives it.
import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

// The overdue keys are new; the mock renders every key as its own name so the
// assertion pins WHICH string a surface chose, plus the values it was handed.
vi.mock('@/i18n/useTranslation', async (importActual) => {
  const section = (name: string) => new Proxy({}, { get: (_t, key) => `${name}.${String(key)}` });
  return {
    ...(await importActual<Record<string, unknown>>()),
    useTranslation: () => ({
      t: new Proxy({}, { get: (_t, name) => section(String(name)) }),
      tx: (s: string, vars?: Record<string, unknown>) => `${s}${vars ? ` ${JSON.stringify(vars)}` : ''}`,
    }),
  };
});

import { CoverRoadmap, buildCoverRoadmap } from '@/features/teams/sub_factory/passport/CoverRoadmap';
import { ShipVelocityNote } from '@/features/notepad/plan/ShipVelocityNote';
import { NoteCardFooter } from '@/features/notepad/overview/parts/NoteCardBits';
import type { DeskForecast } from '@/features/notepad/overview/deskForecast';
import type { DevNote } from '@/lib/bindings/DevNote';
import type { ShipMilestoneVM } from '@/lib/milestone/shipModel';

import { milestone } from './shipFixtures';

const DAY = 86_400_000;
const iso = (ms: number) => new Date(ms).toISOString();

/** Two 10-day cycles, and an active milestone cut 30 days ago: 20 days overdue. */
function overdueRows() {
  const now = Date.now();
  return [
    milestone({ id: 'a', name: 'a', orderIndex: 0, status: 'shipped', cutAt: iso(now - 90 * DAY), shippedAt: iso(now - 80 * DAY) }),
    milestone({ id: 'b', name: 'b', orderIndex: 1, status: 'shipped', cutAt: iso(now - 60 * DAY), shippedAt: iso(now - 50 * DAY) }),
    milestone({ id: 'next', name: 'v3', orderIndex: 2, status: 'active', cutAt: iso(now - 30 * DAY) }),
  ];
}

afterEach(cleanup);

describe('an overdue forecast', () => {
  it('reads as days past the usual cycle in the plan pane, never as a forecast date', () => {
    // ShipVelocityNote reads only the milestone's id and status from its VM.
    const vm = { id: 'next', status: 'active' } as ShipMilestoneVM;
    render(<ShipVelocityNote rows={overdueRows()} vm={vm} />);
    expect(screen.getByTestId('ship-velocity-overdue').textContent).toBe('ship.forecast_overdue {"days":20}');
    expect(screen.queryByTestId('ship-velocity-forecast')).toBeNull();
  });

  it('reads as overdue on the L1 cover', () => {
    render(<CoverRoadmap roadmap={buildCoverRoadmap(overdueRows())} projectName="p" />);
    expect(screen.getByTestId('cover-roadmap-overdue').textContent).toBe('ship.cover_overdue {"days":20}');
    expect(screen.queryByTestId('cover-roadmap-forecast')).toBeNull();
  });

  it('reads as overdue on the desk card', () => {
    const forecast: DeskForecast = { basis: 'cut', date: '2026-01-01', overdue: true, overdueDays: 20, medianDays: 10, sampleSize: 2 };
    // The footer reads id, status, bodyMd and updatedAt from the note.
    const note = { id: 'n1', status: 'cut', bodyMd: '', updatedAt: iso(Date.now()) } as unknown as DevNote;
    render(<NoteCardFooter note={note} saveState="clean" forecast={forecast} onOpen={() => {}} />);
    expect(screen.getByTestId('notepad-card-overdue-n1').textContent).toBe('ship.forecast_overdue {"days":20}');
    expect(screen.getByTestId('notepad-card-forecast-n1').textContent).not.toContain('2026-01-01');
  });
});
