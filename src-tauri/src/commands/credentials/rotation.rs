use std::sync::Arc;

use tauri::State;

use crate::db::models::{
    CreateRotationPolicyInput, CredentialRotationEntry, CredentialRotationPolicy,
    OAuthTokenLifetimeSummary, OAuthTokenMetric, UpdateRotationPolicyInput,
};
use crate::db::repos::resources::audit_log;
use crate::db::repos::resources::oauth_token_metrics as metrics_repo;
use crate::db::repos::resources::rotation as rotation_repo;
use crate::engine::rotation as rotation_engine;
use crate::error::AppError;

use crate::AppState;
use personas_macros::requires;

// ============================================================================
// Rotation Policy CRUD
// ============================================================================

#[tauri::command]
#[requires(privileged)]
pub fn list_rotation_policies(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
) -> Result<Vec<CredentialRotationPolicy>, AppError> {
    rotation_repo::get_policies_by_credential(&state.db, &credential_id)
}

#[tauri::command]
#[requires(privileged)]
pub fn create_rotation_policy(
    state: State<'_, Arc<AppState>>,
    input: CreateRotationPolicyInput,
) -> Result<CredentialRotationPolicy, AppError> {
    rotation_repo::create_policy(&state.db, input)
}

#[tauri::command]
#[requires(privileged)]
pub fn update_rotation_policy(
    state: State<'_, Arc<AppState>>,
    id: String,
    input: UpdateRotationPolicyInput,
) -> Result<CredentialRotationPolicy, AppError> {
    rotation_repo::update_policy(&state.db, &id, input)
}

#[tauri::command]
#[requires(privileged)]
pub fn delete_rotation_policy(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<String, AppError> {
    // Fetch credential_id before deletion so the frontend can refresh status
    let policy = rotation_repo::get_policy_by_id(&state.db, &id)?;
    rotation_repo::delete_policy(&state.db, &id)?;
    Ok(policy.credential_id)
}

// ============================================================================
// Rotation History
// ============================================================================

#[tauri::command]
#[requires(privileged)]
pub fn get_rotation_history(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
    limit: Option<i64>,
) -> Result<Vec<CredentialRotationEntry>, AppError> {
    rotation_repo::get_history(&state.db, &credential_id, limit)
}

/// Batched: rotation history for many credentials in one round-trip, keyed by
/// credential id. Replaces N per-credential `get_rotation_history` calls fired
/// by the observability chart-annotation loader (`useAnnotationData`). One IPC,
/// N cache-hot DB reads. Mirrors `get_all_rotation_statuses`. Architect perf
/// scan, Phase D.
#[tauri::command]
#[requires(privileged)]
pub fn get_rotation_history_bulk(
    state: State<'_, Arc<AppState>>,
    credential_ids: Vec<String>,
    limit: Option<i64>,
) -> Result<std::collections::HashMap<String, Vec<CredentialRotationEntry>>, AppError> {
    let mut out = std::collections::HashMap::with_capacity(credential_ids.len());
    for credential_id in credential_ids {
        // Isolate per-credential failures: one corrupted row, transient lock, or
        // bad id must not blank out the entire annotation layer. Mirrors
        // `get_all_rotation_statuses` — log and skip, return the successful subset.
        match rotation_repo::get_history(&state.db, &credential_id, limit) {
            Ok(history) => {
                out.insert(credential_id, history);
            }
            Err(e) => {
                tracing::warn!(
                    "Batched rotation history: skipping credential {}: {}",
                    credential_id,
                    e
                );
            }
        }
    }
    Ok(out)
}

// ============================================================================
// Rotation Status & Manual Trigger
// ============================================================================

#[tauri::command]
#[requires(privileged)]
pub fn get_rotation_status(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
) -> Result<rotation_engine::RotationStatus, AppError> {
    rotation_engine::get_rotation_status(&state.db, &credential_id)
}

/// Batched: rotation status for every credential in one round-trip, keyed by
/// credential id. Replaces N per-credential `get_rotation_status` calls fired
/// on Rotation overview mount.
#[tauri::command]
#[requires(privileged)]
pub fn get_all_rotation_statuses(
    state: State<'_, Arc<AppState>>,
) -> Result<std::collections::HashMap<String, rotation_engine::RotationStatus>, AppError> {
    rotation_engine::get_all_rotation_statuses(&state.db)
}

/// The consent gate: an anomaly may rotate a credential only when one of its
/// ENABLED rotation policies opted in (`auto_rotate_on_anomaly`, default off).
fn anomaly_rotation_allowed(policies: &[CredentialRotationPolicy]) -> bool {
    policies
        .iter()
        .any(|p| p.enabled && p.auto_rotate_on_anomaly)
}

/// The audit row for a rotation. A person's click is "manual"; a rotation the
/// remediation executor started on an anomaly says automatic and names the
/// anomaly, so History never blames a person for it.
fn rotation_audit_entry(
    anomaly_reason: Option<&str>,
    result: &Result<String, AppError>,
) -> (&'static str, String) {
    // The reason is the anomaly classifier's own text (a failure-rate summary),
    // not credential material; bounded so a long one cannot bloat the log.
    let trigger = match anomaly_reason {
        None => "manual rotation".to_string(),
        Some(reason) => {
            let reason: String = reason.chars().take(300).collect();
            format!("automatic rotation (anomaly: {reason})")
        }
    };
    match result {
        Ok(_) => ("credential_rotated", format!("{trigger} succeeded")),
        Err(e) => (
            "credential_rotation_failed",
            format!("{trigger} failed: {e}"),
        ),
    }
}

/// Rotate a credential now.
///
/// Without `anomaly_reason` this is the person's "Rotate now" (audited as
/// manual). With it, the remediation executor is asking because an anomaly
/// score classified the credential: the rotation happens ONLY when an enabled
/// rotation policy of the credential opted in to anomaly-driven rotation, and
/// otherwise fails with `Forbidden` and touches nothing (the caller notifies
/// instead). It is then recorded as `anomaly` and audited as automatic.
#[tauri::command]
#[requires(privileged)]
pub async fn rotate_credential_now(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
    anomaly_reason: Option<String>,
) -> Result<String, AppError> {
    let cred = crate::db::repos::resources::credentials::get_by_id(&state.db, &credential_id)?;
    if anomaly_reason.is_some() {
        let policies = rotation_repo::get_policies_by_credential(&state.db, &credential_id)?;
        if !anomaly_rotation_allowed(&policies) {
            return Err(AppError::Forbidden(
                "automatic rotation on anomaly is off for this credential".into(),
            ));
        }
    }
    let rotation_type = if anomaly_reason.is_some() {
        "anomaly"
    } else {
        "manual"
    };
    let result = rotation_engine::rotate_now(&state.db, &credential_id, rotation_type).await;
    let (op, detail) = rotation_audit_entry(anomaly_reason.as_deref(), &result);
    audit_log::insert_warn(&state.db, &credential_id, &cred.name, op, Some(&detail));
    result
}

#[tauri::command]
#[requires(privileged)]
pub async fn refresh_credential_cli_now(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
) -> Result<String, AppError> {
    let cred = crate::db::repos::resources::credentials::get_by_id(&state.db, &credential_id)?;
    let result =
        crate::commands::credentials::cli_capture::recapture_for_credential(&state.db, &cred).await;
    let (op, detail) = match &result {
        Ok(_) => (
            "credential_cli_recaptured",
            "manual CLI recapture succeeded".to_string(),
        ),
        Err(e) => (
            "credential_cli_recapture_failed",
            format!("manual CLI recapture failed: {e}"),
        ),
    };
    audit_log::insert_warn(&state.db, &credential_id, &cred.name, op, Some(&detail));
    result
}

#[tauri::command]
#[requires(privileged)]
pub async fn refresh_credential_oauth_now(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
) -> Result<String, AppError> {
    let cred = crate::db::repos::resources::credentials::get_by_id(&state.db, &credential_id)?;
    let result = crate::engine::oauth_refresh::refresh_single_credential(&state.db, &cred).await;
    let (op, detail) = match &result {
        Ok(_) => (
            "credential_oauth_refreshed",
            "manual OAuth token refresh succeeded".to_string(),
        ),
        Err(e) => (
            "credential_oauth_refresh_failed",
            format!("manual OAuth refresh failed: {e}"),
        ),
    };
    audit_log::insert_warn(&state.db, &credential_id, &cred.name, op, Some(&detail));
    result
}

// ============================================================================
// OAuth Token Lifetime Metrics
// ============================================================================

#[tauri::command]
#[requires(privileged)]
pub fn get_oauth_token_metrics(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
    limit: Option<u32>,
) -> Result<Vec<OAuthTokenMetric>, AppError> {
    metrics_repo::get_by_credential(&state.db, &credential_id, limit.unwrap_or(50))
}

#[tauri::command]
#[requires(privileged)]
pub fn get_oauth_token_lifetime_summary(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
) -> Result<OAuthTokenLifetimeSummary, AppError> {
    metrics_repo::get_lifetime_summary(&state.db, &credential_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(enabled: bool, auto: bool) -> CredentialRotationPolicy {
        CredentialRotationPolicy {
            id: "p".into(),
            credential_id: "c".into(),
            enabled,
            rotation_interval_days: 90,
            policy_type: "scheduled".into(),
            last_rotated_at: None,
            next_rotation_at: None,
            created_at: String::new(),
            updated_at: String::new(),
            auto_rotate_on_anomaly: auto,
        }
    }

    #[test]
    fn anomaly_rotation_needs_an_enabled_opted_in_policy() {
        assert!(!anomaly_rotation_allowed(&[]));
        // The default: a policy exists and is enabled, but did not opt in.
        assert!(!anomaly_rotation_allowed(&[policy(true, false)]));
        // Opted in on a paused policy is not consent to rotate now.
        assert!(!anomaly_rotation_allowed(&[policy(false, true)]));
        assert!(anomaly_rotation_allowed(&[policy(true, true)]));
    }

    #[test]
    fn anomaly_audit_entry_says_automatic_not_manual() {
        let (op, detail) =
            rotation_audit_entry(Some("failure rate 80% over 1h"), &Ok("rotated".to_string()));
        assert_eq!(op, "credential_rotated");
        assert!(detail.starts_with("automatic rotation"), "{detail}");
        assert!(
            detail.contains("anomaly: failure rate 80% over 1h"),
            "{detail}"
        );
        assert!(!detail.contains("manual"), "{detail}");

        let (op, detail) = rotation_audit_entry(
            Some("x"),
            &Err(AppError::Execution("provider refused".into())),
        );
        assert_eq!(op, "credential_rotation_failed");
        assert!(
            detail.starts_with("automatic rotation (anomaly: x) failed"),
            "{detail}"
        );
    }

    #[test]
    fn a_person_s_rotation_is_still_audited_as_manual() {
        let (op, detail) = rotation_audit_entry(None, &Ok(String::new()));
        assert_eq!(op, "credential_rotated");
        assert_eq!(detail, "manual rotation succeeded");
    }

    #[test]
    fn anomaly_audit_reason_is_bounded() {
        let long = "r".repeat(1000);
        let (_, detail) = rotation_audit_entry(Some(&long), &Ok(String::new()));
        assert!(detail.len() < 400, "{}", detail.len());
    }
}
