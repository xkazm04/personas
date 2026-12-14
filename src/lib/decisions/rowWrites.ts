/**
 * rowWrites — ONE write door per decidable row type.
 *
 * A "decidable row" is anything the product asks a human to rule on: a manual
 * review, a backlog idea, a policy proposal, an evolution
 * promotion proposal. Fifteen frontend call sites used
 * to write those verdicts, each with its own error handling — four swallowed the
 * failure outright, one discarded every failure in a `Promise.allSettled`, and
 * one wrote reviews through a Zustand action whose `catch` returns a string
 * instead of rejecting. The result was uniform: a row that leaves the list, a
 * counter that ticks, and SQLite still saying `pending`.
 *
 * Two rules this module exists to make true everywhere at once:
 *
 * 1. **Every door REJECTS on a failed write.** No door resolves on failure, ever.
 *    Optimistic UI is fine — it is only honest if the rejection can undo it.
 * 2. **Every door carries the status the caller SAW.** The backend turns that
 *    into a compare-and-swap, so a verdict written from a card someone else
 *    already decided loses loudly instead of overwriting them. Ask
 *    {@link isDecisionConflict} about a rejection to tell "your write failed,
 *    retry" apart from "someone else already decided this, reload".
 *
 * Since the moonshot campaign shipped Night Shift, Athena resolves approvals
 * unattended overnight — every swallowing call site became a nightly silent-loss
 * vector and the compare-and-swap loser became a routine event rather than a
 * race. That is why this is a shared module and not a note in a review.
 *
 * Deliberately store-free and React-free: it imports only `@/api/*`, so any
 * surface (hook, Zustand slice, component) can route through it without an
 * import cycle, and every branch is a plain function call in a test.
 */
import {
  updateManualReviewStatus,
  dispatchReviewAction as dispatchReviewActionApi,
} from '@/api/overview/reviews';
import { cloudRespondToReview } from '@/api/system/cloud';
import {
  acceptIdea as acceptIdeaApi,
  getIdea,
  rejectIdea as rejectIdeaApi,
  updateIdea,
} from '@/api/devTools/devTools';
import { policyTuningApply, policyTuningDecline } from '@/api/system/policyTuning';
import { resolvePromotionProposal } from '@/api/agents/evolution';
import { decideCouncil, type CouncilDecisionKind } from '@/api/devTools/council';
import {
  acknowledgeAuditIncident,
  dismissAuditIncident,
  resolveAuditIncident,
  setIncidentInProgress,
} from '@/api/overview/incidents';
import { markReportRead } from '@/api/overview/reports';
import {
  companionApproveAction,
  companionRejectAction,
  type ApprovalOutcome,
} from '@/api/companion';
import { extractMessage } from '@/lib/silentCatch';
import type { ManualReviewStatus } from '@/lib/bindings/ManualReviewStatus';
import type { DevIdea } from '@/lib/bindings/DevIdea';
import type { EvolutionPromotionProposal } from '@/lib/bindings/EvolutionPromotionProposal';
import type { PolicyProposal } from '@/lib/bindings/PolicyProposal';
import type { CouncilDecision } from '@/lib/bindings/CouncilDecision';

/**
 * Every phrase the backend uses for "you lost the swap", across five row types.
 *
 * Matched on the message rather than an error code because `AppError::Validation`
 * is the only channel these repos have. Each entry is copied from a Rust
 * `format!`; `__tests__/rowWrites.test.ts` pins them all verbatim, so a reworded
 * backend message fails there rather than degrading silently into a generic
 * "could not record that decision".
 *
 * 1. **The original pair** — `manual_reviews::update_status` and
 *    `dev_tools::apply_idea_verdict_cas`. (A third, workspace practices'
 *    `decide_knowledge_cas`, spoke the idea dialect and was retired with the
 *    in-app knowledge library.) The gap in the middle is load-bearing, not
 *    laziness: reviews say "already RESOLVED by a concurrent action" while ideas
 *    interpose the status that won — "already DECIDED AS 'rejected' by a
 *    concurrent action". A pattern requiring the two halves to be adjacent
 *    matches reviews and silently misses ideas.
 * 2. **Policy proposals** — `policy_tuning_apply` loses the ledger's
 *    `mark_applied` swap ("was decided concurrently") or trips its own
 *    not-pending precheck.
 * 3. **Promotion proposals** — the ledger's terminal-status guard ("is already
 *    approved" / "is not pending"), AND the persona optimistic lock, which is
 *    the one conflict in this file that is NOT about the decided row itself:
 *    `engine::evolution::apply_promotion` swaps on the persona's `updated_at`,
 *    so a persona edited since the cycle ran fails the promotion closed. Same
 *    reviewer-facing meaning — "this can no longer land, reload" — so it belongs
 *    in the same bucket even though the losing row is a different table.
 */
const CONFLICT_PATTERNS: readonly RegExp[] = [
  /already (?:decided|resolved)[\s\S]{0,80}?by a concurrent action/i,
  /\bwas decided concurrently\b/i,
  /\bproposal \S+ is (?:already \w+|not pending)/i,
  /\bproposal \S+ is '[^']*', not pending/i,
  /\bchanged after this proposal was filed\b/i,
  // 4. **Council decisions** — `dev_tools_council_decide` compares the
  //    `saw_digest` the gate hands back against the run's current digest AND
  //    against "is this still the latest run", and refuses on either. One
  //    message covers both, because to the person at the gate they are the
  //    same fact: the round on screen is not the round that stands.
  /\bcouncil moved since you looked\b/i,
  // 5. **Companion approvals** — `approval_lifecycle::load_pending` claims the
  //    row and refuses one that is no longer pending ("approval `<id>` is
  //    `approved`, not pending"). Athena's Night Shift and the orb resolve the
  //    same rows unattended, so losing this claim is routine, not exotic.
  /\bapproval `[^`]+` is `[^`]+`, not pending\b/i,
];

/**
 * True when a rejected write LOST to somebody else's verdict rather than
 * failing.
 *
 * The distinction is the whole user-facing point. A failed write means "that
 * didn't land — try again" and the row must come back. A conflict means "this
 * row IS decided, just not by you" — putting it back would be a lie, so the
 * honest response is to say so and reload the surface.
 */
export function isDecisionConflict(error: unknown): boolean {
  const message = extractMessage(error);
  return CONFLICT_PATTERNS.some((pattern) => pattern.test(message));
}

/**
 * The status a proposal row must still be in for a verdict to land, and the
 * error a door raises when the CARD already knows it is not.
 *
 * Both proposal commands write `WHERE status = 'pending'` unconditionally —
 * their expectation is fixed, not a parameter — so there is nothing to send.
 * The doors still take `seenStatus`, for two reasons: the contract shape stays
 * identical across all five row types (a caller does not have to remember which
 * backends accept an expectation), and a card that is visibly stale fails
 * before the IPC rather than after it, the way a backend compare-and-swap fails
 * fast before opening its transaction.
 *
 * The message is worded to match {@link CONFLICT_PATTERNS} so a locally-detected
 * conflict is indistinguishable, to every caller, from one the backend raised.
 */
const PROPOSAL_PENDING = 'pending';

function assertProposalPending(id: string, seenStatus: string | undefined): void {
  if (seenStatus && seenStatus !== PROPOSAL_PENDING) {
    throw new Error(`Proposal ${id} is already ${seenStatus}`);
  }
}

// ---------------------------------------------------------------------------
// Manual reviews
// ---------------------------------------------------------------------------

/** The columns a review verdict needs. Structurally satisfied by
 *  `ManualReviewItem`, `MonitorReviewItem` and `PersonaManualReview` alike. */
export interface ReviewRowRef {
  id: string;
  /** `null` for a review raised outside any run (the headless App Master's
   *  report approval). Only a cloud row needs it, and a cloud row always has one. */
  execution_id: string | null;
  /** `'cloud'` rows resolve through the cloud worker; anything else is local. */
  source?: 'local' | 'cloud' | null;
}

/** The run a cloud review is keyed by. The cloud worker addresses a review by
 *  its execution, so a cloud row without one cannot be answered - refused
 *  here rather than sent as an empty id the worker would misroute. */
function cloudExecutionId(row: ReviewRowRef): string {
  if (!row.execution_id) {
    throw new Error(`Cloud review ${row.id} names no execution, so the cloud worker cannot resolve it`);
  }
  return row.execution_id;
}

/**
 * Resolve a manual review — the ONE door for approve/reject on a review row.
 *
 * Routes local vs cloud itself, because "which backend owns this row" is
 * precisely the branch six surfaces each re-derived and two got wrong. Rejects
 * on failure: the cloud path used to go through `overviewSlice.respondToCloudReview`,
 * whose `catch` calls `reportError` (which RETURNS a string and never throws),
 * so a failed cloud verdict resolved successfully and the card left the deck.
 */
export async function resolveReviewRow(
  row: ReviewRowRef,
  status: ManualReviewStatus,
  notes?: string,
): Promise<void> {
  if (row.source === 'cloud') {
    await cloudRespondToReview(
      cloudExecutionId(row),
      row.id,
      status === 'approved' ? 'approve' : 'reject',
      notes ?? '',
    );
    return;
  }
  await updateManualReviewStatus(row.id, status, notes);
}

/**
 * Suggested-action labels that ARE a "no". A review's `suggested_actions` is a
 * bare list of strings with no typed verdict, and the design prompts offer
 * `["Approve", "Reject", "Edit"]`, so the label is the only signal. Local rows
 * are classified on the backend by the same list; the parity test
 * `__tests__/rejectActionLabelsParity.test.ts` reads that list and fails on drift.
 */
export const REJECT_ACTION_LABELS: readonly string[] = ['reject', 'deny', 'decline'];

/** Whole trimmed, case-folded label only: "Reject and escalate" is a branch to carry out. */
export function isRejectActionLabel(action: string): boolean {
  return REJECT_ACTION_LABELS.includes(action.trim().toLowerCase());
}

/**
 * Resolve a review by CHOOSING one of its suggested actions — records the branch
 * AND dispatches a follow-up persona run to carry it out.
 *
 * Cloud rows have no dispatch path, so the choice is recorded as a verdict
 * carrying the action as its message: a rejection when the whole label is a
 * "no" word ({@link REJECT_ACTION_LABELS}), an approval otherwise. Same door,
 * same rejection contract. Local rows are classified by the backend
 * (`dispatch_review_action`) against the same list.
 */
export async function dispatchReviewRowAction(row: ReviewRowRef, action: string): Promise<void> {
  if (row.source === 'cloud') {
    const verdict = isRejectActionLabel(action) ? 'reject' : 'approve';
    await cloudRespondToReview(cloudExecutionId(row), row.id, verdict, action);
    return;
  }
  await dispatchReviewActionApi(row.id, action);
}

// ---------------------------------------------------------------------------
// Backlog ideas
// ---------------------------------------------------------------------------

export interface IdeaVerdictOptions {
  /**
   * The status the calling surface RENDERED on this row (`'pending'` for
   * anything dealing from a pending queue). Omit only where no row was shown.
   */
  seenStatus?: string;
  /** Rejection reason. The backend turns it into a `constraint` memory that
   *  suppresses the idea in every future scan — which is exactly why a rejection
   *  written against a stale row must not land. */
  reason?: string;
}

/**
 * Decide a backlog idea — the ONE door for accept/reject on an idea row.
 *
 * Rejecting writes a permanent "never raise this again" constraint; accepting
 * writes a `decision` memory and syncs workspace adoption. Both fan out, so both
 * must be single-winner — hence `seenStatus`.
 */
export function decideIdeaRow(
  id: string,
  verdict: 'accept' | 'reject',
  options: IdeaVerdictOptions = {},
): Promise<DevIdea> {
  const { seenStatus, reason } = options;
  return verdict === 'accept'
    ? acceptIdeaApi(id, seenStatus)
    : rejectIdeaApi(id, reason, seenStatus);
}

// ---------------------------------------------------------------------------
// Reopening — the reverse of a verdict, where a reverse exists
// ---------------------------------------------------------------------------

/**
 * Which row types can be put BACK, and what a reopen actually costs.
 *
 * A reopen is a verdict like any other — an optimistic write against an
 * expectation, which loses loudly rather than clobbering whoever decided in the
 * meantime. What it is NOT is a rollback: a verdict fires side effects, and no
 * backend in this app offers to retract them. Every limit below is named because
 * a silent version of it is far worse than a documented one.
 *
 *  • **Ideas reopen to `pending`** — `dev_tools_update_idea` treats `pending`
 *    and `archived` as lifecycle rather than as verdicts and passes them
 *    straight through, so this is the door's intended use, not a loophole. The
 *    `decision`/`constraint` memory `record_idea_decision_by` wrote is NOT
 *    retracted: a rejected-then-reopened idea is back in the queue but a future
 *    scan is still suppressed for it. A build-branch accept also leaves its
 *    task, which is a row a human can see and delete — the same trade
 *    `triageDispatch` already documents for the mirror case.
 *  • **Reviews cannot reopen at all.** `ManualReviewStatus::validate_transition`
 *    allows `Approved | Rejected → Resolved` and nothing else; `pending` is
 *    unreachable from a decided review by design, because the resolution fires
 *    the held-step resume and the follow-up dispatch. Making it reachable is a
 *    change to a deliberate backend state machine, not a frontend affordance.
 *  • **Build questions, policy proposals and promotions cannot reopen** for the
 *    same reason in three costumes: the act is already out in the world. The CLI
 *    has resumed, the routing rule is written (and `policy_tuning_apply` is by
 *    contract the ONLY policy writer, so there is no un-apply to add), the
 *    winning genome is installed on a live persona.
 */
export interface ReopenOptions {
  /** The status the verdict PRODUCED — the reopen's compare-and-swap expectation. */
  seenStatus?: string;
}

/**
 * Put a decided idea back in the queue.
 *
 * The expectation is checked HERE rather than in SQL, and that is the one place
 * this module is weaker than its siblings: `dev_tools_update_idea` has no
 * `expected_status` parameter, so the swap is a read-then-write with a
 * millisecond window rather than a single `WHERE ... AND status = ?`. It is
 * stated rather than hidden, the message is byte-identical to the one
 * `decide_idea_cas` emits so no caller can tell the difference, and the fix if
 * this ever becomes more than an undo affordance is a `dev_tools_reopen_idea`
 * command wrapping `decide_idea_cas(.., "pending", ..)`.
 */
export async function reopenIdeaRow(
  id: string,
  options: ReopenOptions = {},
): Promise<DevIdea> {
  const { seenStatus } = options;
  if (seenStatus) {
    const current = await getIdea(id);
    if (current.status !== seenStatus) {
      throw new Error(
        `Backlog idea ${id} was already decided as '${current.status}' by a concurrent action`,
      );
    }
  }
  return updateIdea(id, { status: 'pending' });
}

// ---------------------------------------------------------------------------
// Policy proposals (Self-Tuning Fabric)
// ---------------------------------------------------------------------------

export interface ProposalVerdictOptions {
  /** The status the calling surface RENDERED (`'pending'` for a review queue). */
  seenStatus?: string;
  /** Why it was declined. Stored on the row and read back in the history list. */
  reason?: string;
}

/**
 * Decide a policy proposal — the ONE door for apply/decline.
 *
 * `policyTuningApply` is, by the Self-Tuning Fabric's own contract, the ONLY
 * writer of a routing rule or a budget ceiling: the generator only ever inserts
 * proposals. So this door does not "write a policy" — it hands the proposal to
 * the single applier and lets it do that. Nothing here may grow a second path.
 */
export async function decidePolicyProposalRow(
  id: string,
  verdict: 'apply' | 'decline',
  options: ProposalVerdictOptions = {},
): Promise<PolicyProposal> {
  // `async` so the precheck REJECTS rather than throwing synchronously: every
  // caller of these doors is an optimistic surface whose restore path lives in
  // a `.catch`, and a door that sometimes throws before returning a promise is
  // a door whose failure sometimes escapes it.
  assertProposalPending(id, options.seenStatus);
  return verdict === 'apply'
    ? policyTuningApply(id)
    : policyTuningDecline(id, options.reason || undefined);
}

// ---------------------------------------------------------------------------
// Evolution promotion proposals (Darwin Mode)
// ---------------------------------------------------------------------------

export interface PromotionVerdictOptions extends ProposalVerdictOptions {
  /**
   * The incumbent persona's `updated_at` as the cycle captured it — the row's
   * SECOND lock, and the only optimistic-lock token any decidable row in this
   * app carries.
   *
   * It is deliberately not sent. `evolution_resolve_promotion_proposal` reads it
   * off the stored proposal and hands it to `apply_promotion`, so the token is
   * server-held and cannot be spoofed or staled by the client. Callers pass it
   * only so the DECK can show what the promotion is pinned to; a reviewer whose
   * card says "filed against persona state from Tuesday" understands the
   * fail-closed before it happens rather than after.
   */
  baseUpdatedAt?: string;
}

/**
 * Decide an evolution promotion proposal — the ONE door for approve/reject.
 *
 * Approval is the largest blast radius of any verdict this app collects: it
 * installs the winning genome's reassembled system prompt onto a LIVE persona
 * and writes field-level `persona_change_log` rows. Two locks stand between the
 * card and that write, and they do not unify:
 *
 *  • the proposal's own `status` — the `expectedStatus` contract every other row
 *    type speaks, enforced by `evolution_proposals::resolve`'s
 *    `WHERE status = 'pending'`;
 *  • the persona's `updated_at` — see {@link PromotionVerdictOptions.baseUpdatedAt}.
 *
 * They fail with different messages against different tables, and both are
 * conflicts to the reviewer, which is why {@link isDecisionConflict} recognises
 * both rather than the deck learning the difference.
 */
export async function decideEvolutionProposalRow(
  id: string,
  verdict: 'approve' | 'reject',
  options: PromotionVerdictOptions = {},
): Promise<EvolutionPromotionProposal> {
  assertProposalPending(id, options.seenStatus);
  return resolvePromotionProposal(id, verdict === 'approve', options.reason || undefined);
}

// ---------------------------------------------------------------------------
// Council decisions
// ---------------------------------------------------------------------------

export interface CouncilVerdictOptions {
  /** Mandatory and non-blank when the decision is `rejected`. */
  reason?: string;
}

/**
 * Decide a council - the ONE door for approve/reject on a council subject.
 *
 * This is the sixth decidable row type, and the only one whose
 * compare-and-swap token is not a status but a DIGEST: the run's
 * `saw_digest`, captured from the round the person was actually looking at.
 * That is deliberate and it is stronger than a status. A council subject can
 * move without changing state at all - a fourth round can supersede the
 * third while the gate is open, with `ready` on both sides - and a status
 * expectation would sail straight through it. The digest does not: the
 * backend refuses on a mismatch AND on "this is no longer the latest run",
 * and both come back as the same conflict to the person, who is told the
 * council moved and handed the round that now stands.
 *
 * Approval is the only admitting act in the whole council chain. The skill
 * never emits an admitting value, the ingest door only records what the
 * skill measured, and `dev_council_decisions` has exactly one writer, which
 * is the command this calls. Nothing here may grow a second path.
 */
export async function decideCouncilRow(
  subjectId: string,
  runId: string,
  verdict: CouncilDecisionKind,
  sawDigest: string,
  options: CouncilVerdictOptions = {},
): Promise<CouncilDecision> {
  const reason = options.reason?.trim();
  // `async` so this REJECTS rather than throwing synchronously, for the same
  // reason `decidePolicyProposalRow` does: every caller's restore path is a
  // `.catch`, and a door that sometimes throws before returning a promise is
  // a door whose failure sometimes escapes it.
  if (verdict === 'rejected' && !reason) {
    throw new Error('A rejection needs a written reason');
  }
  return decideCouncil(subjectId, runId, verdict, sawDigest, reason);
}

// ---------------------------------------------------------------------------
// Audit incidents
// ---------------------------------------------------------------------------

/** What a person can do to an incident from a queue. */
export type IncidentAct = 'resolve' | 'dismiss' | 'acknowledge' | 'start';

/** The status each act leaves on the row — what a `false` says already stands. */
const INCIDENT_TARGET: Record<IncidentAct, string> = {
  resolve: 'resolved',
  dismiss: 'dismissed',
  acknowledge: 'acknowledged',
  start: 'in_progress',
};

/**
 * Move an incident through its lifecycle — the ONE door for the four acts a
 * queue offers on an incident row.
 *
 * The incident commands answer `bool`, and `false` is not success:
 * `audit_incidents::apply_transition` returns `Ok(false)` when the row is
 * ALREADY in the target state — someone (a bulk resolve, the incident inbox,
 * the continuation loop) got there first. A door that resolved on it would
 * report a verdict this person never landed, so it rejects with the shared
 * conflict wording instead, and {@link isDecisionConflict} recognises it.
 *
 * No expectation is sent: none of the four commands takes one. An invalid
 * transition (the backend's own guard) rejects as an ordinary failure.
 */
export async function resolveIncidentRow(
  id: string,
  act: IncidentAct,
  note?: string,
): Promise<void> {
  const trimmed = note?.trim() || undefined;
  let changed: boolean;
  switch (act) {
    case 'resolve':
      changed = await resolveAuditIncident(id, trimmed);
      break;
    case 'dismiss':
      changed = await dismissAuditIncident(id, trimmed);
      break;
    case 'acknowledge':
      changed = await acknowledgeAuditIncident(id);
      break;
    case 'start':
      changed = await setIncidentInProgress(id);
      break;
  }
  if (!changed) {
    throw new Error(
      `Incident ${id} was already decided as '${INCIDENT_TARGET[act]}' by a concurrent action`,
    );
  }
}

// ---------------------------------------------------------------------------
// Persona reports
// ---------------------------------------------------------------------------

/**
 * Mark a report read — the ONE door for "I have read this" on a report row.
 *
 * Idempotent on the backend (marking a read report read again is a no-op), so
 * there is no conflict to report: two people reading the same report is not a
 * race anybody loses. A failed write still rejects, so an optimistic surface
 * puts the report back.
 */
export async function markReportReadRow(id: string): Promise<void> {
  await markReportRead(id);
}

// ---------------------------------------------------------------------------
// Companion approvals
// ---------------------------------------------------------------------------

/**
 * Raised when an approval WAS recorded but the action it authorised failed.
 *
 * Not a failed write and not a conflict: the row is `approved_failed`, which is
 * terminal — it will not come back to any queue. A caller must therefore keep
 * the item resolved (putting it back would re-offer a decision that can never
 * land again) while still telling the person the act did not do its job.
 */
export class ApprovalActionFailedError extends Error {
  readonly outcome: ApprovalOutcome;
  constructor(outcome: ApprovalOutcome) {
    super(outcome.message || `Approval ${outcome.id} was recorded but its action failed`);
    this.name = 'ApprovalActionFailedError';
    this.outcome = outcome;
  }
}

/**
 * Decide an Athena companion approval — the ONE door for approve/reject on an
 * approval row.
 *
 * The backend claims the row before acting (`approval_lifecycle::claim_pending`)
 * and refuses one that is no longer pending, which is the conflict pattern
 * above. An `approved_failed` outcome rejects with
 * {@link ApprovalActionFailedError}; a clean outcome resolves with the
 * `ApprovalOutcome`, whose `clientAction` the caller still owes the screen.
 */
export async function decideCompanionApprovalRow(
  id: string,
  approve: boolean,
  reason?: string,
): Promise<ApprovalOutcome> {
  const outcome = approve
    ? await companionApproveAction(id)
    : await companionRejectAction(id, reason?.trim() || undefined);
  if (outcome.status === 'approved_failed') throw new ApprovalActionFailedError(outcome);
  return outcome;
}
