// The cover's MINIMIZED roadmap — a direct door into the plan layer from the
// passport wall. One pip per milestone (filled = shipped, ringed = the active
// cut, hollow = planned) over a single line naming the NEXT milestone. The
// whole strip is one button: clicking it raises the Notepad with the desk
// filtered to this project, so the roadmap is reachable in one click from L1.
// (Until 2026-09-15 it drilled into the Factory's Ship tab; that tab is gone
// and a milestone is now read through the note that is its brief.)
//
// Data derives from dev_milestones rows only — no percentages are stored; the
// full exit-criteria machinery stays in the plan rail
// (features/notepad/plan/useProjectPlan.ts).
import { PressSurface } from '@/features/shared/components/buttons/PressSurface';
import { ChevronRight, Flag } from 'lucide-react';
import { Tooltip } from '@/features/shared/components/display/Tooltip';

import type { DevMilestone } from '@/lib/bindings/DevMilestone';
import { useTranslation } from '@/i18n/useTranslation';

import { deriveShipVelocity } from '@/lib/milestone/shipVelocity';
import { INK } from './passportInk';

export type CoverMilestoneStatus = 'planned' | 'active' | 'shipped';

export interface CoverRoadmapStep {
  id: string;
  name: string;
  status: CoverMilestoneStatus;
}

export interface CoverRoadmapVM {
  steps: CoverRoadmapStep[];
  shipped: number;
  /** First unshipped milestone (active before planned) — the "next" line. */
  next: { name: string; targetDate: string | null; status: CoverMilestoneStatus } | null;
  /**
   * Cycle-time forecast for that next milestone, derived from this project's
   * own cut-to-ship history. Null below the evidence bar (see shipVelocity),
   * so the cover shows a date only when the rows actually support one.
   */
  forecast: { date: string; late: boolean; overdue: boolean; overdueDays: number } | null;
}

/** dev_milestones rows → the cover's minimized view model. Ordered by
 *  order_index so the pips read left-to-right as the plan was cut. */
export function buildCoverRoadmap(rows: DevMilestone[], now: Date = new Date()): CoverRoadmapVM {
  const ordered = [...rows].sort((a, b) => a.orderIndex - b.orderIndex);
  const steps: CoverRoadmapStep[] = ordered.map((m) => ({
    id: m.id,
    name: m.name,
    status: (m.status === 'shipped' || m.status === 'active' ? m.status : 'planned') as CoverMilestoneStatus,
  }));
  const nextRow = ordered.find((m) => m.status === 'active') ?? ordered.find((m) => m.status !== 'shipped') ?? null;
  const velocity = deriveShipVelocity(rows, now);
  const f = velocity?.forecast;
  return {
    steps,
    shipped: steps.filter((s) => s.status === 'shipped').length,
    next: nextRow
      ? {
        name: nextRow.name,
        targetDate: nextRow.targetDate,
        status: nextRow.status === 'active' ? 'active' : 'planned',
      }
      : null,
    forecast: f && nextRow && f.milestoneId === nextRow.id ? { date: f.date, late: f.late, overdue: f.overdue, overdueDays: f.overdueDays } : null,
  };
}

/** Pips beyond this collapse into a "+N" tail — the cover stays one line. */
const MAX_PIPS = 7;

const PIP_STYLE: Record<CoverMilestoneStatus, React.CSSProperties> = {
  shipped: { background: INK.emerald },
  active: { background: INK.teal, outline: `2px solid ${INK.teal}44`, outlineOffset: 2 },
  planned: { background: 'rgba(148,163,184,.22)' },
};

export function CoverRoadmap({ roadmap, projectName, onOpenShip }: {
  roadmap: CoverRoadmapVM;
  projectName: string;
  /** Raises the Notepad filtered to this project. Absent → the strip is inert. */
  onOpenShip?: () => void;
}) {
  const { t, tx } = useTranslation();
  const shown = roadmap.steps.slice(0, MAX_PIPS);
  const overflow = roadmap.steps.length - shown.length;
  const empty = roadmap.steps.length === 0;

  const body = (
    <>
      <span className="flex items-center gap-2 min-w-0">
        <Flag className="w-5 h-5 shrink-0" style={{ color: empty ? INK.blue : INK.teal }} aria-hidden />
        {empty ? (
          <span className="typo-body-lg truncate" style={{ color: INK.blue }}>{t.ship.cover_empty}</span>
        ) : (
          <>
            <span className="flex items-center gap-1.5 shrink-0" aria-hidden>
              {shown.map((s) => (
                <Tooltip content={s.name}><span key={s.id} className="w-2.5 h-2.5 rounded-full" style={PIP_STYLE[s.status]} /></Tooltip>
              ))}
              {overflow > 0 && (
                <span className="typo-body-lg text-ink-2">+{overflow}</span>
              )}
            </span>
            <span className="ml-auto shrink-0 typo-data-lg text-ink-2">
              {tx(t.ship.cover_shipped_count, { shipped: roadmap.shipped, total: roadmap.steps.length })}
            </span>
          </>
        )}
        {onOpenShip && (
          <ChevronRight className="w-5 h-5 shrink-0 text-primary/60 opacity-0 group-hover/roadmap:opacity-100 transition-opacity" aria-hidden />
        )}
      </span>
      <span className="mt-1 flex items-baseline gap-1.5 min-w-0">
        <span className="typo-body-lg text-ink-2 shrink-0">{t.ship.cover_next}</span>
        <span className="typo-body-lg truncate text-foreground">
          {roadmap.next ? roadmap.next.name : t.ship.cover_all_shipped}
        </span>
        {roadmap.next?.targetDate && (
          <span className="typo-data-lg text-ink-2 shrink-0">{roadmap.next.targetDate}</span>
        )}
        {roadmap.next && roadmap.forecast && (
          <span
            className="typo-data-lg shrink-0"
            style={{ color: roadmap.forecast.late || roadmap.forecast.overdue ? INK.amber : INK.teal }}
            data-testid={roadmap.forecast.overdue ? 'cover-roadmap-overdue' : 'cover-roadmap-forecast'}
          >
            {roadmap.forecast.overdue
              ? tx(t.ship.cover_overdue, { days: roadmap.forecast.overdueDays })
              : tx(t.ship.cover_forecast, { date: roadmap.forecast.date })}
          </span>
        )}
      </span>
    </>
  );

  const shared = 'mt-3 pt-2.5 border-t border-dashed border-hair min-w-0 flex flex-col text-left';

  if (!onOpenShip) {
    return <div className={shared} data-testid="cover-roadmap">{body}</div>;
  }
  return (
    <Tooltip content={tx(t.ship.cover_open_aria, { name: projectName })}><PressSurface
      onPress={onOpenShip}
      aria-label={tx(t.ship.cover_open_aria, { name: projectName })}
      className={`group/roadmap w-full rounded-card  hover:bg-primary/[0.05]  ${shared}`}
      data-testid="cover-roadmap"
    >
      {body}
    </PressSurface></Tooltip>
  );
}
