//! BYOM provider key commands (Ollama Cloud API key, LiteLLM master key).
//!
//! Mirrors the Qwen key (`qwen_engine.rs`): the secret goes to the OS keyring
//! (`engine::provider_secrets`) and is NEVER returned to the frontend;
//! `get_byom_provider_key_status` reports only whether each key is stored.
//! The LiteLLM base URL is not a secret and stays an ordinary app setting.
//!
//! Every set/clear writes a `settings_audit_log` row in the `api_keys`
//! category with the value structurally redacted, so Settings > History still
//! shows that a key changed (as it did while these lived in app_settings).

use std::sync::Arc;
use tauri::State;

use crate::db::repos::resources::settings_audit_log;
use crate::db::DbPool;
use crate::engine::provider_secrets::{self, ProviderSecret};
use crate::error::AppError;
use crate::ipc_auth::require_auth;
use crate::AppState;

/// Which provider keys are stored (no secret material).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ByomProviderKeyStatus {
    pub ollama: bool,
    pub litellm: bool,
}

fn parse_provider(provider: &str) -> Result<ProviderSecret, AppError> {
    ProviderSecret::from_provider(provider)
        .ok_or_else(|| AppError::Validation(format!("unknown BYOM provider key: {provider}")))
}

/// The History row for a key change. The value never leaves this function:
/// both sides are the literal `[redacted]`.
fn audit(pool: &DbPool, secret: ProviderSecret, was_set: bool, now_set: bool) {
    let action = match (was_set, now_set) {
        (false, true) => "create",
        (true, true) => "update",
        (true, false) => "delete",
        (false, false) => return,
    };
    let redacted = |b: bool| b.then_some("[redacted]");
    let key = match secret {
        ProviderSecret::OllamaApiKey => "ollama_api_key",
        ProviderSecret::LitellmMasterKey => "litellm_master_key",
    };
    if let Err(e) = settings_audit_log::insert(
        pool,
        "api_keys",
        key,
        action,
        redacted(was_set),
        redacted(now_set),
        None,
    ) {
        tracing::warn!(
            provider = secret.provider(),
            error = %e,
            "provider key audit insert failed (the keyring write itself succeeded)"
        );
    }
}

/// The keyring task's handle is awaited, so its death is this command's
/// outcome: a panic is reported as such rather than as a generic failure.
fn join_error(op: &str, e: tokio::task::JoinError) -> AppError {
    if e.is_panic() {
        AppError::Internal(format!("{op}: keyring task panicked"))
    } else {
        AppError::Internal(format!("{op}: keyring task cancelled"))
    }
}

fn set_key(pool: &DbPool, secret: ProviderSecret, api_key: &str) -> Result<(), AppError> {
    let was_set = provider_secrets::is_configured(secret);
    provider_secrets::store(secret, api_key).map_err(AppError::Internal)?;
    audit(pool, secret, was_set, true);
    Ok(())
}

fn clear_key(pool: &DbPool, secret: ProviderSecret) -> Result<(), AppError> {
    let was_set = provider_secrets::is_configured(secret);
    provider_secrets::clear(secret).map_err(AppError::Internal)?;
    audit(pool, secret, was_set, false);
    Ok(())
}

/// Store a BYOM provider key (`"ollama"` or `"litellm"`) in the OS keyring.
#[tauri::command]
pub async fn set_byom_provider_key(
    state: State<'_, Arc<AppState>>,
    provider: String,
    api_key: String,
) -> Result<(), AppError> {
    require_auth(&state).await?;
    let secret = parse_provider(&provider)?;
    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        return Err(AppError::Validation(
            "Provider key must not be empty".into(),
        ));
    }
    let pool = state.db.clone();
    let task = tokio::task::spawn_blocking(move || set_key(&pool, secret, &api_key));
    task.await.map_err(|e| join_error("set provider key", e))?
}

/// Remove a stored BYOM provider key from the OS keyring.
#[tauri::command]
pub async fn clear_byom_provider_key(
    state: State<'_, Arc<AppState>>,
    provider: String,
) -> Result<(), AppError> {
    require_auth(&state).await?;
    let secret = parse_provider(&provider)?;
    let pool = state.db.clone();
    let task = tokio::task::spawn_blocking(move || clear_key(&pool, secret));
    task.await
        .map_err(|e| join_error("clear provider key", e))?
}

/// Report which BYOM provider keys are stored. Never returns a key.
#[tauri::command]
pub async fn get_byom_provider_key_status(
    state: State<'_, Arc<AppState>>,
) -> Result<ByomProviderKeyStatus, AppError> {
    require_auth(&state).await?;
    let task = tokio::task::spawn_blocking(|| ByomProviderKeyStatus {
        ollama: provider_secrets::is_configured(ProviderSecret::OllamaApiKey),
        litellm: provider_secrets::is_configured(ProviderSecret::LitellmMasterKey),
    });
    task.await.map_err(|e| join_error("provider key status", e))
}
