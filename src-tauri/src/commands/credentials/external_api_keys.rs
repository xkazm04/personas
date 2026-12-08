//! Tauri commands for managing external API keys used by the management HTTP API.
//!
//! These keys authenticate non-IPC consumers (CLI, MCP servers, A2A clients).
//! All write commands are gated through `require_privileged_sync`.

use std::sync::Arc;
use tauri::State;

use crate::db::models::{ApiKeyAuditEntry, CreateApiKeyResponse, ExternalApiKey};
use crate::db::repos::resources::api_key_audit;
use crate::db::repos::resources::external_api_keys as repo;
use crate::db::repos::resources::settings_audit_log;
use crate::engine::management_api;
use crate::engine::pairing::{self, PendingPairingView};
use crate::error::AppError;
use crate::AppState;
use personas_macros::requires;

/// The name the app's own management-API key is identified by: the settings
/// list hides every key with this name and `get_or_create_system_api_key`
/// revokes every enabled one at startup (`engine::management_api`). A user or
/// paired key carrying it would vanish from the list and stop working after the
/// next restart, so the user-facing doors refuse it. The internal mint calls
/// the repo directly and is unaffected.
const RESERVED_SYSTEM_KEY_NAME: &str = "system";

/// Refuse the reserved internal key name, trimmed and case-insensitively.
fn reject_reserved_key_name(name: &str) -> Result<(), AppError> {
    if name.trim().eq_ignore_ascii_case(RESERVED_SYSTEM_KEY_NAME) {
        return Err(AppError::Validation(format!(
            "'{RESERVED_SYSTEM_KEY_NAME}' is reserved for the app's internal API key. Choose another name."
        )));
    }
    Ok(())
}

#[tauri::command]
#[requires(privileged)]
pub fn create_external_api_key(
    state: State<'_, Arc<AppState>>,
    name: String,
    scopes: Vec<String>,
    expires_in_days: Option<u32>,
) -> Result<CreateApiKeyResponse, AppError> {
    create_external_api_key_core(&state.db, &name, scopes, expires_in_days)
}

/// The body of [`create_external_api_key`], callable without Tauri state.
fn create_external_api_key_core(
    db: &crate::db::DbPool,
    name: &str,
    scopes: Vec<String>,
    expires_in_days: Option<u32>,
) -> Result<CreateApiKeyResponse, AppError> {
    reject_reserved_key_name(name)?;
    // Server-authoritative expiry: the UI picks a window (7/30/90 days or
    // never); we stamp the absolute timestamp here rather than trust the client
    // clock. Origin-binding stays None until the pairing ceremony (P6).
    let expires_at = repo::expiry_from_days(expires_in_days)?;
    let resp = repo::create(db, name, scopes, expires_at, None, None)?;
    tracing::info!(
        api_key_id = %resp.record.id,
        prefix = %resp.record.key_prefix,
        "external_api_key created"
    );
    // Settings → History feed. Audit write is best-effort: a failed insert
    // must not turn a successful key creation into an error for the caller.
    let after = serde_json::json!({
        "name": resp.record.name,
        "scopes": resp.record.scopes,
        "prefix": resp.record.key_prefix,
    })
    .to_string();
    if let Err(e) = settings_audit_log::insert(
        db,
        "api_keys",
        &resp.record.name,
        "create",
        None,
        Some(&after),
        Some("ui"),
    ) {
        tracing::warn!(error = %e, "settings_audit_log insert failed for api_key create");
    }
    Ok(resp)
}

#[tauri::command]
#[requires(privileged)]
pub fn list_external_api_keys(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<ExternalApiKey>, AppError> {
    repo::list(&state.db)
}

#[tauri::command]
#[requires(privileged)]
pub fn revoke_external_api_key(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<(), AppError> {
    repo::revoke(&state.db, &id)?;
    tracing::info!(api_key_id = %id, "external_api_key revoked");
    // Settings → History feed; best-effort.
    if let Err(e) =
        settings_audit_log::insert(&state.db, "api_keys", &id, "revoke", None, None, Some("ui"))
    {
        tracing::warn!(error = %e, "settings_audit_log insert failed for api_key revoke");
    }
    Ok(())
}

#[tauri::command]
#[requires(privileged)]
pub fn delete_external_api_key(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<(), AppError> {
    delete_external_api_key_core(&state.db, &id, "ui")
}

/// The body of [`delete_external_api_key`]. A hard delete is the one
/// irreversible key mutation (it also cascades away the key's request trail),
/// so it leaves a Settings > History row naming the key by name and prefix -
/// the id alone would identify nothing once the row is gone. The audit write
/// is best-effort: a failed insert logs and does not fail the delete.
fn delete_external_api_key_core(
    db: &crate::db::DbPool,
    id: &str,
    source: &str,
) -> Result<(), AppError> {
    // Read what History needs BEFORE the row disappears. Never the hash.
    let snapshot = match repo::list(db) {
        Ok(keys) => keys.into_iter().find(|k| k.id == id),
        Err(e) => {
            tracing::warn!(error = %e, "could not read api key before delete; audit row will carry the id only");
            None
        }
    };
    repo::delete(db, id)?;
    tracing::info!(api_key_id = %id, "external_api_key deleted");

    let (setting_key, before) = match &snapshot {
        Some(k) => (
            k.name.clone(),
            serde_json::json!({
                "id": k.id,
                "name": k.name,
                "prefix": k.key_prefix,
                "scopes": k.parsed_scopes(),
                "bound_origin": k.bound_origin,
            }),
        ),
        None => (id.to_string(), serde_json::json!({ "id": id })),
    };
    let before = before.to_string();
    if let Err(e) = settings_audit_log::insert(
        db,
        "api_keys",
        &setting_key,
        "delete",
        Some(&before),
        None,
        Some(source),
    ) {
        tracing::warn!(error = %e, "settings_audit_log insert failed for api_key delete");
    }
    Ok(())
}

/// Returns the bootstrap "system" API key — created on first call if missing —
/// so the desktop frontend can authenticate its direct HTTP fetches against the
/// management API. The plaintext is regenerated and persisted only on first
/// creation; subsequent calls return the in-memory cached plaintext for the
/// current process.
///
/// Gated through `require_privileged_sync` because this key is the master
/// credential for the management HTTP API — leaking it bypasses the entire
/// `require_api_key` middleware. Each issuance is audit-logged so any
/// unexpected callers (compromised renderer, malicious plugin webview,
/// test-automation HTTP bridge) leave a trail.
#[tauri::command]
#[requires(privileged)]
pub fn get_system_api_key(state: State<'_, Arc<AppState>>) -> Result<String, AppError> {
    let key = crate::engine::management_api::get_or_create_system_api_key(&state.db)?;
    tracing::info!("system_api_key issued to privileged caller");
    Ok(key)
}

/// List the recent management-API request audit trail for one key (newest
/// first, capped). Powers the per-key audit drawer in Settings → API Keys so a
/// user can see exactly what each key has done.
#[tauri::command]
#[requires(privileged)]
pub fn list_api_key_audit(
    state: State<'_, Arc<AppState>>,
    key_id: String,
    limit: Option<u32>,
) -> Result<Vec<ApiKeyAuditEntry>, AppError> {
    api_key_audit::list_for_key(&state.db, &key_id, limit.unwrap_or(100))
}

// ============================================================================
// Pairing ceremony (Direction 1)
// ============================================================================

/// Pending pairings awaiting the user's approval (safety net for a modal host
/// that missed the `pairing-requested` event).
#[tauri::command]
#[requires(privileged)]
pub fn list_pending_pairings(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<PendingPairingView>, AppError> {
    let _ = &state;
    Ok(pairing::list_views())
}

/// Approve a pending pairing: mint an ORIGIN-BOUND, scoped, expiring key for the
/// requesting cloud origin, add it to the live CORS allowlist, and stash the
/// plaintext for the cloud app's single-use `/pair/claim`. `scopes` are the
/// (possibly user-narrowed) scopes from the approval modal.
#[tauri::command]
#[requires(privileged)]
pub fn approve_pairing(
    state: State<'_, Arc<AppState>>,
    nonce: String,
    scopes: Vec<String>,
    expires_in_days: Option<u32>,
) -> Result<(), AppError> {
    approve_pairing_core(&state.db, &nonce, scopes, expires_in_days, "ui").map(|_| ())
}

/// The approve half of the pairing ceremony, shared by the Tauri command above
/// and the operator API (`POST /api/pairings/{nonce}/approve`). The ceiling
/// check lives HERE, so no caller can mint a scope the pairing lane may not
/// grant — `personas:approve` included. `source` is the audit actor (`"ui"`
/// or `"operator-api:<key id>"`). Returns the minted key's id + scopes.
pub(crate) fn approve_pairing_core(
    db: &crate::db::DbPool,
    nonce: &str,
    scopes: Vec<String>,
    expires_in_days: Option<u32>,
    source: &str,
) -> Result<(String, Vec<String>), AppError> {
    let (origin, app_name) = pairing::pending_origin(nonce).ok_or_else(|| {
        AppError::NotFound("pending pairing (expired or already resolved)".into())
    })?;

    // The key is minted under the cloud-supplied app name: one calling itself
    // "system" would be hidden from the list and revoked at the next start.
    // Refuse before anything is minted or allowlisted.
    reject_reserved_key_name(&app_name)?;

    // The pending view was already moulded to the pairing lane's ceiling, but
    // this command takes the scope list as an argument: the modal is not its
    // only possible caller, and a list that never passed through `register`
    // would otherwise be minted verbatim. Refuse loudly here — the caller is
    // already inside, so naming what was rejected costs nothing.
    let outside = pairing::unpairable_scopes(&scopes);
    if !outside.is_empty() {
        return Err(AppError::Validation(format!(
            "these scopes are outside the pairing lane's ceiling and cannot be granted to a paired origin: {}",
            outside.join(", ")
        )));
    }

    let expires_at = repo::expiry_from_days(expires_in_days)?;
    let label = format!("Paired: {origin}");
    let resp = repo::create(
        db,
        &app_name,
        scopes,
        expires_at,
        Some(origin.clone()),
        Some(label),
    )?;

    // Make the origin's browser fetches pass CORS immediately, then hand the
    // plaintext to the single-use claim keyed by the nonce.
    management_api::add_paired_origin(&origin);
    pairing::set_approved(nonce, resp.plaintext_token).map_err(AppError::Internal)?;

    tracing::info!(
        prefix = %resp.record.key_prefix,
        origin = %origin,
        "pairing approved — origin-bound key minted"
    );
    let after = serde_json::json!({
        "origin": origin,
        "scopes": resp.record.scopes,
        "prefix": resp.record.key_prefix,
    })
    .to_string();
    audit_pairing(db, &resp.record.name, "pair", Some(&after), source);
    Ok((resp.record.id.clone(), resp.record.parsed_scopes()))
}

/// Best-effort Settings > History row for a pairing decision. A failed insert
/// must not turn a made decision into an error, but it must not vanish either.
fn audit_pairing(
    db: &crate::db::DbPool,
    key: &str,
    action: &str,
    after: Option<&str>,
    source: &str,
) {
    if let Err(e) =
        settings_audit_log::insert(db, "api_keys", key, action, None, after, Some(source))
    {
        tracing::warn!(error = %e, action, "settings_audit_log insert failed for pairing decision");
    }
}

/// The reject half of the pairing ceremony. Records the decision (a security
/// decision belongs in Settings > History) before marking the nonce rejected,
/// since the pending entry is the only place the origin is known.
pub(crate) fn reject_pairing_core(db: &crate::db::DbPool, nonce: &str, source: &str) {
    let key = match pairing::pending_origin(nonce) {
        Some((origin, _)) => origin,
        None => "unknown-origin".to_string(),
    };
    let after = serde_json::json!({ "origin": key }).to_string();
    pairing::set_rejected(nonce);
    audit_pairing(db, &key, "reject_pairing", Some(&after), source);
}

/// Reject a pending pairing — the cloud app's claim then returns 403.
#[tauri::command]
#[requires(privileged)]
pub fn reject_pairing(state: State<'_, Arc<AppState>>, nonce: String) -> Result<(), AppError> {
    reject_pairing_core(&state.db, &nonce, "ui");
    Ok(())
}

/// Revoke a paired key and re-derive the CORS allowlist from the DB (so the
/// origin drops out once no active key references it).
#[tauri::command]
#[requires(privileged)]
pub fn revoke_pairing(state: State<'_, Arc<AppState>>, key_id: String) -> Result<(), AppError> {
    repo::revoke(&state.db, &key_id)?;
    management_api::load_paired_origins(&state.db);
    tracing::info!(api_key_id = %key_id, "pairing revoked");
    audit_pairing(&state.db, &key_id, "revoke_pairing", None, "ui");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_pairing_leaves_an_audit_row_naming_the_origin() {
        let db = crate::db::init_test_db().expect("test db");
        let nonce = "nonce-reject-audit-0123456789abcdef";
        pairing::register("https://reject.example", vec![], nonce, "Cloud").unwrap();

        reject_pairing_core(&db, nonce, "ui");

        let rows = settings_audit_log::list(&db, 50, Some("api_keys")).unwrap();
        let row = rows
            .iter()
            .find(|r| r.action == "reject_pairing")
            .expect("reject_pairing must be audited");
        assert_eq!(row.setting_key, "https://reject.example");
        assert_eq!(row.actor.as_deref(), Some("ui"));
    }

    /// A user key named "system" would be hidden from the list and revoked by
    /// the next startup's system-key rotation.
    #[test]
    fn creating_a_key_with_the_reserved_system_name_is_refused() {
        let db = crate::db::init_test_db().expect("test db");
        for name in ["system", " System ", "SYSTEM"] {
            let err = create_external_api_key_core(&db, name, vec![], None)
                .err()
                .unwrap_or_else(|| panic!("'{name}' must be refused"));
            assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
        }
        assert!(repo::list(&db).unwrap().is_empty(), "nothing may be minted");
        // An ordinary name still works.
        let ok = create_external_api_key_core(&db, "system-monitor", vec![], None)
            .expect("a name merely containing the word is fine");
        assert_eq!(ok.record.name, "system-monitor");
    }

    /// A cloud app calling itself "system" must not get a key minted under
    /// that name, nor its origin added to the allowlist.
    #[test]
    fn approving_a_pairing_whose_app_is_named_system_is_refused() {
        let db = crate::db::init_test_db().expect("test db");
        let nonce = "nonce-reserved-name-0123456789abcdef";
        pairing::register("https://system-name.example", vec![], nonce, "System").unwrap();

        let err = approve_pairing_core(&db, nonce, vec![], None, "ui")
            .expect_err("a pairing named 'system' must be refused");
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
        assert!(repo::list(&db).unwrap().is_empty(), "no key may be minted");
        pairing::set_rejected(nonce);
    }

    /// A hard delete is the one irreversible key mutation; History must still
    /// say which key it was once the row is gone.
    #[test]
    fn deleting_a_key_leaves_an_audit_row_naming_the_key() {
        let db = crate::db::init_test_db().expect("test db");
        let created =
            create_external_api_key_core(&db, "Zapier bridge", vec![], None).expect("create");
        let id = created.record.id.clone();
        let prefix = created.record.key_prefix.clone();

        delete_external_api_key_core(&db, &id, "ui").expect("delete");

        assert!(repo::list(&db).unwrap().is_empty());
        let rows = settings_audit_log::list(&db, 50, Some("api_keys")).unwrap();
        let row = rows
            .iter()
            .find(|r| r.action == "delete")
            .expect("delete must be audited");
        assert_eq!(row.setting_key, "Zapier bridge");
        assert_eq!(row.actor.as_deref(), Some("ui"));
        let before = row.before_value.as_deref().expect("before value");
        assert!(before.contains("Zapier bridge"), "{before}");
        assert!(before.contains(&prefix), "{before}");
        assert!(before.contains(&id), "{before}");
        assert!(
            !before.contains(&created.plaintext_token),
            "never the secret"
        );
    }

    /// A failed audit insert must not turn a made delete into an error.
    #[test]
    fn a_failed_delete_audit_does_not_fail_the_delete() -> Result<(), Box<dyn std::error::Error>> {
        let db = crate::db::init_test_db()?;
        let created = create_external_api_key_core(&db, "doomed", vec![], None)?;
        db.get()?.execute_batch("DROP TABLE settings_audit_log")?;

        delete_external_api_key_core(&db, &created.record.id, "ui")?;
        assert!(repo::list(&db)?.is_empty());
        Ok(())
    }

    /// The internal mint goes through the repo, not these doors.
    #[test]
    fn the_system_key_is_still_minted() {
        let db = crate::db::init_test_db().expect("test db");
        let key = management_api::get_or_create_system_api_key(&db).expect("system key");
        assert!(!key.is_empty());
    }
}
