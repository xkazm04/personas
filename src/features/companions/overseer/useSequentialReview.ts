import { useState } from 'react';
import { silentCatch } from '@/lib/silentCatch';

/** One agent in a sweep: the id to review and the name to report it by. */
export interface SweepTarget {
  personaId: string;
  name: string;
}

/** What one sweep did: how many were reviewed, who failed, and how many were never reached. */
export interface SweepOutcome {
  reviewed: number;
  /** Names of the agents whose review rejected, in run order. */
  failed: string[];
  /** Agents never attempted because the sweep stopped after consecutive failures. */
  notReached: number;
}

/**
 * Two failures in a row read as a systemic fault (runner down, CLI missing):
 * continuing would burn one minutes-long timeout per remaining agent.
 */
export const MAX_CONSECUTIVE_FAILURES = 2;

/**
 * Drives a sequential batch of Director reviews (each is a real, minutes-long
 * LLM run) with inline progress. Shared by the "Review these N" filtered action
 * and the stale-sweep button. `run` snapshots the targets it's given, so a
 * portfolio refresh between reviews can't reshuffle the set mid-flight.
 *
 * One failed review does not end the sweep: the loop records it and moves on,
 * stopping only after {@link MAX_CONSECUTIVE_FAILURES} in a row. `run` never
 * rejects; the outcome is returned and kept in `outcome` for the surface to
 * state, until the next run starts.
 */
export function useSequentialReview(onReview: (personaId: string) => Promise<void>) {
  const [progress, setProgress] = useState<number | null>(null);
  const [outcome, setOutcome] = useState<SweepOutcome | null>(null);
  const running = progress !== null;

  const run = async (targets: SweepTarget[]): Promise<SweepOutcome | null> => {
    if (targets.length === 0 || running) return null;
    const snapshot = targets.map((a) => ({ personaId: a.personaId, name: a.name }));
    setProgress(0);
    setOutcome(null);
    const result: SweepOutcome = { reviewed: 0, failed: [], notReached: 0 };
    let streak = 0;
    try {
      for (let i = 0; i < snapshot.length; i++) {
        const target = snapshot[i]!;
        try {
          await onReview(target.personaId);
          result.reviewed += 1;
          streak = 0;
        } catch (err) {
          silentCatch('director/sequential-review')(err);
          result.failed.push(target.name);
          streak += 1;
          if (streak >= MAX_CONSECUTIVE_FAILURES) {
            result.notReached = snapshot.length - i - 1;
            break;
          }
        }
        setProgress(i + 1);
      }
    } finally {
      setProgress(null);
      setOutcome(result);
    }
    return result;
  };

  return { run, progress, running, outcome };
}
