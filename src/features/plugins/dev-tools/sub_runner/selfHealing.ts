// Failure classification + the auto-heal selection rule, lifted out of
// SelfHealingPanel so both are testable without mounting the panel (and so the
// component stays near the 200-LOC line).
import { AlertTriangle, RefreshCw, Shield, XCircle } from 'lucide-react';
import type { DevTask } from '@/lib/bindings/DevTask';

export type PatternColor = 'red' | 'orange' | 'amber' | 'violet' | 'primary';

// Static class bundles so Tailwind's JIT can detect every class at build time.
// `text-${color}-400` template strings are invisible to the JIT and silently
// produce no styles, so the failure-row icons stayed unstyled.
export const PATTERN_ICON_CLASSES: Record<PatternColor, string> = {
  red: 'text-status-error',
  orange: 'text-status-warning',
  amber: 'text-status-warning',
  violet: 'text-ink-2',
  primary: 'text-ink-2',
};

export type PatternLabelKey =
  | 'fp_test_failure_label' | 'fp_build_error_label' | 'fp_timeout_label'
  | 'fp_dependency_label' | 'fp_permission_label' | 'fp_unknown_label';
export type PatternActionKey =
  | 'fp_test_failure_action' | 'fp_build_error_action' | 'fp_timeout_action'
  | 'fp_dependency_action' | 'fp_permission_action' | 'fp_unknown_action';

export interface FailurePattern {
  type: 'test_failure' | 'build_error' | 'timeout' | 'dependency' | 'permission' | 'unknown';
  labelKey: PatternLabelKey;
  actionKey: PatternActionKey;
  icon: typeof AlertTriangle;
  color: PatternColor;
  autoFixable: boolean;
}

const FAILURE_PATTERNS: { pattern: RegExp; result: FailurePattern }[] = [
  { pattern: /test.*fail|assertion.*error|expect.*receive/i, result: { type: 'test_failure', labelKey: 'fp_test_failure_label', actionKey: 'fp_test_failure_action', icon: XCircle, color: 'red', autoFixable: true } },
  { pattern: /compile.*error|build.*fail|syntax.*error|type.*error/i, result: { type: 'build_error', labelKey: 'fp_build_error_label', actionKey: 'fp_build_error_action', icon: AlertTriangle, color: 'orange', autoFixable: true } },
  { pattern: /timeout|timed?\s*out|deadline.*exceed/i, result: { type: 'timeout', labelKey: 'fp_timeout_label', actionKey: 'fp_timeout_action', icon: RefreshCw, color: 'amber', autoFixable: false } },
  { pattern: /dependency|package.*not found|module.*not found|import.*error/i, result: { type: 'dependency', labelKey: 'fp_dependency_label', actionKey: 'fp_dependency_action', icon: Shield, color: 'violet', autoFixable: true } },
  { pattern: /permission|access.*denied|forbidden|unauthorized/i, result: { type: 'permission', labelKey: 'fp_permission_label', actionKey: 'fp_permission_action', icon: Shield, color: 'red', autoFixable: false } },
];

/**
 * Classify a failure from what it DIED of: `task.error` only.
 *
 * The title and description used to be searched beside the error, so a task
 * titled "Fix the failing test in auth" that died on a permission error or a
 * timeout classified `test_failure` -> auto-fixable and was retried unattended,
 * though permission and timeout are the two patterns this table marks
 * not auto-fixable. A task with no error text is `unknown` (not auto-fixable).
 */
export function analyzeFailure(task: DevTask): FailurePattern {
  const searchText = task.error ?? '';
  if (searchText.trim()) {
    for (const { pattern, result } of FAILURE_PATTERNS) {
      if (pattern.test(searchText)) return result;
    }
  }
  return { type: 'unknown', labelKey: 'fp_unknown_label', actionKey: 'fp_unknown_action', icon: AlertTriangle, color: 'primary', autoFixable: false };
}

/**
 * The most re-attempts one task's lineage may receive from the heal paths
 * (manual Heal, Heal all, Auto-heal). This is the SAFETY PROPERTY of the
 * Auto-heal switch: an unattended retry loop must terminate.
 */
export const MAX_HEAL_RETRIES = 3;

/**
 * Retries already spent on this row's lineage, read from the PERSISTED counter
 * (`attempt` is 1 for an original task, `parent.attempt + 1` per retry).
 *
 * The cap used to be counted per row id in session state, but every retry
 * mints a NEW row, so a failed child had no attempt record and was healed
 * again, and so was its child: the lineage was unbounded for as long as
 * something drained the queue.
 */
export function lineageRetries(task: DevTask): number {
  const attempt = Number.isFinite(task.attempt) && task.attempt >= 1 ? task.attempt : 1;
  return attempt - 1;
}

/** True when the lineage has used every retry the heal paths may give it. */
export function isPastRetryCeiling(task: DevTask): boolean {
  return lineageRetries(task) >= MAX_HEAL_RETRIES;
}

/**
 * True when this failed row has already been retried: some row in `known`
 * names it as its parent. The retry lives on as the child (queued, running,
 * failed, ...); healing the parent again would fork a second lineage.
 */
export function hasRetryChild(task: DevTask, known: readonly DevTask[]): boolean {
  return known.some((tk) => tk.parent_task_id === task.id);
}

/**
 * The one predicate every heal path asks: may this failed row be retried?
 * Auto-fixable, inside the lineage ceiling, and not already retried.
 */
export function canHeal(failure: AnalyzedFailure, known: readonly DevTask[]): boolean {
  if (!failure.pattern.autoFixable) return false;
  if (isPastRetryCeiling(failure.task)) return false;
  return !hasRetryChild(failure.task, known);
}

export interface HealingAttempt {
  taskId: string;
  taskTitle: string;
  pattern: FailurePattern;
  status: 'pending' | 'healing' | 'healed' | 'failed';
  retryCount: number;
  maxRetries: number;
}

export interface AnalyzedFailure {
  task: DevTask;
  pattern: FailurePattern;
}

/**
 * Identity of one FAILURE EVENT, not of the task.
 *
 * A task that fails, gets retried, and fails again is a new thing to heal even
 * though the row id is unchanged. `updated_at` moves on every repo write, so it
 * is the cheapest available event stamp; a row from before the
 * `dev_tasks_updated_at` migration has none, and then the task id alone is the
 * key — which errs toward healing once rather than repeatedly.
 */
export function failureEventKey(task: DevTask): string {
  return `${task.id}:${task.updated_at ?? ''}`;
}

/**
 * Which failures the Auto-heal switch should retry on its own.
 *
 * The switch used to be `useState(false)` read by nothing but its own checkbox:
 * it asserted a behaviour the code did not have, which is worse than not
 * offering it. This is that behaviour, stated as a rule so it can be gated.
 *
 * @param known every task row the caller has loaded (failed or not), so a
 *   failed row whose retry child is already present is not healed twice.
 * @param dispatched failure-event keys this session already auto-healed. The
 *   caller owns it (a ref), so toggling the switch off and on does not re-fire
 *   for failures the operator has already seen retried.
 */
export function selectAutoHealTargets(
  failures: readonly AnalyzedFailure[],
  known: readonly DevTask[],
  dispatched: ReadonlySet<string>,
): AnalyzedFailure[] {
  return failures.filter((f) => {
    if (dispatched.has(failureEventKey(f.task))) return false;
    // The ceiling is the lineage's (`attempt`), not this row's session record:
    // a retry is a new row, so a per-row count never binds.
    return canHeal(f, known);
  });
}

/**
 * The status an attempt chip should show. `handleHealTask` stamps `healing`
 * and nothing ever moved it on, because a retry does not reset the failed row:
 * it mints a NEW row (`parent_task_id` = the failed one, `attempt` + 1) and the
 * original stays `failed`. So the outcome lives on the newest child, and the
 * chip reads it from there instead of saying "Retrying" forever.
 *
 * Only a `healing` attempt is re-derived; with no child in the loaded window
 * (or one still queued/running) it stays `healing`.
 */
export function settleAttemptStatus(
  attempt: HealingAttempt,
  tasks: readonly DevTask[],
): HealingAttempt['status'] {
  if (attempt.status !== 'healing') return attempt.status;
  let latest: DevTask | null = null;
  for (const tk of tasks) {
    if (tk.parent_task_id !== attempt.taskId) continue;
    if (!latest || tk.attempt > latest.attempt) latest = tk;
  }
  if (!latest) return 'healing';
  if (latest.status === 'completed') return 'healed';
  if (latest.status === 'failed' || latest.status === 'cancelled') return 'failed';
  return 'healing';
}

// ---------------------------------------------------------------------------
// Window-vs-queue reconciliation (sweep #388)
// ---------------------------------------------------------------------------

/**
 * Failed rows the L0 counts know about that the loaded 40-row window does not
 * hold. `null` when nothing is hidden, so the caller renders an offer rather
 * than a zero.
 *
 * The self-healing panel filters `store.tasks`, which is the LOADED WINDOW.
 * With the queue filtered to `running`, a project could report 12 failed on the
 * chips while the panel showed nothing at all and returned null — the operator
 * read "nothing to heal" from a surface that had not looked.
 */
export function hiddenFailedCount(windowFailed: number, totalFailed: number): number | null {
  const hidden = totalFailed - windowFailed;
  return hidden > 0 ? hidden : null;
}

/**
 * What a pending focus handoff needs before the card can be rung.
 *
 * `pendingTaskFocusId` was captured once on mount and then waited on
 * `tasks.length`; if the id was not in page 1 it never scrolled and never
 * switched the filter, so dispatch-from-backlog silently did nothing.
 */
export function resolveFocusAction(
  pendingId: string | null,
  windowTasks: readonly { id: string; status: string }[],
  currentFilter: string,
): { kind: 'ready' } | { kind: 'switch-filter' } | { kind: 'fetch' } | { kind: 'idle' } {
  if (!pendingId) return { kind: 'idle' };
  if (windowTasks.some((t) => t.id === pendingId)) return { kind: 'ready' };
  // Not in the window. A concrete filter is the likeliest reason it is hidden,
  // and widening is cheaper and less surprising than paging to find it.
  if (currentFilter !== 'all') return { kind: 'switch-filter' };
  return { kind: 'fetch' };
}
