import { CheckCircle2, History, MinusCircle } from 'lucide-react';
import AsyncButton from '@/features/shared/components/buttons/AsyncButton';
import { useTranslation } from '@/i18n/useTranslation';
import { useSequentialReview, type SweepOutcome } from '../useSequentialReview';
import type { DirectorRosterEntry } from '@/api/director';

/**
 * What the last sweep did, in one line: how many were reviewed, who failed,
 * and how many were never reached when the sweep stopped. Shared with
 * `ReviewFilteredAction`, in the manner of `BatchOutcomeLine`.
 */
export function SweepOutcomeLine({ outcome, testId }: { outcome: SweepOutcome; testId: string }) {
  const { t, tx } = useTranslation();
  const clean = outcome.failed.length === 0;
  const Icon = clean ? CheckCircle2 : MinusCircle;
  const parts = [tx(t.director.sweep_outcome_reviewed, { count: outcome.reviewed })];
  if (!clean) {
    parts.push(
      tx(t.director.sweep_outcome_failed, { count: outcome.failed.length, names: outcome.failed.join(', ') }),
    );
  }
  if (outcome.notReached > 0) {
    parts.push(tx(t.director.sweep_outcome_stopped, { count: outcome.notReached }));
  }
  return (
    <span className="inline-flex items-center gap-1.5 min-w-0" role="status" data-testid={testId}>
      <Icon className={`w-3.5 h-3.5 shrink-0 ${clean ? 'text-ink-2' : 'text-foreground'}`} aria-hidden />
      <span className="truncate text-foreground">{parts.join(' · ')}</span>
    </span>
  );
}

/**
 * One-click stale sweep — re-reviews every agent whose last verdict is older
 * than the staleness window (>14d). A standing maintenance action in the header
 * that doesn't require the user to first apply the stale filter. Renders nothing
 * when no agent is stale and no sweep outcome is waiting to be read.
 */
export function StaleSweepButton({
  agents,
  onReview,
}: {
  agents: DirectorRosterEntry[];
  onReview: (personaId: string) => Promise<void>;
}) {
  const { t, tx } = useTranslation();
  const { run, progress, running, outcome } = useSequentialReview(onReview);

  if (agents.length === 0 && !running) {
    return outcome ? <SweepOutcomeLine outcome={outcome} testId="director-stale-sweep-outcome" /> : null;
  }

  return (
    <span className="inline-flex items-center gap-2 min-w-0">
      <AsyncButton
        variant="secondary"
        size="sm"
        isLoading={running}
        loadingText={tx(t.director.review_filtered_progress, { done: progress ?? 0, total: agents.length })}
        icon={<History className="w-3.5 h-3.5" />}
        title={t.director.stale_sweep_hint}
        onClick={() => run(agents)}
        data-testid="director-stale-sweep"
      >
        {tx(t.director.stale_sweep, { count: agents.length })}
      </AsyncButton>
      {outcome && <SweepOutcomeLine outcome={outcome} testId="director-stale-sweep-outcome" />}
    </span>
  );
}
