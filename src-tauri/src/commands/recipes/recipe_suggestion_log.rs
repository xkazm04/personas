//! Stage D Phase 4 — IPC surface for recipe-suggestion telemetry.
//!
//! One command: `log_recipe_suggestion_event`, a fire-and-forget append.
//! The read side (`compute_stats`, `list_recent` in
//! `db::repos::resources::recipe_suggestions`) has no IPC door: the
//! `get_recipe_suggestion_stats` and `list_recipe_suggestion_events` commands
//! were retired 2026-12-08 with no caller.

use std::sync::Arc;

use tauri::State;

use crate::db::models::RecipeSuggestionEventType;
use crate::db::repos::resources::recipe_suggestions as repo;
use crate::error::AppError;
use crate::ipc_auth::require_auth;
use crate::AppState;

#[tauri::command]
pub async fn log_recipe_suggestion_event(
    state: State<'_, Arc<AppState>>,
    recipe_id: String,
    event_type: RecipeSuggestionEventType,
    score: f32,
) -> Result<(), AppError> {
    require_auth(&state).await?;
    if recipe_id.trim().is_empty() {
        return Err(AppError::Validation("recipe_id cannot be empty".into()));
    }
    if !score.is_finite() || !(0.0..=1.0).contains(&score) {
        return Err(AppError::Validation(format!(
            "score must be a finite number in [0.0, 1.0]; got {score}"
        )));
    }
    repo::log_event(&state.db, &recipe_id, event_type, score)
}
