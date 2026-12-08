//! Tauri command surface for living-agent responsibilities (spark
//! `living-agent-core`, WP3). Thin `require_auth_sync` + delegation wrappers,
//! mirroring `dev_workspaces.rs` conventions: validation and merge logic live
//! in `personas_engine::responsibility`, storage in
//! `db::repos::core::{responsibilities, attention_ledger}`.
//!
//! The attention LOOP lands in WP5; `list_attention_ledger` is the read door
//! that ships now so the UI can render the ledger from day one.

use std::sync::Arc;
use tauri::State;

use crate::db::models::{
    AttentionLedgerEntry, CreatePersonaResponsibilityInput, PersonaResponsibility,
    ResponsibilityMeasured, ResponsibilityStatus, UpdatePersonaResponsibilityInput,
};
use crate::db::repos::core::attention_ledger;
use crate::db::repos::core::responsibilities as repo;
use crate::db::DbPool;
use crate::error::AppError;
use crate::ipc_auth::{require_auth, require_auth_sync};
use crate::AppState;

/// A persona's charters, newest first; retired ones only when asked for.
#[tauri::command]
pub fn list_persona_responsibilities(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    include_retired: Option<bool>,
) -> Result<Vec<PersonaResponsibility>, AppError> {
    require_auth_sync(&state)?;
    repo::list_by_persona(&state.db, &persona_id, include_retired.unwrap_or(false))
}

/// Operator create door — validates (rung ceiling, refusal-class library,
/// status vocabulary) and stamps `source = 'operator'`.
#[tauri::command]
pub fn create_persona_responsibility(
    state: State<'_, Arc<AppState>>,
    input: CreatePersonaResponsibilityInput,
) -> Result<PersonaResponsibility, AppError> {
    require_auth_sync(&state)?;
    personas_engine::responsibility::create_from_input(&state.db, &input)
}

/// Operator partial-update door — the MERGED charter is re-validated, so a
/// patch cannot sneak a rung-3 grant or an unknown refusal class past intake.
#[tauri::command]
pub fn update_persona_responsibility(
    state: State<'_, Arc<AppState>>,
    id: String,
    input: UpdatePersonaResponsibilityInput,
) -> Result<PersonaResponsibility, AppError> {
    require_auth_sync(&state)?;
    personas_engine::responsibility::update_from_input(&state.db, &id, input)
}

/// Retire a charter. Returns the refreshed row; retiring what does not exist
/// is a `NotFound`, not a silent no-op.
#[tauri::command]
pub fn retire_persona_responsibility(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<PersonaResponsibility, AppError> {
    require_auth_sync(&state)?;
    if !repo::set_status(&state.db, &id, ResponsibilityStatus::Retired)? {
        return Err(AppError::NotFound(format!("Responsibility {id}")));
    }
    repo::get_by_id(&state.db, &id)?
        .ok_or_else(|| AppError::NotFound(format!("Responsibility {id}")))
}

/// Move a charter along the status ladder — the door `retire` was a special
/// case of. Without it `draft` is a one-way trap: the operator can CREATE a
/// draft and the agent-proposed growth loop MINTS one on approval
/// (`growth::apply_responsibility_draft` forces `status = 'draft'`), but
/// nothing could ever activate it, so every proposed charter would sit inert
/// forever and the propose-adopt loop would not close.
///
/// `retired` is reachable here too, so this and `retire_persona_responsibility`
/// agree by construction rather than by two copies of the same transition.
///
/// `status` arrives as the lowercase wire string (the enum is deliberately not
/// ts-exported — see its doc comment) and is parsed through `FromStr`, so an
/// unknown value is a `Validation` error here rather than a CHECK-constraint
/// failure three layers down.
#[tauri::command]
pub fn set_persona_responsibility_status(
    state: State<'_, Arc<AppState>>,
    id: String,
    status: String,
) -> Result<PersonaResponsibility, AppError> {
    require_auth_sync(&state)?;
    let status: ResponsibilityStatus = status.parse()?;
    if !repo::set_status(&state.db, &id, status)? {
        return Err(AppError::NotFound(format!("Responsibility {id}")));
    }
    repo::get_by_id(&state.db, &id)?
        .ok_or_else(|| AppError::NotFound(format!("Responsibility {id}")))
}

/// Mint the charter for a capability the Recipes catalog just appended to the
/// persona's `design_context.useCases` (the catalog adopt door).
///
/// Since the manifest rebase (e19) the charter roster IS the prompt's
/// capability surface (`## Responsibilities`, `## Current Focus`), so a use
/// case with no charter never reaches the agent. Template adoption and build
/// promote mint through `mint_charters_from_use_cases`; this door reuses it, so
/// the charter carries `spec.migratedFromUseCaseId` (the key a run's
/// `use_case_id` resolves `_responsibility` by) and the use case's
/// `source_recipe_id` / `source_recipe_version`.
///
/// Idempotent: a live (non-retired) charter born from the same use case, or
/// carrying the same `spec.sourceRecipeId`, is returned instead of minting a
/// second one.
#[tauri::command]
pub async fn mint_recipe_charter(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    use_case_id: String,
) -> Result<PersonaResponsibility, AppError> {
    require_auth(&state).await?;
    let db = state.db.clone();
    // Bound and awaited: a panic in the blocking task reaches the caller as
    // an error (the JoinError) rather than vanishing.
    let handle = tokio::task::spawn_blocking(move || {
        mint_charter_for_use_case(&db, &persona_id, &use_case_id)
    });
    handle
        .await
        .map_err(|e| AppError::Internal(format!("mint_recipe_charter: task failed: {e}")))?
}

/// The inverse of [`mint_recipe_charter`]: retire every live use-case-born
/// charter of the persona whose `spec.sourceRecipeId` is `recipe_id` (the
/// `retire_use_case_born_charters` semantics, scoped to one recipe). Returns
/// how many were retired. Unlike that best-effort sweep, a failure is
/// returned, so the catalog can tell the user the capability is still held.
#[tauri::command]
pub async fn retire_recipe_charters(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    recipe_id: String,
) -> Result<u32, AppError> {
    require_auth(&state).await?;
    let db = state.db.clone();
    // Bound and awaited: a panic in the blocking task reaches the caller as
    // an error (the JoinError) rather than vanishing.
    let handle = tokio::task::spawn_blocking(move || {
        retire_charters_for_recipe(&db, &persona_id, &recipe_id)
    });
    handle
        .await
        .map_err(|e| AppError::Internal(format!("retire_recipe_charters: task failed: {e}")))?
}

fn mint_charter_for_use_case(
    pool: &DbPool,
    persona_id: &str,
    use_case_id: &str,
) -> Result<PersonaResponsibility, AppError> {
    let persona = crate::db::repos::core::personas::get_by_id(pool, persona_id)?;
    let use_case = crate::engine::design_context::find_use_case_by_id(
        persona.design_context.as_deref(),
        use_case_id,
    )
    .ok_or_else(|| {
        AppError::NotFound(format!("Capability {use_case_id} on persona {persona_id}"))
    })?;
    let recipe_id = use_case
        .get("source_recipe_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let live = repo::list_by_persona(pool, persona_id, false)?;
    if let Some(existing) = live.into_iter().find(|r| {
        r.spec.migrated_from_use_case_id.as_deref() == Some(use_case_id)
            || (recipe_id.is_some() && r.spec.source_recipe_id.as_deref() == recipe_id)
    }) {
        return Ok(existing);
    }

    crate::commands::design::template_adopt::mint_charters_from_use_cases(
        pool,
        persona_id,
        std::slice::from_ref(&use_case),
        None,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| AppError::Internal("mint_recipe_charter: the mint returned no charter".into()))
}

fn retire_charters_for_recipe(
    pool: &DbPool,
    persona_id: &str,
    recipe_id: &str,
) -> Result<u32, AppError> {
    let recipe_id = recipe_id.trim();
    if recipe_id.is_empty() {
        return Err(AppError::Validation("recipe_id is empty".into()));
    }
    let mut retired = 0u32;
    for row in repo::list_by_persona(pool, persona_id, false)? {
        let born_from_this_recipe = row.spec.migrated_from_use_case_id.is_some()
            && row.spec.source_recipe_id.as_deref() == Some(recipe_id);
        if born_from_this_recipe && repo::set_status(pool, &row.id, ResponsibilityStatus::Retired)?
        {
            retired += 1;
        }
    }
    Ok(retired)
}

/// A persona's attention/consolidation passes, newest first (read-only;
/// the loop that writes them lands in WP5).
#[tauri::command]
pub fn list_attention_ledger(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    limit: Option<u32>,
) -> Result<Vec<AttentionLedgerEntry>, AppError> {
    require_auth_sync(&state)?;
    attention_ledger::list_by_persona(&state.db, &persona_id, limit.unwrap_or(50).min(500))
}

/// What each of a persona's charters ACTUALLY costs per run, over its last 20
/// passes, shown beside the declared `spec.resourceProfile` (read-only). What
/// the ledger can and cannot measure is documented on the repo fn
/// (`attention_ledger::measured_per_responsibility`): fleet-session passes
/// carry no token figure. CPU / RAM / GPU come from `run_resource_summaries`
/// (the measured-resources sampler), as shares of this device.
///
/// Async over `spawn_blocking`, unlike its older siblings here: it is a
/// windowed aggregate with a JSON join, and a sync command runs rusqlite on
/// the IPC worker.
#[tauri::command]
pub async fn responsibility_measured(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
) -> Result<Vec<ResponsibilityMeasured>, AppError> {
    require_auth(&state).await?;
    let db = state.db.clone();
    // Bound and awaited: a panic in the blocking task reaches the caller as an
    // error rather than vanishing behind an empty list.
    let handle = tokio::task::spawn_blocking(move || {
        attention_ledger::measured_per_responsibility(&db, &persona_id)
    });
    handle
        .await
        .map_err(|e| AppError::Internal(format!("responsibility_measured: task failed: {e}")))?
}

#[cfg(test)]
mod recipe_charter_tests {
    use super::*;

    const UC_ID: &str = "uc-recipe-1";

    /// A persona whose design_context holds one catalog-adopted use case, the
    /// shape `useAdoption.recipeToUseCase` writes.
    fn persona_with_recipe_use_case(pool: &DbPool) -> String {
        let design_context = serde_json::json!({
            "useCases": [{
                "id": UC_ID,
                "title": "Morning inbox triage",
                "description": "Sort overnight mail into today's actions.",
                "capability_summary": "Triage the inbox every morning.",
                "category": "productivity",
                "execution_mode": "e2e",
                "enabled": true,
                "source_recipe_id": "recipe-inbox",
                "source_recipe_version": "1.2.0"
            }]
        })
        .to_string();
        crate::db::repos::core::personas::create(
            pool,
            crate::db::models::CreatePersonaInput {
                name: "Recipe adopter".to_string(),
                system_prompt: "You are a helpful AI assistant.".to_string(),
                project_id: None,
                description: None,
                structured_prompt: None,
                icon: None,
                color: None,
                enabled: Some(true),
                max_concurrent: None,
                timeout_ms: None,
                model_profile: None,
                max_budget_usd: None,
                max_turns: None,
                design_context: Some(design_context),
                notification_channels: None,
                lifecycle: None,
            },
        )
        .expect("create persona")
        .id
    }

    #[test]
    fn catalog_adoption_mints_a_charter_the_prompt_renders() {
        let pool = crate::db::init_test_db().expect("test db");
        let pid = persona_with_recipe_use_case(&pool);
        assert!(repo::list_by_persona(&pool, &pid, false)
            .unwrap()
            .is_empty());

        let charter = mint_charter_for_use_case(&pool, &pid, UC_ID).expect("mint");
        assert_eq!(charter.status, "active");
        // The key a run's use_case_id resolves `_responsibility` by.
        assert_eq!(
            charter.spec.migrated_from_use_case_id.as_deref(),
            Some(UC_ID)
        );
        assert_eq!(
            charter.spec.source_recipe_id.as_deref(),
            Some("recipe-inbox")
        );
        assert_eq!(charter.spec.source_recipe_version.as_deref(), Some("1.2.0"));

        let roster = repo::list_by_persona(&pool, &pid, false).unwrap();
        let rendered = personas_engine::prompt::render_responsibilities(&roster);
        let section = rendered
            .split("## Responsibilities")
            .nth(1)
            .expect("roster renders a ## Responsibilities section");
        assert!(
            section.contains("Morning inbox triage"),
            "adopted capability missing from the roster: {rendered}"
        );

        // The dispatch path's lookup (executions.rs): by migrated_from_use_case_id.
        let resolved = roster
            .iter()
            .find(|r| r.spec.migrated_from_use_case_id.as_deref() == Some(UC_ID))
            .map(|r| r.id.clone());
        assert_eq!(resolved, Some(charter.id));
    }

    #[test]
    fn adopting_twice_mints_one_charter_and_remove_retires_it() {
        let pool = crate::db::init_test_db().expect("test db");
        let pid = persona_with_recipe_use_case(&pool);

        let first = mint_charter_for_use_case(&pool, &pid, UC_ID).unwrap();
        let second = mint_charter_for_use_case(&pool, &pid, UC_ID).unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(repo::list_by_persona(&pool, &pid, false).unwrap().len(), 1);

        // Another recipe's id retires nothing.
        assert_eq!(retire_charters_for_recipe(&pool, &pid, "other").unwrap(), 0);
        assert_eq!(
            retire_charters_for_recipe(&pool, &pid, "recipe-inbox").unwrap(),
            1
        );
        assert!(repo::list_by_persona(&pool, &pid, false)
            .unwrap()
            .is_empty());
        // Idempotent: nothing left to retire.
        assert_eq!(
            retire_charters_for_recipe(&pool, &pid, "recipe-inbox").unwrap(),
            0
        );

        // Re-adopting after a remove mints a fresh live charter.
        let third = mint_charter_for_use_case(&pool, &pid, UC_ID).unwrap();
        assert_ne!(third.id, first.id);
    }

    #[test]
    fn unknown_use_case_is_not_found() {
        let pool = crate::db::init_test_db().expect("test db");
        let pid = persona_with_recipe_use_case(&pool);
        assert!(matches!(
            mint_charter_for_use_case(&pool, &pid, "uc-missing"),
            Err(AppError::NotFound(_))
        ));
    }
}
