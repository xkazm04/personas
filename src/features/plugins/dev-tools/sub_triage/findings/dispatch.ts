// Dispatch a finding — the C/D half of the findings loop
// (docs/plans/dev-findings-loop.md §4).
//
// Two targets, deliberately parallel:
//
//   • runner — the Dev Task Runner. Autonomous: it builds and opens a PR.
//              "Let the app do it."
//   • fleet  — a Claude Code session in the project's cwd, seeded with the finding as
//              its first prompt. Interactive: the human steers it.
//              "I want to control it."
//
// This is NOT a fork. It's the product decision, expressed as a route: you A/B the two
// by rewiring `signal.raised` to one op or the other in Chain Studio. Neither the engine
// nor this module has an opinion about which is right.
//
// SAFETY: dispatch acts on production signal, potentially unattended. The gate lives on
// the SystemOpAutomation row's `unattended_mode` (`auto` | `approval`), enforced in
// `engine/system_ops.rs`: an `approval`-mode automation never reaches this module — the
// run is held (`last_status = "held"`) and the human dispatches from Idea Triage.
// (The persona-trigger `pending_trigger_fires` machinery is a DIFFERENT system and does
// not apply here — an earlier version of this comment wrongly claimed it did.)
import { getIdea, listProjects, createTask, executeTask, linkFleetTask } from '@/api/devTools/devTools';
import { decideIdeaRow } from '@/lib/decisions/rowWrites';
import { spawnSession } from '@/api/fleet/fleet';
import { useSystemStore } from '@/stores/systemStore';
import { useToastStore } from '@/stores/toastStore';
import { extractMessage, silentCatch } from '@/lib/silentCatch';
import type { DevIdea } from '@/lib/bindings/DevIdea';

export type DispatchTarget = 'runner' | 'fleet';

/**
 * The prompt a dispatched finding carries. The finding's `description` is already
 * written as an instruction (the emitters seed it that way), and the evidence is the
 * justification — an agent that can see the numbers can tell whether it actually fixed
 * the thing, instead of guessing.
 */
export function dispatchPrompt(idea: DevIdea): string {
  const lines = [idea.title];
  if (idea.description) lines.push('', idea.description);
  if (idea.evidence) {
    lines.push('', `Evidence this was raised on: ${idea.evidence}`);
    lines.push(
      'Treat those numbers as the bar: the fix has to move them, not merely look plausible.',
    );
  }
  return lines.join('\n');
}

/** Dispatch one finding. Returns a short human-readable outcome. */
export async function dispatchFinding(
  ideaId: string,
  target: DispatchTarget,
): Promise<string> {
  const idea = await getIdea(ideaId);
  if (!idea.project_id) throw new Error('Finding has no project');

  const prompt = dispatchPrompt(idea);

  // Dispatching IS a decision to do the work — reflect that, so the finding doesn't
  // sit in the triage deck pretending nobody has looked at it. Through the verdict
  // door (the same one `dispatchIdeas` uses), so the decision memory is recorded;
  // `'pending'` makes it a compare-and-swap against a verdict landing concurrently.
  if (idea.status === 'pending') {
    await decideIdeaRow(ideaId, 'accept', { seenStatus: 'pending' }).catch(
      silentCatch('dispatch:accept'),
    );
  }

  if (target === 'runner') {
    // sourceIdeaId keeps the finding↔task link that VERIFICATION depends on.
    const task = await createTask(idea.title, idea.project_id, prompt, idea.id);
    await executeTask(task.id);
    return 'queued for the Task Runner';
  }

  // fleet — open a session in the project's own working directory.
  const projects = await listProjects();
  const project = projects.find((p) => p.id === idea.project_id);
  if (!project?.root_path) throw new Error('Project has no root path for a Fleet session');

  // The session opens FIRST: a failed spawn throws here and leaves no task row behind.
  const sessionId = await spawnSession(project.root_path, [prompt]);

  // Then a task row bound to that session, so the finding↔task link (and therefore
  // VERIFICATION) works whichever executor ran it. The row carries the session id
  // from the start, so a later Start batch never runs the work the operator is
  // steering, and it completes when the session ends cleanly (an unclean end is
  // released by the orphaned-task sweep). Only a completed task makes the finding
  // verifiable. A link that fails leaves the session running unlinked: said so in
  // the outcome rather than leaving an unbound queued row the runner would pick up.
  const task = await linkFleetTask(
    sessionId,
    idea.title,
    idea.project_id,
    prompt,
    idea.id,
  ).catch((e) => {
    silentCatch('dispatch:fleetTask')(e);
    return null;
  });
  return task ? 'opened a Fleet session (task linked)' : 'opened a Fleet session (task not linked)';
}

/** Event handler: a `signal_dispatch_*` op fired. Reports the real outcome back
 *  to the automation row when one fired it (the dispatcher recorded `requested`). */
export async function handleSignalDispatchRequested(
  ideaId: string,
  target: DispatchTarget,
  automationId?: string,
): Promise<void> {
  const addToast = useToastStore.getState().addToast;
  const report = (status: 'ok' | 'failed', detail: string) => {
    if (!automationId) return;
    void import('@/api/systemOps').then((api) =>
      api
        .reportSystemOpOutcome(automationId, status, detail)
        .catch(silentCatch('dispatch:reportOutcome')),
    );
  };
  try {
    const detail = await dispatchFinding(ideaId, target);
    addToast(`Finding dispatched — ${detail}`, 'success');
    report('ok', detail);

    // Refresh so an open Triage/Runner tab reflects it immediately.
    const sys = useSystemStore.getState();
    if (sys.activeProjectId) {
      await sys.fetchIdeas(sys.activeProjectId).catch(silentCatch('dispatch:fetchIdeas'));
      await sys.fetchTasks(sys.activeProjectId).catch(silentCatch('dispatch:fetchTasks'));
    }
  } catch (e) {
    silentCatch('dispatch:run')(e);
    addToast(`Finding dispatch to ${target} failed`, 'error');
    // IPC rejects with an AppError OBJECT, not an Error: String(e) wrote
    // "[object Object]" into the automation row's outcome.
    report('failed', extractMessage(e));
  }
}
