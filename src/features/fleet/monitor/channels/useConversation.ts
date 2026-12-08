import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { usePipelineStore } from '@/stores/pipelineStore';
import { channelKey, EMPTY_CHANNEL } from '@/stores/slices/pipeline/channelSlice';
import { useChannelSubscription } from '@/features/teams/sub_collab/useTeamChannel';
import { listTeamDeliberations } from '@/api/pipeline/teamDeliberations';
import {
  createTeamAssignment,
  decomposeTeamAssignmentGoal,
  startTeamAssignment,
} from '@/api/pipeline/assignments';
import { silentCatch, toastCatch } from '@/lib/silentCatch';
import { useMonitorVisible } from '../monitorVisibility';
import type { TeamDeliberation } from '@/lib/bindings/TeamDeliberation';
import {
  buildConversation,
  nextPromptBatch,
  type AssignProposal,
  type ConversationRow,
  reconcileRows,
  rowKeyForItem,
  type QueuedPrompt,
} from './conversationModel';

/* ----------------------------------------------------------------------------
 * ONE TEAM'S CONVERSATION — data for both variants.
 *
 * Reads the shared channel cache (P0) at TWO keys: the blended conversation, and
 * the deliberation turns, which P1 made opt-in precisely so they'd stop leaking
 * into the chat. Merging them here is a deliberate act, not an accident — the
 * conversation WANTS the turns (D1: capability work and improvement dialog
 * interleave), it just wants them clustered into one card rather than sprayed
 * across the timeline as anonymous persona posts.
 * -------------------------------------------------------------------------- */

const DELIB_KINDS = ['deliberation'] as const;

export function useConversation(teamId: string | null, focusItemId?: string | null) {
  // The Monitor is hidden, not unmounted, on close (`monitorVisibility.ts`), and
  // each subscription is a key the shared channel poll re-reads every 15s. The
  // deliberation key has no other subscriber, so a closed Monitor parked on
  // Conversations kept querying it for nobody. Released while hidden; the cache
  // stays, and re-subscribing on show refetches a key older than one poll.
  const visible = useMonitorVisible();
  const ids = useMemo(() => (teamId && visible ? [teamId] : []), [teamId, visible]);
  useChannelSubscription(ids);
  useChannelSubscription(ids, [...DELIB_KINDS]);

  const loadOlderChannel = usePipelineStore((s) => s.loadOlderChannel);
  const sendChannelDirective = usePipelineStore((s) => s.sendChannelDirective);
  const markChannelSeen = usePipelineStore((s) => s.markChannelSeen);
  const refreshChannel = usePipelineStore((s) => s.refreshChannel);

  const [deliberations, setDeliberations] = useState<TeamDeliberation[]>([]);
  const [proposals, setProposals] = useState<AssignProposal[]>([]);
  // The composer's outbox. Prompts land here the instant Enter is pressed and
  // drain one post at a time, so the composer never has to be disabled.
  const [queue, setQueue] = useState<QueuedPrompt[]>([]);
  // The row the page-flip should pose against — the newest thing the operator
  // themselves put in the conversation, or the line a deep link arrived on.
  const [pinKey, setPinKey] = useState<string | null>(null);

  // C2: subscribe to this team's two cache entries only — a whole-map selector
  // made every OTHER team's poll re-render the open conversation. The state
  // object keeps identity on a quiet refresh (C1), so these selectors bail.
  const talk =
    usePipelineStore((s) => (teamId ? s.channels[channelKey(teamId)] : undefined)) ?? EMPTY_CHANNEL;
  const turns =
    usePipelineStore((s) => (teamId ? s.channels[channelKey(teamId, [...DELIB_KINDS])] : undefined)) ??
    EMPTY_CHANNEL;

  // The deliberation OBJECTS (topic, status, round, cost) — the turns alone
  // don't carry them.
  useEffect(() => {
    if (!teamId) {
      setDeliberations([]);
      return;
    }
    let cancelled = false;
    listTeamDeliberations(teamId)
      .then((d) => {
        if (!cancelled) setDeliberations(d);
      })
      .catch(silentCatch('conversation:deliberations'));
    return () => {
      cancelled = true;
    };
  }, [teamId, turns.items.length]);

  const delibIndex = useMemo(() => {
    const m = new Map<string, TeamDeliberation>();
    for (const d of deliberations) m.set(d.id, d);
    return m;
  }, [deliberations]);

  // The previous row list, kept so a rebuild can hand back the objects it
  // already minted for the rows that did not change (see `reconcileRows`). A
  // ref rather than state: it is a memo cache, never something a render reads
  // on its own.
  const lastRows = useRef<ConversationRow[]>([]);

  const rows: ConversationRow[] = useMemo(() => {
    const merged = [...talk.items, ...turns.items].sort(
      (a, b) => b.at.localeCompare(a.at) || b.id.localeCompare(a.id),
    );
    const base = buildConversation(merged);
    // Pending proposals are local-only until Confirm creates the assignment, so
    // they append at the end rather than living in the channel. Only THIS
    // team's: the hook outlives a project switch, and a goal routed for one
    // team rendered in the next one's thread, where Confirm launched it.
    for (const p of proposals) {
      if (p.teamId !== teamId) continue;
      base.push({ kind: 'proposal', key: `prop:${p.goal}`, at: '', proposal: p });
    }
    // Queued prompts are the newest thing in the conversation by definition —
    // they have not been sent yet — so they sit at the very bottom, after the
    // proposals, in the order they were typed. Only THIS team's, for the same
    // reason as the proposals: the outbox outlives a project switch.
    for (const p of queue) {
      if (p.teamId !== teamId) continue;
      base.push({ kind: 'queued', key: `queued:${p.id}`, at: '', prompt: p });
    }
    // One arriving message used to replace EVERY row object, so every visible
    // memoized card re-rendered even though only the last one had changed.
    const next = reconcileRows(lastRows.current, base);
    lastRows.current = next;
    return next;
  }, [talk.items, turns.items, proposals, queue, teamId]);

  // DEEP LINK ONTO THE LINE. A pop-up's preset used to name a team and stop
  // there, so the reader landed in a clustered, oldest-first conversation and
  // still had to find the message they had just clicked. The item id resolves
  // to the row that HOLDS it — clustering means that row's key is usually not
  // the item's — and arms the same pin the composer's page-flip uses.
  //
  // Once per link, and only when the row is actually loaded: an item outside
  // the paged window resolves to nothing, which is a reason to pin nothing
  // rather than to pose the wrong row. The ref makes the arming an edge, so a
  // later send is free to re-pin and the link never fights it.
  const focusedItem = useRef<string | null>(null);
  useEffect(() => {
    if (!focusItemId) return;
    if (focusedItem.current === focusItemId) return;
    const key = rowKeyForItem(rows, focusItemId);
    if (!key) return;
    focusedItem.current = focusItemId;
    setPinKey(key);
  }, [focusItemId, rows]);

  const loadOlder = useCallback(() => {
    if (teamId) void loadOlderChannel(channelKey(teamId));
  }, [teamId, loadOlderChannel]);

  const addProposal = useCallback((p: AssignProposal) => setProposals((ps) => [...ps, p]), []);

  /* ── THE OUTBOX ──────────────────────────────────────────────────────────
   * Enqueue always accepts; a drain effect posts one batch at a time.
   *
   * Implemented here rather than layered on `useAthenaChatQueue`
   * (`companions/athena/chat/athenaChatQueue.ts`), which is the only other
   * non-blocking composer in the app: that hook reads and writes
   * `useAthenaStore` directly — the queue lives in Athena's own store, keyed
   * by her conversation ids — so reusing it would mean a channel importing the
   * companion's state, which is the feature-to-feature edge the catalog exists
   * to prevent. What carries over is the SHAPE (accept always, drain on the
   * in-flight edge, FIFO), not the code.
   * ------------------------------------------------------------------------ */

  /** Accept a prompt. Returns the row key so the caller can pose against it. */
  const enqueue = useCallback(
    (text: string, goal: boolean, onPosted?: () => void): string | null => {
      const body = text.trim();
      if (!body || !teamId) return null;
      const id = `q-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
      // Stamped with the team it was typed in, so a project switch neither
      // drops it nor redirects it.
      setQueue((q) => [...q, { id, teamId, text: body, goal, phase: 'queued', onPosted }]);
      const key = `queued:${id}`;
      setPinKey(key);
      return key;
    },
    [teamId],
  );

  /** A failed row is the operator's to retry or to drop; nothing retries itself
   *  behind them, because a directive posted twice is not a recoverable error. */
  const retryPrompt = useCallback(
    (id: string) =>
      setQueue((q) => q.map((p) => (p.id === id ? { ...p, phase: 'queued' as const } : p))),
    [],
  );
  const dropPrompt = useCallback((id: string) => setQueue((q) => q.filter((p) => p.id !== id)), []);

  // Switching projects resets only the page-flip pin. The outbox used to be
  // cleared here too, which silently discarded every prompt the operator had
  // already been told was accepted (the draft is cleared at Enter, so the text
  // existed nowhere else) and erased the `failed` rows they owned. Each prompt
  // now carries its team, drains to it, and renders only in its own thread.
  useEffect(() => {
    setPinKey(null);
  }, [teamId]);

  // One batch in flight at a time, across every team. The ref is not redundant
  // with the `sending` phase: StrictMode re-invokes this effect before the
  // phase write has been committed, and a directive posted twice is not
  // something a refetch undoes.
  const draining = useRef<string | null>(null);
  useEffect(() => {
    const batch = nextPromptBatch(queue);
    if (!batch) return;
    // The prompt's own team, never the open one.
    const target = batch.teamId;
    const token = batch.ids.join(',');
    if (draining.current === token) return;
    draining.current = token;

    const ids = new Set(batch.ids);
    setQueue((q) => q.map((p) => (ids.has(p.id) ? { ...p, phase: 'sending' as const } : p)));

    const settle = (ok: boolean) => {
      draining.current = null;
      setQueue((q) =>
        ok
          ? q.filter((p) => !ids.has(p.id))
          : q.map((p) => (ids.has(p.id) ? { ...p, phase: 'failed' as const } : p)),
      );
    };

    const run = batch.goal
      ? decomposeTeamAssignmentGoal(target, batch.body).then((steps) => {
          addProposal({
            // The team the batch was drained for, not the one open when the
            // decomposition comes back.
            teamId: target,
            goal: batch.body,
            steps: steps.map((s) => ({
              title: s.title,
              description: s.description,
              suggestedPersonaId: s.suggestedPersonaId ?? null,
            })),
            status: 'pending',
          });
        })
      : sendChannelDirective(target, batch.body);

    run.then(
      () => {
        settle(true);
        // Only a landed directive summons anyone: the handoff rides the drain's
        // success, not the keystroke that enqueued it.
        for (const cb of batch.afterPost) cb();
      },
      (e: unknown) => {
        settle(false);
        // The row carries the failure; the toast carries the reason. Both,
        // because a marked row with no explanation is only half an answer.
        toastCatch(batch.goal ? 'conversation:decompose' : 'conversation:send')(e);
      },
    );
  }, [queue, sendChannelDirective, addProposal]);

  const dropProposal = useCallback(
    (goal: string) => setProposals((ps) => ps.filter((p) => p.teamId !== teamId || p.goal !== goal)),
    [teamId],
  );

  /** Confirm → the proposal becomes a real, running assignment. */
  const confirmProposal = useCallback(
    async (p: AssignProposal) => {
      // The proposal's own team: it is the one the goal was routed for.
      const owner = p.teamId;
      const same = (x: AssignProposal) => x.teamId === owner && x.goal === p.goal;
      setProposals((ps) => ps.map((x) => (same(x) ? { ...x, status: 'launching' } : x)));
      try {
        // A retry after a failed START reuses the assignment the first press
        // already created: creating again left one orphaned, never-started
        // assignment per retry beside the one that finally ran.
        const assignmentId = p.assignmentId ?? (await createTeamAssignment({
          teamId: owner,
          title: p.goal.slice(0, 60),
          goal: p.goal,
          matchStrategy: 'llm_eval',
          maxParallelSteps: 16,
          source: 'team_ui',
          companionOpId: null,
          goalId: null,
          steps: p.steps.map((s) => ({
            title: s.title,
            description: s.description,
            // Personas are re-resolved at run time — the preview's suggestion is
            // a routing hint, not a binding (this mirrors the old console).
            assignedPersonaId: null,
            assignedUseCaseId: null,
            dependsOnIndices: null,
          })),
        })).id;
        // Recorded before the start, so a failed start keeps it for the retry.
        setProposals((ps) => ps.map((x) => (same(x) ? { ...x, assignmentId } : x)));
        await startTeamAssignment(assignmentId);
        // The assignment now speaks for itself in the channel.
        setProposals((ps) => ps.filter((x) => !same(x)));
        void refreshChannel(channelKey(owner));
      } catch (e) {
        toastCatch('conversation:confirm')(e);
        setProposals((ps) => ps.map((x) => (same(x) ? { ...x, status: 'pending' } : x)));
      }
    },
    [refreshChannel],
  );

  const markSeen = useCallback(() => {
    if (teamId) markChannelSeen(teamId);
  }, [teamId, markChannelSeen]);

  // Memoized so consumers can use the object itself as a dependency —
  // ConversationBriefing's renderRow previously re-minted every render because
  // this literal was fresh each time, which re-rendered every visible row.
  return useMemo(
    () => ({
      rows,
      delibIndex,
      loaded: talk.loaded,
      posting: talk.posting,
      hasMore: !talk.exhausted,
      loadOlder,
      enqueue,
      retryPrompt,
      dropPrompt,
      pinKey,
      markSeen,
      addProposal,
      dropProposal,
      confirmProposal,
    }),
    [
      rows, delibIndex, talk.loaded, talk.posting, talk.exhausted, pinKey,
      loadOlder, enqueue, retryPrompt, dropPrompt, markSeen, addProposal,
      dropProposal, confirmProposal,
    ],
  );
}
