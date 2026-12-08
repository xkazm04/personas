import { describe, it, expect } from 'vitest';
import type { LabArenaRun } from '@/lib/bindings/LabArenaRun';
import { computeAllTimeChampion } from '../ArenaPanelColosseum';

const run = (winner: string | null) =>
  ({ summary: winner == null ? null : JSON.stringify({ best_quality_model: winner }) }) as LabArenaRun;

describe('computeAllTimeChampion: a tie is not a champion', () => {
  it('runs won 1-1 by two models produce no single champion', () => {
    const result = computeAllTimeChampion([run('sonnet'), run('haiku')]);
    expect(result).toEqual({ models: ['haiku', 'sonnet'], wins: 1, total: 2 });
    expect(result!.models.length).toBeGreaterThan(1);
  });

  it('a clear leader is the one champion', () => {
    expect(computeAllTimeChampion([run('sonnet'), run('haiku'), run('sonnet')])).toEqual({
      models: ['sonnet'],
      wins: 2,
      total: 3,
    });
  });

  it('the result is stable whatever order the runs arrive in', () => {
    const a = computeAllTimeChampion([run('opus'), run('haiku'), run('sonnet')]);
    const b = computeAllTimeChampion([run('sonnet'), run('opus'), run('haiku')]);
    expect(a).toEqual(b);
    expect(a!.models).toEqual(['haiku', 'opus', 'sonnet']);
  });

  it('no judged run means no champion', () => {
    expect(computeAllTimeChampion([])).toBeNull();
    expect(computeAllTimeChampion([run(null)])).toBeNull();
  });
});
