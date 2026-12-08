use std::sync::Arc;

use serde_json::json;
use tauri::{Emitter, State};

use crate::commands::credentials::ai_artifact_flow::{
    spawn_ai_artifact_task, AiArtifactParams, ArtifactSpend,
};
use crate::commands::credentials::shared::build_credential_task_cli_args;
use crate::db::models::{CreateRecipeInput, RecipeDefinition};
use crate::db::repos::resources::credentials as cred_repo;
use crate::db::repos::resources::recipes as repo;
use crate::engine::event_registry::event_name;
use crate::error::AppError;
use crate::ipc_auth::{require_auth, require_auth_sync};
use crate::AppState;

use super::recipe_generation;

/// List recipe definitions.
///
/// `limit`/`offset` are optional so existing callers stay unbounded. The
/// catalog page passes a page of ~50; omit both to get the whole table
/// (matchers, design-result hydration).
#[tauri::command]
pub fn list_recipes(
    state: State<'_, Arc<AppState>>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<RecipeDefinition>, AppError> {
    require_auth_sync(&state)?;
    match limit {
        Some(lim) => repo::get_page(&state.db, lim, offset.unwrap_or(0)),
        None => repo::get_all(&state.db),
    }
}

#[tauri::command]
pub fn get_recipe(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<RecipeDefinition, AppError> {
    require_auth_sync(&state)?;
    repo::get_by_id(&state.db, &id)
}

#[tauri::command]
pub fn create_recipe(
    state: State<'_, Arc<AppState>>,
    input: CreateRecipeInput,
) -> Result<RecipeDefinition, AppError> {
    require_auth_sync(&state)?;
    repo::create(&state.db, input)
}

#[tauri::command]
pub fn delete_recipe(state: State<'_, Arc<AppState>>, id: String) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    // No in-flight guard: the only background recipe task left is
    // `recipe_generation`, which produces a brand-new recipe and references no
    // existing one, so it can never conflict with deleting one. (The
    // execution and versioning tasks that used to need a guard here were
    // retired 2026-12-08 with no caller.)
    repo::delete(&state.db, &id)
}

#[tauri::command]
pub fn get_credential_recipes(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
) -> Result<Vec<RecipeDefinition>, AppError> {
    require_auth_sync(&state)?;
    repo::get_for_credential(&state.db, &credential_id)
}

#[tauri::command]
pub async fn start_recipe_generation(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    credential_id: String,
    description: String,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;
    // Load credential info for the prompt
    let credential = cred_repo::get_by_id(&state.db, &credential_id)?;

    let prompt = recipe_generation::build_recipe_generation_prompt(
        description.trim(),
        &credential.name,
        &credential.service_type,
    );

    let cli_args = build_credential_task_cli_args();
    let generation_id = uuid::Uuid::new_v4().to_string();

    let registry = state.process_registry.clone();
    // Atomic claim: try_begin checks "is a run live?" and installs the id under
    // one lock, so two double-clicked starts can't both pass the guard and spawn
    // duplicate CLI runs (bug-hunt 2026-06-07 recipes #2).
    if !registry.try_begin("recipe_generation", generation_id.clone()) {
        return Err(AppError::Validation(
            "A recipe generation is already in progress. Cancel it first or wait for it to complete.".into(),
        ));
    }

    spawn_ai_artifact_task(AiArtifactParams {
        app,
        task_id: generation_id.clone(),
        prompt_text: prompt,
        cli_args,
        registry,
        domain: "recipe_generation".into(),
        track_pid: false,
        messages: recipe_generation::RECIPE_GENERATION_MESSAGES,
        extractor: recipe_generation::extract_recipe_generation_result,
        spend: Some(ArtifactSpend {
            pool: state.db.clone(),
            source: "recipe".into(),
            trigger_kind: "recipe_generation".into(),
            model: None,
            persona_id: None,
            project_id: None,
        }),
    });

    Ok(json!({ "generation_id": generation_id }))
}

#[tauri::command]
pub async fn cancel_recipe_generation(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;
    let cancelled_id = state.process_registry.take_id("recipe_generation");
    let was_running = cancelled_id.is_some();

    if let Some(ref id) = cancelled_id {
        tracing::info!(cancelled_id = %id, "Cancelled recipe generation");
        let _ = app.emit(
            event_name::RECIPE_GENERATION_STATUS,
            json!({
                "generation_id": id,
                "status": "cancelled",
                "result": null,
                "error": null,
            }),
        );
    } else {
        tracing::debug!("cancel_recipe_generation called but nothing was running");
    }

    Ok(json!({ "was_running": was_running, "cancelled_id": cancelled_id }))
}
