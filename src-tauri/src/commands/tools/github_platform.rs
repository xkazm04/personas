use std::sync::Arc;
use tauri::State;

use crate::engine::platforms::github::{self, GitHubRepo};
use crate::error::AppError;
use crate::AppState;
use personas_macros::requires;

/// List repositories accessible to the GitHub credential.
#[tauri::command]
#[requires(privileged)]
pub async fn github_list_repos(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
) -> Result<Vec<GitHubRepo>, AppError> {
    let client = github::build_client_from_credential(&state.db, &credential_id)?;
    client.list_repos().await
}
