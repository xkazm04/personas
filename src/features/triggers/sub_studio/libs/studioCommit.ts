/**
 * studioCommit — maps a Chain Studio draft link to a real backend trigger.
 *
 * Two commit paths:
 *  · Persona→persona links commit DIRECTLY as a `chain` trigger on the TARGET
 *    persona, bound to the source via `source_persona_id`, with the link
 *    condition mapped onto the backend `ChainCondition` (any / success /
 *    failure / jsonpath). The target runs when the source completes and the
 *    condition holds. See docs/plans/studio-supersedes-builder.md (Phase 1).
 *  · Signal-source links (schedule / webhook / polling / …) commit through the
 *    Studio's configure-&-commit modal, which hosts the full trigger form
 *    (`TriggerAddForm`) locked to the source's type — the form collects the
 *    per-type config (cron, url, secret, …) with its real validation, and the
 *    trigger is created on the TARGET persona. See `linkCommitsViaForm`.
 *
 * `output_match` maps to the backend `jsonpath` condition (engine/chain.rs):
 * the draft carries `outputMatch: { path, expected }`; the route is
 * committable once both are filled. Conditions only gate persona-completion
 * sources — signal-source links ignore the condition field (a schedule has no
 * upstream output to match).
 */
import type { DraftLink } from './studioDraftModel';
import { FORM_COMMITTABLE_SOURCE_TYPES, type LiveRoute } from './routeCodec';

// The write side lives in routeCodec beside its inverse (triggersToRoutes);
// re-exported so existing call sites keep this import path.
export { FORM_COMMITTABLE_SOURCE_TYPES, draftLinkToTriggerInput, formConfigToTriggerInput } from './routeCodec';

export type CommitBlocker = 'signal_source' | 'output_match' | 'duplicate';

/** The route-defining part shared by a draft link and a decoded live route. */
type RouteShape = Pick<DraftLink, 'source' | 'targetPersonaId' | 'condition' | 'outputMatch'>;

/**
 * True when `a` and `b` describe the same directly-committed route, i.e.
 * committing `a` beside `b` would make the target run twice per event.
 *
 *  · persona -> persona: same source persona, same target, same condition and,
 *    for `output_match`, the same (trimmed) path and expected value. A link
 *    differing only in condition is a different route and stays committable.
 *  · Marketplace feed: same `shared:<slug>` on the same target.
 *
 * Signal sources (schedule, webhook, ...) are never duplicates by shape: two
 * schedules into one persona are legitimately different routes, told apart by
 * the config the form collects.
 */
export function sameRoute(a: RouteShape, b: RouteShape): boolean {
  if (a.targetPersonaId !== b.targetPersonaId) return false;
  if (a.source.kind === 'marketplace') {
    return b.source.kind === 'marketplace' && a.source.slug === b.source.slug;
  }
  if (a.source.kind !== 'persona' || b.source.kind !== 'persona') return false;
  if (a.source.personaId !== b.source.personaId || a.condition !== b.condition) return false;
  if (a.condition !== 'output_match') return true;
  const norm = (om: RouteShape['outputMatch']) => `${om?.path.trim() ?? ''}\u0000${om?.expected.trim() ?? ''}`;
  return norm(a.outputMatch) === norm(b.outputMatch);
}

/** The live route a draft link would duplicate, or null. */
export function duplicateOf(link: DraftLink, liveRoutes: readonly LiveRoute[]): LiveRoute | null {
  return liveRoutes.find((r) => sameRoute(link, r)) ?? null;
}

/** True when the link commits through the configure-&-commit modal. */
export function linkCommitsViaForm(link: DraftLink): boolean {
  return link.source.kind === 'trigger' && FORM_COMMITTABLE_SOURCE_TYPES.has(link.source.triggerType);
}

/**
 * Why a link can't be committed yet — `null` when it's committable.
 *
 * `liveRoutes` are the committed routes (routeCodec.triggersToRoutes). A draft
 * equal to one of them is `duplicate`: the engine evaluates every chain row on
 * its own (db/src/chain.rs evaluate_chain_triggers), so a second identical row
 * runs the target twice per completion. The ledger loads a first page of
 * triggers, so a duplicate of a route outside that page is not seen here.
 */
export function commitBlocker(link: DraftLink, liveRoutes: readonly LiveRoute[] = []): CommitBlocker | null {
  if (link.source.kind === 'marketplace') {
    // fully specified — direct commit, unless the feed already wakes this target
    return duplicateOf(link, liveRoutes) ? 'duplicate' : null;
  }
  if (link.source.kind !== 'persona') {
    return linkCommitsViaForm(link) ? null : 'signal_source';
  }
  if (link.condition === 'output_match') {
    const om = link.outputMatch;
    if (!(om && om.path.trim() && om.expected.trim())) return 'output_match';
  }
  return duplicateOf(link, liveRoutes) ? 'duplicate' : null;
}
