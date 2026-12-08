import { describe, expect, it } from 'vitest';
import type { DevTask } from '@/lib/bindings/DevTask';
import {
  analyzeFailure,
  failureEventKey,
  hiddenFailedCount,
  resolveFocusAction,
  selectAutoHealTargets,
  settleAttemptStatus,
  canHeal,
  isPastRetryCeiling,
  lineageRetries,
  MAX_HEAL_RETRIES,
  type AnalyzedFailure,
  type HealingAttempt,
} from '../selfHealing';

/**
 * Sweep #387 — the Auto-heal checkbox was `useState(false)` read by nothing but
 * its own input. The label asserted a behaviour the code did not have. This
 * gates the rule that now backs it.
 */

const task = (
  id: string,
  error: string | null,
  updatedAt = '2026-09-17T10:00:00Z',
  lineage: { attempt?: number; parent?: string | null; status?: string; title?: string } = {},
): DevTask =>
  ({
    id,
    title: lineage.title ?? `task ${id}`,
    description: null,
    error,
    status: lineage.status ?? 'failed',
    updated_at: updatedAt,
    parent_task_id: lineage.parent ?? null,
    attempt: lineage.attempt ?? 1,
  }) as unknown as DevTask;

const analyzed = (t: DevTask): AnalyzedFailure => ({ task: t, pattern: analyzeFailure(t) });

const attempt = (taskId: string, retryCount: number, maxRetries = MAX_HEAL_RETRIES): HealingAttempt => ({
  taskId,
  taskTitle: taskId,
  pattern: analyzeFailure(task(taskId, 'test failed')),
  status: 'healing',
  retryCount,
  maxRetries,
});

describe('analyzeFailure', () => {
  it('marks a test failure auto-fixable and a permission failure not', () => {
    expect(analyzeFailure(task('a', 'test failed: assertion error')).autoFixable).toBe(true);
    expect(analyzeFailure(task('b', 'permission denied')).autoFixable).toBe(false);
  });

  it('classifies from the error only, never the title', () => {
    // A title that names a test failure (`test.*fail`, the table's first row).
    const title = 'Auth test fails on CI';
    const p = analyzeFailure(task('c', 'permission denied', undefined, { title }));
    expect(p.type).toBe('permission');
    expect(p.autoFixable).toBe(false);
    const timeout = analyzeFailure(task('d', 'timed out after 600s', undefined, { title }));
    expect(timeout.type).toBe('timeout');
  });

  it('reads a task with no error text as unknown', () => {
    const title = 'Auth test fails on CI';
    expect(analyzeFailure(task('e', null, undefined, { title })).type).toBe('unknown');
    expect(analyzeFailure(task('f', '   ', undefined, { title })).type).toBe('unknown');
  });
});

describe('selectAutoHealTargets', () => {
  it('picks up a newly arrived auto-fixable failure', () => {
    const targets = selectAutoHealTargets([analyzed(task('a', 'test failed'))], [], new Set());
    expect(targets.map((t) => t.task.id)).toEqual(['a']);
  });

  it('ignores a failure the operator can only fix by hand', () => {
    const targets = selectAutoHealTargets([analyzed(task('b', 'access denied'))], [], new Set());
    expect(targets).toEqual([]);
  });

  it('does not dispatch the same failure event twice', () => {
    const t = task('a', 'test failed');
    const dispatched = new Set([failureEventKey(t)]);
    expect(selectAutoHealTargets([analyzed(t)], [], dispatched)).toEqual([]);
  });

  it('treats a FRESH failure of the same task as a new event', () => {
    const first = task('a', 'test failed', '2026-09-17T10:00:00Z');
    const again = task('a', 'test failed', '2026-09-17T11:00:00Z');
    const dispatched = new Set([failureEventKey(first)]);
    expect(selectAutoHealTargets([analyzed(again)], [], dispatched).map((t) => t.task.id)).toEqual(['a']);
  });

  it('reads the ceiling from the lineage: a failed child at attempt 4 is not healed', () => {
    // The child is a NEW row with no session attempt record and no dispatched key -
    // the per-row count never saw it, which is how the loop used to run forever.
    const child = task('a-r3', 'test failed', '2026-09-17T12:00:00Z', { attempt: MAX_HEAL_RETRIES + 1, parent: 'a-r2' });
    expect(selectAutoHealTargets([analyzed(child)], [child], new Set())).toEqual([]);
    const younger = task('a-r2', 'test failed', '2026-09-17T11:00:00Z', { attempt: MAX_HEAL_RETRIES, parent: 'a-r1' });
    expect(selectAutoHealTargets([analyzed(younger)], [younger], new Set())).toHaveLength(1);
  });

  it('does not heal a failed row a second time once its retry child exists', () => {
    const parent = task('a', 'test failed');
    for (const status of ['queued', 'running', 'failed']) {
      const child = task('a-r1', 'test failed', '2026-09-17T11:00:00Z', { attempt: 2, parent: 'a', status });
      expect(selectAutoHealTargets([analyzed(parent)], [parent, child], new Set())).toEqual([]);
    }
  });

  it('bounds an unattended lineage at MAX_HEAL_RETRIES retries, whatever the session state', () => {
    // Simulate the queue draining after every heal: each retry is a new row that
    // fails again. A fresh `dispatched` set per round models a remount / a toggle,
    // the worst case for the session-side guards.
    let rows: DevTask[] = [task('root', 'test failed')];
    let retries = 0;
    // Bounded twice over so a regression fails fast instead of growing the
    // fixture exponentially (every failed row re-healed every round).
    for (let round = 0; round < 8 && retries <= 20; round++) {
      const failures = rows.filter((r) => r.status === 'failed').map(analyzed);
      const targets = selectAutoHealTargets(failures, rows, new Set());
      if (targets.length === 0) break;
      for (const { task: parent } of targets) {
        retries += 1;
        rows = [...rows, task(`${parent.id}-r`, 'test failed', `2026-09-17T1${round}:00:00Z`, {
          attempt: parent.attempt + 1, parent: parent.id,
        })];
      }
    }
    expect(retries).toBe(MAX_HEAL_RETRIES);
    expect(Math.max(...rows.map((r) => r.attempt))).toBe(MAX_HEAL_RETRIES + 1);
  });
});

describe('lineage ceiling', () => {
  it('counts retries from the persisted attempt counter', () => {
    expect(lineageRetries(task('a', 'x'))).toBe(0);
    expect(lineageRetries(task('a', 'x', undefined, { attempt: 3 }))).toBe(2);
    expect(isPastRetryCeiling(task('a', 'x', undefined, { attempt: MAX_HEAL_RETRIES }))).toBe(false);
    expect(isPastRetryCeiling(task('a', 'x', undefined, { attempt: MAX_HEAL_RETRIES + 1 }))).toBe(true);
  });

  it('canHeal is the one predicate behind every heal path', () => {
    const t = task('a', 'test failed');
    expect(canHeal(analyzed(t), [t])).toBe(true);
    expect(canHeal(analyzed(task('b', 'timed out')), [])).toBe(false);
  });
});

/**
 * Sweep #388 — the panel and the focus handoff both read `store.tasks`, which
 * is the loaded 40-row window. L0 could report 12 failed while the panel showed
 * nothing, and a backlog handoff for a row past page 1 never fired.
 */
describe('settleAttemptStatus', () => {
  const child = (parent: string, status: string, attemptNo: number): DevTask =>
    ({ id: `${parent}-r${attemptNo}`, parent_task_id: parent, status, attempt: attemptNo }) as unknown as DevTask;

  it('stays healing while the retry row is queued, running or not yet loaded', () => {
    const a = attempt('t1', 1);
    expect(settleAttemptStatus(a, [])).toBe('healing');
    expect(settleAttemptStatus(a, [child('t1', 'queued', 2)])).toBe('healing');
    expect(settleAttemptStatus(a, [child('t1', 'running', 2)])).toBe('healing');
  });

  it('reports healed when the newest retry completed', () => {
    expect(settleAttemptStatus(attempt('t1', 1), [child('t1', 'completed', 2)])).toBe('healed');
  });

  it('reports failed when the newest retry failed or was cancelled', () => {
    expect(settleAttemptStatus(attempt('t1', 1), [child('t1', 'failed', 2)])).toBe('failed');
    expect(settleAttemptStatus(attempt('t1', 1), [child('t1', 'cancelled', 2)])).toBe('failed');
  });

  it('reads the newest child, not an older one, and ignores retries of other tasks', () => {
    const tasks = [child('t1', 'failed', 2), child('t1', 'completed', 3), child('other', 'failed', 9)];
    expect(settleAttemptStatus(attempt('t1', 2), tasks)).toBe('healed');
  });
});

describe('hiddenFailedCount', () => {
  it('returns null when the window already holds every failure', () => {
    expect(hiddenFailedCount(3, 3)).toBeNull();
    expect(hiddenFailedCount(3, 2)).toBeNull();
  });

  it('counts the failures the window never loaded', () => {
    expect(hiddenFailedCount(0, 12)).toBe(12);
    expect(hiddenFailedCount(5, 12)).toBe(7);
  });
});

describe('resolveFocusAction', () => {
  const win = [{ id: 'a', status: 'queued' }];

  it('does nothing without a pending id', () => {
    expect(resolveFocusAction(null, win, 'all').kind).toBe('idle');
  });

  it('rings the card when the row is already in the window', () => {
    expect(resolveFocusAction('a', win, 'all').kind).toBe('ready');
  });

  it('widens the filter when a concrete one is hiding the row', () => {
    expect(resolveFocusAction('zz', win, 'running').kind).toBe('switch-filter');
  });

  it('asks for more rows when the row is simply past page 1', () => {
    expect(resolveFocusAction('zz', win, 'all').kind).toBe('fetch');
  });
});
