# Recipes

A recipe is a reusable, parameterized capability definition. The shipping
product uses recipes for exactly one thing: **a browsable catalog you adopt
onto a persona**, which appends a capability to that persona's
`design_context.useCases[]` and bridges the recipe's declared knobs into the
persona's live `{{param.*}}` parameters.

> **Doc contract:** every claim below is grep-confirmable against `src/` and
> `src-tauri/` as of 2026-08-09. A large amount of recipe code exists that is
> *not* reachable from any UI — it is inventoried in
> [Dead code](#dead-code--reachable-from-no-ui) rather than described as if it
> ran. An earlier revision of this file documented that dead path as the main
> surface; if you are looking for `RecipeManager`, it was never mounted and was
> deleted on 2026-09-25, and the commands only it called were retired on
> 2026-12-08 (see Backend command surface).

## The pipeline that actually ships

```
scripts/templates/_recipe_seeds.json     (299 recipes, compiled in)
  └─ include_str! ─► src-tauri/src/engine/recipe_seed.rs   (boot, idempotent)
       └─ INSERT INTO recipe_definitions                   (key: source_template_id + source_use_case_id)
            └─ list_recipes ─► usePipelineStore().recipes
                 └─ recipeDefinitionsToRecipes()           (sub_recipes/libs/recipeAdapter.ts)
                      └─ RecipesPage catalog ─► RecipeAdoptionModal ─► useAdoption.adopt()
                           ├─ mutateUseCases(): append DesignUseCase { source_recipe_id }
                           └─ sync_capability_parameters ─► persona.parameters + injected
                                                            "## Capability Parameters" section
                                └─ per run: engine/prompt/variables.rs::replace_variables
                                            resolves {{param.<key>}}
```

Nothing between the catalog and execution goes through a "recipe execution"
code path. An adopted recipe becomes an ordinary persona capability; the
persona runner is what executes it.

### Seeding

`src-tauri/src/engine/recipe_seed.rs` embeds `scripts/templates/_recipe_seeds.json`
via `include_str!` and inserts missing rows into `recipe_definitions` on app
startup. Idempotency is keyed on the partial-unique
`(source_template_id, source_use_case_id)` index — existing rows are skipped,
with two deliberate exceptions the module documents in its header (display-name
/ category repair, and `model_override` + `model_rationale` refresh for builtin
rows). Fresh installs therefore always have the full catalog without running
the dev-time Python migration script.

## User surface — the catalog

`DesignReviewsPage.tsx` mounts `RecipesPage` (`src/features/templates/sub_recipes/`)
when the templates second-level sidebar's `recipes` entry is active. That is
the **only** recipe UI a user can reach.

| Surface | Behavior | Implementation |
| --- | --- | --- |
| Browse | Searchable/filterable catalog table, tag chips | `components/RecipesBrowseList.tsx`, `RecipesTableResults.tsx` |
| Detail | Header, needs, guardrails, how-it-runs breakdown | `components/RecipeDetailPanel.tsx`, `components/detail/*` |
| Adopt | Binding form → writes the capability onto a persona | `components/RecipeAdoptionModal.tsx`, `libs/useAdoption.ts` |
| Eligibility | Connector-based "can this persona run it" chip | `eligibility.ts`, `useEligibility.ts`, `components/EligibilityChip.tsx` |
| Adapter | `RecipeDefinition` row → rich frontend `Recipe` | `libs/recipeAdapter.ts` |
| Staleness | Flags an adopted capability whose source recipe moved on | `libs/recipeStaleness.ts` |

`RecipesPage` owns two pieces of view state (`selectedRecipeId`,
`adoptingRecipeId`) plus a lifted `search` so detail-view tag clicks can jump
back into a filtered browse. It refreshes via `usePipelineStore().fetchRecipes()`
on mount; the boot seed means that is normally a one-shot read.

`recipeDefinitionsToRecipes` is memoised — the catalog is ~299 entries and the
adapter parses each `prompt_template` once per call.

## Adoption — catalog into `design_context`

`libs/useAdoption.ts` owns both sides:

- **`adopt`** — `recipeToUseCase` substitutes the filled bindings into the
  recipe template (title, description, capability summary, notification channel
  types, suggested trigger with a cron-binding override), producing a
  `DesignUseCase` stamped with `source_recipe_id`. That use case is appended
  through `mutateUseCases`, then `sync_capability_parameters` reconciles the
  persona's parameters, then `fetchDetail` refreshes the persona.
- **`remove`** — drops every use case whose `source_recipe_id` matches, then
  re-syncs so the detached capability's parameter lines leave the injected
  prompt section.

Both are **idempotent**: the dedupe check runs *inside* the queued design_context
mutator, against the freshest use-case list, so a double-click or a stale UI
cannot append the same recipe twice. Re-adopting surfaces an "already adopted"
warning toast instead.

The Foundry (`docs/features/personas/README.md`) attaches the same catalog
recipes at creation time via `recipe_ref`s instead of going through this hook.

**Catalog audit (2026-07-06):** an 11-agent audit + adversarial verification of
all 299 seeded recipes concluded that apparent near-duplicates are NOT
mergeable — recipes remain template-bound (hardcoded event-listener names,
vendor-specific tool guidance, connector sets tied to the source template).
True dedup requires recipe parameterization first. See
`docs/architecture/recipe-catalog-audit-2026-07.md`.

For template authoring conventions, see [recipe-templates.md](recipe-templates.md).

## Recipe parameterization — `input_schema` → live persona params

Recipes declare tunable knobs per capability via each use case's `input_schema`
(264/299 seeded recipes carry one). Until 2026-07 these were **inert**: the
placeholders that consume them lived only in `sample_input`, which the promote
projection drops. They are now bridged into the persona-level parameter
mechanism (the same one templates use for `{{param.KEY}}`), so they take effect
and stay editable without a rebuild.

`src-tauri/engine/src/recipe_parameters.rs`:

1. **Derives** params from each capability's `input_schema`
   (`number→number`, `boolean→boolean`, `enum`/`select`→`select`,
   `multi_select`→`string` (comma-joined), `text`/`textarea`/`string`→`string`).
   Field default → the param's `default_value` + `value`; null and multi-select
   values are coerced so `{{param}}` never renders `null`.
2. **Merges** them **under** any existing persona parameters — template-authored
   `suggested_parameters` / `adoption_questions` or user-tuned values of the same
   key win. Across recipes, first wins. Keys are flat `<field>`, so a key shared
   by two capabilities is one shared knob.
3. **Injects** a synthesized `## Capability Parameters` block (grouped by
   capability, `- <label>: {{param.<key>}}`) into `structured_prompt.instructions`.
   Injection strips any prior copy first, so it is idempotent and re-adoption
   cannot stack duplicate blocks.
4. At run time `engine/prompt/variables.rs::replace_variables` substitutes
   `{{param.<key>}}` from `persona.parameters` on every execution — so editing a
   value in the persona parameters editor (`update_persona_parameters`) changes
   behavior with no rebuild.

### Unsupported field types are dropped

`map_param_type` returns `None` for `source_definition`, `connector_ref` and
`list[string]`. Those fields are **skipped** rather than mis-typed — a recipe
declaring one gets no editable knob for it. Across the seeded catalog that is
22 of 594 declared fields (5 `source_definition`, 16 `connector_ref`, 1
`list[string]`). Implementing the three types is separate, backlogged work.

The **gap is reported, not swallowed**. `params_from_schema` returns the
skipped fields alongside the derived params (`CapabilityParams.skipped`), and
`get_recipe_parameter_coverage` (`commands/recipes/recipe_parameter_coverage.rs`)
reports `{ declared, derived, skipped[] }` for a recipe. The catalog adoption
flow calls it right after a successful adopt and, when `skipped` is non-empty,
shows a warning toast naming how many settings could not be created and which
declared types caused it. A clean adopt still shows the plain success toast —
the warning is scoped to a genuine gap.

The supported-type list lives only in Rust, so the frontend cannot drift from
what actually runs.

A field whose `name` is missing **or blank** is ignored entirely: it would mint
a `{{param.}}` placeholder and a keyless parameters-editor row, and there is no
key to report it under. No seeded recipe has one.

A `syncCapabilityParameters` failure during adopt no longer passes silently
either — adoption still succeeds (the capability is already written), but the
toast says so instead of claiming a clean result.

### The three parameterizing paths

- **Promote / Foundry** (`build_sessions.rs`) — derives inline from the IR's
  `use_cases` before persist. Also keeps `input_schema` in
  `design_context.useCases` so a later catalog sync stays consistent.
- **`instant_adopt`** (Dev-Clone / completion-notifier) — derives from the
  hydrated `design["use_cases"]`, injects the section, and seeds params inline,
  mirroring promote.
- **Catalog quick-adopt** (`libs/useAdoption.ts`) — after appending the
  `DesignUseCase`, calls `sync_capability_parameters`, which resolves each use
  case's **authoritative** `input_schema` from the recipe row (via
  `source_recipe_id`, falling back to inline), merges under the persona's
  existing set, and idempotently re-injects the section.

The promote projection also **keeps** `capability_summary` + `tool_hints`
(previously dropped), restoring the curated one-liner the Active Capabilities
renderer prefers.

**Contract:** params remain prompt-level directives (LLM-adherence, not
code-gated), consistent with every persona-level param. Removing a capability
does **not** garbage-collect its `persona.parameters` entries — they go inert
(no section references them) and are user-removable via the parameters editor.
Design notes in `docs/architecture/recipe-parameterization-roadmap.md`.

## Build sheet — recipe starters

`match_recipes_to_intent` powers the recipe starters on the build sheet's
compose frame (Sheet · Cinema, `sub_glyph/contactSheet/cinema/useCinemaRecipes.ts`
over `sub_glyph/useRecipeStarters.ts`). While the user composes, the typed
intent is matched against the catalog and the top three matches are offered as
quiet starters under the composer. Opening one shows `RecipeAlternativeModal.tsx`;
"select as alternative" seeds the intent from the recipe and remembers the pick,
so it is not re-suggested against its own description and the running build can
say which recipe it is based on. Matching stops once the build runs.

**Telemetry — live.** Only a top match whose `above_threshold` is `true` (the
score clears `engine::recipe_matcher::SUGGESTION_THRESHOLD`, 0.90) counts as a
*suggestion*: it logs one `impression` per `recipe_id`, selecting it logs an
`accept`, dismissing it a `dismiss`. Lower-scored starters are browsing and log
nothing. Events land in `recipe_suggestion_events` and roll up via the repo function
`compute_stats` (no IPC door since 2026-12-08) into
`RecipeSuggestionStats { impressions, accepts, dismisses, accept_rate, decisive_count, sample_size, mode_2_eligible }`.
The `mode_2_eligible` gate (`accept_rate ≥ 0.5` and `decisive_count ≥ 20` over
the last 50 events) lives as constants in
`db::repos::resources::recipe_suggestions`. Note this measures **suggestion
impressions and clicks — not recipe outcomes.**

**Mode 2 ("Run now") — REMOVED 2026-09-23.** The old Glyph composer chip
(`ComposerRecipeSuggestion.tsx`) offered a "Run now" skip-build gated on
`mode_2_eligible`; its handler stashed the recipe id in
`pipelineStore.pendingPlaygroundRecipeId` and nothing ever consumed it. The chip
was deleted with the legacy build layouts and the skip-build was deliberately
not carried into the sheet. `mode_2_eligible` is still computed by the backend
but no UI reads it.

## Backend command surface

Registered Tauri commands, annotated by who calls them. Measured 2026-12-08 by
grepping each command name as a quoted string across `src/`, `scripts/` and
`tests/` (positive control: `list_recipes` in `src/api/recipes/recipes.ts`).

| Family | Commands | Caller |
| --- | --- | --- |
| Read | `list_recipes`, `get_recipe` | Catalog, `RecipeAlternativeModal` (build-sheet starters), `CompositionXray`, `useHydratedDesignResult` |
| Suggestions | `match_recipes_to_intent` | Build-sheet recipe starters, alternative modal |
| Suggestion telemetry | `log_recipe_suggestion_event` | Build-sheet starters |
| Parameter sync | `sync_capability_parameters` (persona params family) | `useAdoption` adopt + remove |
| Parameter coverage | `get_recipe_parameter_coverage` | `useAdoption` adopt (post-adopt gap notice) |
| Charters | `mint_recipe_charter`, `retire_recipe_charters` (`commands/core/responsibilities.rs`) | `useAdoption` adopt + remove |
| Outcome attribution | `get_recipe_outcome_tallies` | Backend only: the read side of the shipped provenance stamp, no UI surface yet |
| CRUD (write) | `create_recipe`, `delete_recipe` | Vault playground recipes tab (`useCredentialRecipes.ts`) |
| Generation | `get_credential_recipes`, `start_recipe_generation`, `cancel_recipe_generation` | Vault playground recipes tab (`useCredentialRecipes.ts`, `RecipeCreateFlow.tsx`, `useRecipeGenerator`) |
| Derivation | `derive_recipes_from_template` | Dev-time only: `scripts/migrate-template-usecases-to-recipes.py` calls it through the test-automation bridge. No `src/` caller |

### Retired 2026-12-08

Sixteen commands with no caller anywhere were removed, with the code only they
used. Their `src/features/recipes/**` consumers had been deleted on 2026-09-25.

| Family | Retired commands | What went with them |
| --- | --- | --- |
| Update / promote | `update_recipe`, `promote_use_case_to_recipe` | Nothing else (the repo `update` stays: the boot seeder uses it) |
| Persona links | `link_recipe_to_persona`, `unlink_recipe_from_persona`, `get_persona_recipes` | Repo `link_to_persona` / `unlink_from_persona` / `get_for_persona`, `PersonaRecipeLink`, `CreatePersonaRecipeLinkInput` |
| Execution | `execute_recipe`, `start_recipe_execution`, `cancel_recipe_execution` | `recipe_execution.rs`, the `{{key}}` renderer in `crud.rs`, `useRecipeExecution`, `RecipeExecutionInput`, `RecipeExecutionResult` |
| Versioning | `get_recipe_versions`, `start_recipe_versioning`, `cancel_recipe_versioning`, `accept_recipe_version`, `revert_recipe_version` | `recipe_versioning.rs`, the repo version fns, `useRecipeVersioning`, `RecipeVersion`, `RecipeVersionDraft` |
| Suggestion read side | `get_recipe_suggestion_stats`, `list_recipe_suggestion_events` | Nothing else: `compute_stats` / `list_recent` in `db::repos::resources::recipe_suggestions` stay as the repo-level read over a live write path |
| Parallel adoption | `adopt_recipe_for_persona` | `recipe_adoption.rs`, `engine/src/recipe_eligibility.rs`, `AdoptionResult`, `RecipeEligibility`, `RecipeEligibilityState` |

**The `persona_recipe_links` and `recipe_versions` tables stay in the schema**,
with every migration that created them. Nothing writes them now. `delete_recipe`
and the boot seeder's `retire_stale` still delete from both, and `retire_stale`
still reads `persona_recipe_links` as a guard. Dropping them would need a guarded
empty-only migration and buys nothing a user sees.

## Dead code — reachable from no UI

### 1. `src/features/recipes/**`: the superseded recipe manager (DELETED 2026-09-25)

29 files, 2,797 LOC, **zero JSX consumers outside its own subtree**. It was
superseded by `src/features/templates/sub_recipes/` (the catalog above) and
removed with its i18n keys. The Rust commands only it called were retired on
2026-12-08 (above).

### 2. The mode-2 "Run now" handoff

`pipelineStore.pendingPlaygroundRecipeId` / `setPendingPlayground` /
`consumePendingPlayground` — its only writer (`CommandPanelComposer.tsx`, the
legacy composer's "Run now") was deleted 2026-09-23, and the slot itself was
removed from `stores/slices/pipeline/recipeSlice.ts` on 2026-10-20 with the
slice's other zero-caller actions. See the build-sheet section above.

## Recipe outcome attribution

`persona_executions` carries `source_recipe_id` + `source_recipe_version`,
stamped at insert time in
`db/src/repos/execution/executions.rs::resolve_recipe_provenance`. The stamp is
**read** from the persona's existing `design_context.useCases[]` provenance
(`source_recipe_id` written by catalog adopt, `source_recipe_version` pinned by
the promote/Foundry path) — there is no new adoption-time write path, and the
unwritten `persona_recipe_links` table is not involved.

Provenance is **denormalized onto the execution row, not joined live**, because
`design_context` is mutable: detaching a capability deletes the use case, and a
live join would silently rewrite the history of every run it produced. A run's
provenance is a fact about the past.

- `create_with_idempotency` resolves and stamps; a run with no use case, no
  matching use case, or a use case never adopted from a recipe stamps **NULL**,
  never a sentinel.
- `create_retry` inherits the original run's stamp rather than re-resolving, so
  a retry stays attributed even if the capability was detached meanwhile.
- Executions predating the migration stay NULL. There is no honest backfill —
  they genuinely lack the information.

`get_recipe_outcome_tallies` (`commands/recipes/recipe_outcomes.rs`) is the one
read over it: per recipe, `runs` / `terminal` / `completed` / `failed` /
`value_delivered` / `last_run_at`, ordered by run count. Raw counts rather than
a pre-computed rate, because what belongs in the "success rate" denominator is a
product judgement; `terminal` is the honest one, since queued and running rows
are not outcomes yet. `value_delivered` (from `business_outcome`) is the
stricter bar: a run can complete and still deliver nothing.

Migration `persona_executions_recipe_provenance` is additive and guarded on both
`has_table` and `has_column`, so replaying it is a no-op.

Note that `recipe_suggestion_events` measures something different (recipe-suggestion
impressions and clicks), and `dev_llm_spend`'s coarse `source: "recipe"` tag
came from the playground execution path retired 2026-12-08 (generation still
tags it). Neither is an outcome signal.

## Relationship to templates and personas

Templates create personas; recipes are reusable capability definitions adopted
onto them. **Promotion closes the loop the other way** (UAT
F-CLIENT-OPERATOR-VIEW): the capability detail view (`UseCaseDetailExpanded`, in
the persona Use Cases tab) has a **"Save as recipe"** action calling
`promote_use_case_to_recipe` — no credential baked in, the adopter resolves
credentials. Previously the command existed but had no caller, so a built
capability could not be turned into a shareable recipe without rebuilding from
scratch.
