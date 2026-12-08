import { useCallback, useState } from 'react';
import { mutateUseCases } from '@/hooks/design/core/useDesignContextMutator';
import { useAgentStore } from '@/stores/agentStore';
import { useToastStore } from '@/stores/toastStore';
import { toastCatch, silentCatch, silentCatchNull } from '@/lib/silentCatch';
import { syncCapabilityParameters } from '@/api/agents/personaParameters';
import { mintRecipeCharter, retireRecipeCharters } from '@/api/agents/responsibilities';
import { useTranslation } from '@/i18n/useTranslation';
import type { DesignUseCase, NotificationChannel } from '@/lib/types/frontendTypes';
import type { Recipe, BindingValue } from '../types';
import { substituteDeep } from './substituteBindings';
import { coverageGap, getRecipeParameterCoverage } from './parameterCoverage';

interface AdoptionResult {
  /** ID of the newly-created use case in the persona's design_context. */
  useCaseId: string;
}

/**
 * Hook owning the recipe adopt/remove side effects. Caller passes:
 *   - target persona id
 *   - recipe to adopt (or its id to remove)
 *   - filled binding values
 *
 * `adopt` substitutes bindings into `recipe.template`, materialises a
 * `DesignUseCase`, appends it to the persona's `design_context.useCases`,
 * mints its charter (the prompt's capability surface since the manifest
 * rebase; `remove` retires it), and refreshes the persona detail so SigilGrid (or Grid/Glyph) reflects
 * the new capability immediately. It is IDEMPOTENT per recipe: the dedupe
 * check runs inside the queued mutator (against the freshest use-case
 * list), so a double-click or a stale UI can never append the same recipe
 * twice (pre-hardening, every re-adopt silently created a duplicate UC).
 *
 * `remove` is the symmetric detach: it drops every use case whose
 * `source_recipe_id` matches, which also un-lights the "Adopted" badge
 * derived from that provenance.
 *
 * `pending` tracks the in-flight state so callers can disable their
 * buttons while a mutation runs.
 *
 * NOTE: the full `AdoptionMetadata` envelope is still not persisted — the
 * `DesignUseCase` shape doesn't carry it. What IS persisted is the
 * provenance pair the staleness check needs: `source_recipe_id` and
 * `source_recipe_version`.
 */
export function useAdoption() {
  const { t, tx } = useTranslation();
  const fetchDetail = useAgentStore((s) => s.fetchDetail);
  const [pending, setPending] = useState(false);

  const adopt = useCallback(
    async (
      personaId: string,
      recipe: Recipe,
      values: Record<string, BindingValue | undefined>,
    ): Promise<AdoptionResult | null> => {
      setPending(true);
      try {
        const newUseCase = recipeToUseCase(recipe, values);
        // Dedupe INSIDE the queued mutator: it sees the latest use-case
        // list (after any prior queued writes), so this is the race-safe
        // spot — not a pre-flight check against possibly-stale UI state.
        let alreadyAdopted = false;
        let adoptedUseCaseId = newUseCase.id;
        const outcome = await mutateUseCases(personaId, (existing) => {
          const prior = existing.find((uc) => uc.source_recipe_id === recipe.id);
          if (prior) {
            alreadyAdopted = true;
            adoptedUseCaseId = prior.id;
            return existing;
          }
          return [...existing, newUseCase];
        });
        if (!outcome.applied) throw new Error(outcome.reason);
        // Mint the charter: since the manifest rebase the charter roster is
        // the prompt's capability surface, so a use case alone never reaches
        // the agent. Idempotent server-side, so a re-adopt also heals an
        // earlier adopt whose mint failed. Best-effort like the param sync
        // below, but never invisible: a failure is reported in the toast.
        let charterFailed = false;
        await mintRecipeCharter(personaId, adoptedUseCaseId).catch((err) => {
          charterFailed = true;
          silentCatch('useAdoption:adopt:mintCharter')(err);
        });
        if (alreadyAdopted) {
          if (!charterFailed) await fetchDetail(personaId);
          useToastStore.getState().addToast(
            tx(t.recipes_catalog.already_adopted_toast, { title: recipe.name }),
            'warning',
          );
          return null;
        }
        // Reconcile persona.parameters + the injected `## Capability Parameters`
        // section from the recipe's input_schema (Gap 2). Idempotent and
        // best-effort — a parameterization failure must not fail the adopt.
        // But it must not be INVISIBLE either: this used to be a bare
        // silentCatch, so adoption reported success while the capability
        // landed with no knobs at all and no signal anywhere.
        let paramSyncFailed = false;
        await syncCapabilityParameters(personaId).catch((err) => {
          paramSyncFailed = true;
          silentCatch('useAdoption:adopt:syncParams')(err);
        });
        await fetchDetail(personaId);

        // Even on success, some declared settings may not have become knobs:
        // three input_schema types are unimplemented and get dropped. That is
        // EXPECTED and partial, so it warns rather than erroring — the toast is
        // scoped to a real gap, never fired for a clean adopt.
        const gap = paramSyncFailed
          ? null
          : coverageGap(
              await getRecipeParameterCoverage(recipe.id).catch(
                silentCatchNull('useAdoption:adopt:coverage'),
              ),
            );

        const { addToast } = useToastStore.getState();
        if (charterFailed) {
          addToast(
            tx(t.recipes_catalog.adopted_charter_failed_toast, { title: newUseCase.title }),
            'warning',
          );
        } else if (paramSyncFailed) {
          addToast(
            tx(t.recipes_catalog.adopted_params_failed_toast, { title: newUseCase.title }),
            'warning',
          );
        } else if (gap) {
          addToast(
            tx(t.recipes_catalog.adopted_params_partial_toast, {
              title: newUseCase.title,
              missing: gap.missing,
              declared: gap.declared,
              types: gap.types.join(', '),
            }),
            'warning',
          );
        } else {
          addToast(
            tx(t.recipes_catalog.adopted_toast, { title: newUseCase.title }),
            'success',
          );
        }
        return { useCaseId: newUseCase.id };
      } catch (err) {
        toastCatch('useAdoption:adopt')(err);
        return null;
      } finally {
        setPending(false);
      }
    },
    [fetchDetail, t, tx],
  );

  const remove = useCallback(
    async (personaId: string, recipe: Pick<Recipe, 'id' | 'name'>): Promise<boolean> => {
      setPending(true);
      try {
        let removedAny = false;
        const outcome = await mutateUseCases(personaId, (existing) => {
          const kept = existing.filter((uc) => uc.source_recipe_id !== recipe.id);
          removedAny = kept.length !== existing.length;
          return kept;
        });
        if (!outcome.applied) throw new Error(outcome.reason);
        if (!removedAny) return false; // nothing to detach — stale UI, no-op
        // Retire the charter(s) the adopt minted, or the agent keeps holding
        // a capability the catalog shows as removed.
        let charterFailed = false;
        await retireRecipeCharters(personaId, recipe.id).catch((err) => {
          charterFailed = true;
          silentCatch('useAdoption:remove:retireCharter')(err);
        });
        // Re-sync so the removed capability's parameter lines drop out of the
        // injected section (its params stay, inert, per the documented contract).
        // A failure here leaves the detached capability's lines in the prompt,
        // which the user cannot see and would not otherwise be told about.
        let paramSyncFailed = false;
        await syncCapabilityParameters(personaId).catch((err) => {
          paramSyncFailed = true;
          silentCatch('useAdoption:remove:syncParams')(err);
        });
        await fetchDetail(personaId);
        const message = charterFailed
          ? tx(t.recipes_catalog.removed_charter_failed_toast, { title: recipe.name })
          : paramSyncFailed
            ? tx(t.recipes_catalog.removed_params_failed_toast, { title: recipe.name })
            : tx(t.recipes_catalog.removed_toast, { title: recipe.name });
        useToastStore.getState().addToast(
          message,
          charterFailed || paramSyncFailed ? 'warning' : 'success',
        );
        return true;
      } catch (err) {
        toastCatch('useAdoption:remove')(err);
        return false;
      } finally {
        setPending(false);
      }
    },
    [fetchDetail, t, tx],
  );

  return { adopt, remove, pending };
}

/** Project a `Recipe` + filled bindings into a `DesignUseCase` ready to
 *  drop into `design_context.useCases`. Pure — no side effects. */
export function recipeToUseCase(
  recipe: Recipe,
  values: Record<string, BindingValue | undefined>,
): DesignUseCase {
  const bindings = recipe.bindings;
  const tpl = recipe.template;

  // Substitute all placeholder strings in the template fields the use case
  // carries. `promptTemplate` is not one of them: DesignUseCase has no prompt
  // field, and the charter minted from this use case derives its procedure
  // from capability_summary + description.
  const title = substituteDeep(tpl.title, values, bindings);
  const description = substituteDeep(tpl.description, values, bindings);
  const capabilitySummary = substituteDeep(tpl.capabilitySummary, values, bindings);

  // Build NotificationChannel[] from the recipe's declared types. Concrete
  // routing (channel id, credential id) is a Phase 3g concern — for now we
  // produce stub channels with empty config so the persona's runtime knows
  // *what kind* of notification to send, even if the *where* still needs
  // wiring through the existing channel picker.
  const channels: NotificationChannel[] = tpl.notificationChannelTypes.map((type) => ({
    type,
    enabled: true,
    config: {},
  }));

  // Suggested trigger may carry a placeholder cron from the user's binding
  // (e.g. "briefTime" maps to a cron preset string). When the recipe
  // declares a `briefTime` / `sendTime` / `pollingFrequency` binding that
  // resolves to a cron expression, that wins over the template's static
  // cron. Heuristic: take the first cron-typed binding's value if set.
  const cronOverride = pickCronFromBindings(recipe, values);
  const suggested_trigger = tpl.suggestedTrigger
    ? {
        type: tpl.suggestedTrigger.type,
        cron: cronOverride ?? tpl.suggestedTrigger.cron,
        description: tpl.suggestedTrigger.description,
      }
    : undefined;

  return {
    id: `uc-${cryptoRandomId()}`,
    title,
    description,
    capability_summary: capabilitySummary,
    category: tpl.category,
    execution_mode: 'e2e',
    enabled: true,
    suggested_trigger,
    notification_channels: channels.length > 0 ? channels : undefined,
    tool_hints: tpl.toolHints,
    generation_settings: tpl.generationSettings,
    sample_input: undefined,
    input_schema: undefined,
    // Provenance: lets the catalog show which recipes this persona already
    // adopted, and republish flows reconcile against the source.
    //
    // The VERSION is as load-bearing as the id: `isRecipeStale` refuses to
    // flag an adoption with no pinned version (it cannot prove the persona is
    // behind, and a false "update" nag is worse than silence). Omitting it
    // here therefore disabled the entire staleness feature - every adoption
    // was permanently unflaggable, and `RecipeDetailPanel` read a field that
    // was never written.
    source_recipe_id: recipe.id,
    source_recipe_version: recipe.version,
  } satisfies DesignUseCase as DesignUseCase;
}

function pickCronFromBindings(
  recipe: Recipe,
  values: Record<string, BindingValue | undefined>,
): string | undefined {
  for (const b of recipe.bindings) {
    if (b.kind.type !== 'cron' && b.kind.type !== 'enum') continue;
    const v = values[b.variable];
    if (typeof v === 'string' && /^[\d*/,\-\s]+$/.test(v) && v.includes('*')) {
      return v;
    }
  }
  return undefined;
}

function cryptoRandomId(): string {
  // crypto.randomUUID is available in modern browsers + the Tauri webview;
  // avoid importing a dep just for this.
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID();
  }
  return `${Date.now()}-${Math.random().toString(36).slice(2, 9)}`;
}
