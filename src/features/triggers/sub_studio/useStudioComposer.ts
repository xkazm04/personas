/**
 * useStudioComposer — the Chain Studio "compose" brain, backing the unified
 * ledger (`StudioPatchbay`), which fuses the compose draft with the live
 * routing inventory in one surface.
 *
 * Owns: the localStorage draft, the armed source/target/system-op patch state,
 * the two arming effects (source+target → draft link; source+system-op → commit
 * modal), and the commit path (persona→persona link → real `chain` trigger).
 * Live routing state (existing triggers/events/subscriptions) is NOT here — it
 * stays in `routing/layouts/useRoutingState`; the ledger composes both.
 */
import { useEffect, useMemo, useRef, useState } from 'react';
import { useAgentStore } from '@/stores/agentStore';
import { useToastStore } from '@/stores/toastStore';
import { useTranslation } from '@/i18n/useTranslation';
import { attentionFor } from '@/features/home/sub_cockpit/widgets/personaStats';
import { createTrigger, deleteTrigger, dryRunTrigger, updateTrigger } from '@/api/pipeline/triggers';
import { extractMessage, silentCatch, toastCatch } from '@/lib/silentCatch';
import {
  loadDraft, saveDraft, newLinkId, LINK_CONDITION_PRESETS,
  type ChainDraft, type DraftSource, type DraftLink,
} from './libs/studioDraftModel';
import {
  commitBlocker, draftLinkToTriggerInput, formConfigToTriggerInput, linkCommitsViaForm, sameRoute,
} from './libs/studioCommit';
import type { LiveRoute } from './libs/routeCodec';
import { useSystemOpStudio } from './system_ops/useSystemOpStudio';

const NO_LIVE_ROUTES: readonly LiveRoute[] = [];

/**
 * `liveRoutes` are the committed routes the ledger already shows; a draft equal
 * to one of them is blocked as `duplicate` (it would run the target twice).
 */
export function useStudioComposer(
  onRouteCommitted?: () => void,
  liveRoutes: readonly LiveRoute[] = NO_LIVE_ROUTES,
) {
  const { t, tx } = useTranslation();
  const st = t.triggers.studio;
  const personas = useAgentStore((s) => s.personas);
  const addToast = useToastStore((s) => s.addToast);
  const systemOps = useSystemOpStudio();

  const [draft, setDraft] = useState<ChainDraft>(() => loadDraft());
  const [armedSource, setArmedSource] = useState<DraftSource | null>(null);
  const [armedTarget, setArmedTarget] = useState<string | null>(null);
  const [armedSystemOp, setArmedSystemOp] = useState<string | null>(null);
  const [commit, setCommit] = useState<{ opKind: string; triggerType: string } | null>(null);
  // Signal-source link being committed through the configure-&-commit modal
  // (the full trigger form, locked to the source's type).
  const [formCommit, setFormCommit] = useState<DraftLink | null>(null);
  const [committing, setCommitting] = useState<Set<string>>(new Set());
  // Ref mirror of `committing`: state is stale within a tick, so a double click
  // would pass a state-based guard twice.
  const inFlight = useRef<Set<string>>(new Set());

  useEffect(() => { saveDraft(draft); }, [draft]);

  // source + target persona → a draft link.
  useEffect(() => {
    if (armedSource && armedTarget) {
      setDraft((d) => ({
        ...d,
        links: [...d.links, { id: newLinkId(), source: armedSource, targetPersonaId: armedTarget, condition: null }],
      }));
      setArmedSource(null);
      setArmedTarget(null);
    }
  }, [armedSource, armedTarget]);

  // source + system-op → commit modal (system ops need a trigger, not a persona).
  useEffect(() => {
    if (armedSource && armedSystemOp) {
      const ok = armedSource.kind === 'trigger'
        && (armedSource.triggerType === 'schedule' || armedSource.triggerType === 'event_listener');
      if (ok && armedSource.kind === 'trigger') {
        setCommit({ opKind: armedSystemOp, triggerType: armedSource.triggerType });
      } else {
        addToast(st.system_event_needs_trigger, 'error');
      }
      setArmedSource(null);
      setArmedSystemOp(null);
    }
  }, [armedSource, armedSystemOp, addToast, st.system_event_needs_trigger]);

  const healthyPersonas = useMemo(() => personas.filter((p) => attentionFor(p) === null), [personas]);

  const removeLink = (id: string) =>
    setDraft((d) => ({ ...d, links: d.links.filter((l) => l.id !== id) }));
  const clearAll = () => setDraft({ version: 1, links: [] });
  const cycleCondition = (id: string) =>
    setDraft((d) => ({
      ...d,
      links: d.links.map((l) => {
        if (l.id !== id) return l;
        const i = LINK_CONDITION_PRESETS.indexOf(l.condition);
        return { ...l, condition: LINK_CONDITION_PRESETS[(i + 1) % LINK_CONDITION_PRESETS.length] ?? null };
      }),
    }));

  const commitLink = async (link: DraftLink, opts?: { silent?: boolean }): Promise<boolean> => {
    // Signal-source links need per-type config — route to the
    // configure-&-commit modal instead of committing directly.
    if (linkCommitsViaForm(link)) {
      setFormCommit(link);
      return false;
    }
    // Second line of defence behind the disabled button: never commit a route
    // that is already live (the ledger may have reloaded since render).
    if (commitBlocker(link, liveRoutes) === 'duplicate') return false;
    const input = draftLinkToTriggerInput(link);
    if (!input) return false;
    // A hand-drawn persona chain used to go live the instant it was drawn,
    // while the MINED cable next door walks create-disabled -> dry-run ->
    // enable (`useAutomationSuggestions.accept`). Same door and the same risk:
    // a stale source persona id or an unresolvable `jsonpath` condition is
    // caught by nothing else, and `engine/chain.rs` treats an unresolvable path
    // as non-matching rather than as an error, so a broken chain is silent.
    // Marketplace links are fully specified by the subscription and keep the
    // direct path.
    const gated = link.source.kind === 'persona';
    if (inFlight.current.has(link.id)) return false;
    inFlight.current.add(link.id);
    setCommitting((s) => new Set(s).add(link.id));
    let createdId: string | null = null;
    try {
      const created = await createTrigger(gated ? { ...input, enabled: false } : input);
      createdId = created.id;
      if (gated) {
        const dry = await dryRunTrigger(created.id);
        if (!dry.valid) {
          // Honest rollback, same as the mined path: no half-wired routes, and
          // the draft link stays so the user can fix and retry.
          await deleteTrigger(created.id, link.targetPersonaId).catch(
            silentCatch('useStudioComposer:commitLink:cleanup'),
          );
          const failed = dry.validation.checks.find((c) => !c.passed);
          addToast(tx(st.ghost_dry_run_failed, { error: failed?.message ?? '' }), 'error');
          return false;
        }
        await updateTrigger(created.id, link.targetPersonaId, { enabled: true });
      }
      setDraft((d) => ({ ...d, links: d.links.filter((l) => l.id !== link.id) }));
      if (!opts?.silent) { addToast(st.route_committed, 'success'); onRouteCommitted?.(); }
      return true;
    } catch (e) {
      if (gated && createdId) {
        await deleteTrigger(createdId, link.targetPersonaId).catch(
          silentCatch('useStudioComposer:commitLink:cleanup'),
        );
      }
      toastCatch('useStudioComposer:commitLink', st.route_commit_failed)(e);
      return false;
    } finally {
      inFlight.current.delete(link.id);
      setCommitting((s) => { const n = new Set(s); n.delete(link.id); return n; });
    }
  };

  /**
   * Create the trigger for the modal-hosted signal-source commit. Returns an
   * error string for the form's inline error slot (undefined = success), so
   * failures render where the user is looking instead of as a toast behind
   * the modal.
   */
  const commitFormLink = async (
    triggerType: string,
    config: Record<string, unknown>,
  ): Promise<string | undefined> => {
    const link = formCommit;
    if (!link) return undefined;
    try {
      await createTrigger(formConfigToTriggerInput(link, triggerType, config));
      setDraft((d) => ({ ...d, links: d.links.filter((l) => l.id !== link.id) }));
      setFormCommit(null);
      addToast(st.route_committed, 'success');
      onRouteCommitted?.();
      return undefined;
    } catch (e) {
      // The form resolves this string (resolveErrorTranslated). An IPC
      // rejection is an AppError object, so String(e) handed it "[object Object]";
      // an empty string would read as success and close nothing.
      return extractMessage(e) || st.route_commit_failed;
    }
  };

  /** Update the JSONPath params backing a link's `output_match` condition. */
  const setLinkOutputMatch = (id: string, path: string, expected: string) =>
    setDraft((d) => ({
      ...d,
      links: d.links.map((l) => (l.id === id ? { ...l, outputMatch: { path, expected } } : l)),
    }));

  // Direct-committable links only (persona sources) — signal-source links
  // need the interactive modal, so "Save all" can't include them.
  // Blocked drafts (incl. duplicates of a live route) are skipped.
  const committableLinks = draft.links.filter(
    (l) => commitBlocker(l, liveRoutes) === null && !linkCommitsViaForm(l),
  );

  const commitAll = async () => {
    // The live routes do not reload mid-batch, so a draft equal to one this
    // batch already committed is a duplicate too.
    const committed: DraftLink[] = [];
    for (const link of committableLinks) {
      if (committed.some((c) => sameRoute(link, c))) continue;
      if (await commitLink(link, { silent: true })) committed.push(link);
    }
    // Reports what actually went live, not what was attempted.
    const n = committed.length;
    if (n > 0) { addToast(tx(st.routes_committed, { count: n }), 'success'); onRouteCommitted?.(); }
  };

  return {
    t, tx, st,
    personas, healthyPersonas, addToast,
    draft, removeLink, clearAll, cycleCondition,
    armedSource, setArmedSource,
    armedTarget, setArmedTarget,
    armedSystemOp, setArmedSystemOp,
    committing, commitLink, commitAll, committableLinks,
    commit, setCommit,
    formCommit, setFormCommit, commitFormLink, setLinkOutputMatch,
    systemOpKinds: systemOps.kinds,
    automations: systemOps.automations,
    refreshAutomations: systemOps.refresh,
    toggleAutomation: systemOps.toggle,
    removeAutomation: systemOps.remove,
    runAutomationNow: systemOps.runNow,
  };
}

export type StudioComposer = ReturnType<typeof useStudioComposer>;
