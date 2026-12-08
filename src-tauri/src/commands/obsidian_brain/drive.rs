//! Google Drive sync module for Obsidian Brain.
//!
//! Uses the Google Drive REST API v3 to store vault snapshots in the user's
//! Google Drive, providing a free alternative to Obsidian's $4/month cloud sync.
//!
//! Architecture:
//! - Files are stored in `Personas/ObsidianSync/<vault-name>/` in the user's Drive
//! - A `.sync-manifest.json` tracks content hashes and sync timestamps
//! - Push/pull operations use content-hash comparison (same strategy as local sync)
//! - The Google access token comes from the Supabase OAuth `provider_token`
//!
//! Prerequisites:
//! - Supabase Google provider must be configured with `drive.file` scope
//! - User must authenticate via `login_with_google_drive` (separate re-auth with scope)
//!
//! NOTE: This module is currently dormant. The Tauri commands that wire its
//! functions (`obsidian_drive_*` in `mod.rs`) are themselves unwired in
//! `lib.rs`'s `invoke_handler`. The `#![allow]` suppresses the dead-code/
//! private-interface warnings until the feature is enabled — re-evaluate
//! once `obsidian_drive_*` commands are registered.
#![allow(dead_code, private_interfaces)]

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Validate that a Google Drive `file.name` is safe to use as a local filename.
///
/// The Drive API returns the user-supplied name verbatim, and Drive does not
/// restrict the bytes a file name may contain. A malicious file shared into
/// the synced folder can name itself
/// `..\..\..\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Startup\evil.lnk`
/// (or any other escape sequence). `Path::join` does not normalise `..`
/// segments, so a naive `local_folder.join(&df.name)` resolves to a path
/// outside the vault and `std::fs::write` happily lands the attacker payload
/// there -- e.g. RCE on Windows via the Startup folder.
///
/// This validator accepts only names that parse as a single Normal path
/// component, free of separators, NUL bytes, drive letters, and traversal
/// sequences.
fn safe_drive_filename(name: &str) -> Result<&str, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("empty filename".into());
    }
    if trimmed.contains('\0') {
        return Err("filename contains NUL byte".into());
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err(format!("filename contains path separator: {trimmed:?}"));
    }
    // Reject Windows drive letters (`C:foo.txt`) and stream-name suffixes
    // (`foo.txt:stream`) which on NTFS write to alternate data streams.
    if trimmed.contains(':') {
        return Err(format!(
            "filename contains ':' (Windows drive/stream): {trimmed:?}"
        ));
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err(format!("filename is absolute: {trimmed:?}"));
    }
    let mut comps = p.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed),
        _ => Err(format!(
            "filename must be a single normal path component: {trimmed:?}"
        )),
    }
}

use chrono::Utc;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::AppError;

use super::markdown::compute_content_hash;
use super::vault_fs::{relative_path, walk_markdown_files, ErrorPolicy, WalkOptions};

/// Per-request ceiling for one Drive call (a single note up/download).
const DRIVE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Connection-establishment ceiling for the Drive client.
const DRIVE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

// ============================================================================
// Types
// ============================================================================

/// A single entry in the sync manifest, tracking the last-synced state of a file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestEntry {
    /// Google Drive file ID
    pub drive_file_id: String,
    /// Content hash (SHA-256 of file contents) at time of last sync
    pub content_hash: String,
    /// ISO-8601 timestamp of last sync
    pub synced_at: String,
    /// File size in bytes
    pub size_bytes: u64,
}

/// The sync manifest stored as `.sync-manifest.json` in the Drive app folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncManifest {
    /// Maps relative vault path → manifest entry
    pub files: HashMap<String, ManifestEntry>,
    /// ISO-8601 timestamp of last full sync
    pub last_full_sync: Option<String>,
    /// Vault name this manifest tracks
    pub vault_name: String,
}

/// Result of a Google Drive sync operation, returned to the frontend.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct DriveSyncResult {
    pub uploaded: u32,
    pub downloaded: u32,
    pub deleted: u32,
    pub skipped: u32,
    pub errors: Vec<String>,
}

/// Status of the Google Drive connection.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct DriveStatus {
    pub connected: bool,
    pub email: Option<String>,
    pub storage_used_bytes: Option<u64>,
    pub storage_limit_bytes: Option<u64>,
    pub last_sync_at: Option<String>,
    pub manifest_file_count: u32,
}

/// Google Drive API file metadata (subset of the full response).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFile {
    id: String,
    name: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    size: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFileList {
    files: Vec<DriveFile>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveAbout {
    storage_quota: Option<StorageQuota>,
    user: Option<DriveUser>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StorageQuota {
    usage: Option<String>,
    limit: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveUser {
    email_address: Option<String>,
}

// ============================================================================
// Google Drive REST API client
// ============================================================================

const DRIVE_API: &str = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD: &str = "https://www.googleapis.com/upload/drive/v3";
const APP_FOLDER_NAME: &str = "Personas";
const SYNC_FOLDER_NAME: &str = "ObsidianSync";
const MANIFEST_FILE_NAME: &str = ".sync-manifest.json";

fn drive_err(e: impl std::fmt::Display) -> AppError {
    AppError::Cloud(format!("Google Drive: {e}"))
}

/// Build an authenticated reqwest client with the Google access token.
///
/// Not one of the shared clients: the OAuth token is installed as a
/// `default_headers` entry so all ten Drive calls in this file inherit it, and
/// a process-wide static cannot hold a per-user token. Every host here is a
/// compile-time `googleapis.com` literal, and the token rides in
/// `Authorization`, which reqwest strips across a host change.
///
/// Every request carries a per-call deadline ([`DRIVE_REQUEST_TIMEOUT`]) so a
/// stalled Google connection fails that one file instead of hanging the whole
/// sequential sync. The sync as a whole stays unbounded (it grows with the
/// vault); the IPC wrapper waits the 30-minute ceiling for that reason.
fn drive_client(token: &str) -> Result<reqwest::Client, AppError> {
    build_drive_client(token, DRIVE_REQUEST_TIMEOUT)
}

fn build_drive_client(token: &str, timeout: Duration) -> Result<reqwest::Client, AppError> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|e| drive_err(format!("invalid token header: {e}")))?,
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .connect_timeout(DRIVE_CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .map_err(drive_err)
}

// ── Folder operations ──────────────────────────────────────────────────

/// Find or create a folder by name under the given parent (or root).
async fn ensure_folder(
    client: &reqwest::Client,
    name: &str,
    parent_id: Option<&str>,
) -> Result<String, AppError> {
    // Search for existing folder
    let parent_clause = parent_id
        .map(|p| format!(" and '{p}' in parents"))
        .unwrap_or_default();
    let query = format!(
        "name = '{name}' and mimeType = 'application/vnd.google-apps.folder' and trashed = false{parent_clause}"
    );

    let resp = client
        .get(format!("{DRIVE_API}/files"))
        .query(&[
            ("q", query.as_str()),
            ("fields", "files(id,name)"),
            ("spaces", "drive"),
        ])
        .send()
        .await
        .map_err(drive_err)?;

    let list: DriveFileList = resp.json().await.map_err(drive_err)?;
    if let Some(folder) = list.files.first() {
        return Ok(folder.id.clone());
    }

    // Create the folder
    let mut parents = Vec::new();
    if let Some(pid) = parent_id {
        parents.push(pid.to_string());
    }

    let body = serde_json::json!({
        "name": name,
        "mimeType": "application/vnd.google-apps.folder",
        "parents": parents,
    });

    let resp = client
        .post(format!("{DRIVE_API}/files"))
        .json(&body)
        .send()
        .await
        .map_err(drive_err)?;

    let file: DriveFile = resp.json().await.map_err(drive_err)?;
    Ok(file.id)
}

/// Ensure the full folder path exists: Personas/ObsidianSync/<vault_name>
pub async fn ensure_vault_folder(
    client: &reqwest::Client,
    vault_name: &str,
) -> Result<String, AppError> {
    let app_folder = ensure_folder(client, APP_FOLDER_NAME, None).await?;
    let sync_folder = ensure_folder(client, SYNC_FOLDER_NAME, Some(&app_folder)).await?;
    ensure_folder(client, vault_name, Some(&sync_folder)).await
}

// ── File operations ────────────────────────────────────────────────────

/// Upload a file to Google Drive (create or update).
pub async fn upload_file(
    client: &reqwest::Client,
    parent_id: &str,
    file_name: &str,
    content: &[u8],
    existing_file_id: Option<&str>,
) -> Result<DriveFile, AppError> {
    if let Some(fid) = existing_file_id {
        // Update existing file
        let resp = client
            .patch(format!("{DRIVE_UPLOAD}/files/{fid}?uploadType=media"))
            .header("Content-Type", "text/markdown")
            .body(content.to_vec())
            .send()
            .await
            .map_err(drive_err)?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(drive_err(format!(
                "upload update failed ({status}): {body}"
            )));
        }
        resp.json().await.map_err(drive_err)
    } else {
        // Create new file (multipart upload)
        let metadata = serde_json::json!({
            "name": file_name,
            "parents": [parent_id],
        });

        let part_meta = reqwest::multipart::Part::text(metadata.to_string())
            .mime_str("application/json")
            .map_err(drive_err)?;
        let part_content = reqwest::multipart::Part::bytes(content.to_vec())
            .mime_str("text/markdown")
            .map_err(drive_err)?;

        let form = reqwest::multipart::Form::new()
            .part("metadata", part_meta)
            .part("file", part_content);

        let resp = client
            .post(format!("{DRIVE_UPLOAD}/files?uploadType=multipart"))
            .multipart(form)
            .send()
            .await
            .map_err(drive_err)?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(drive_err(format!(
                "upload create failed ({status}): {body}"
            )));
        }
        resp.json().await.map_err(drive_err)
    }
}

/// Download a file's content from Google Drive.
pub async fn download_file(client: &reqwest::Client, file_id: &str) -> Result<String, AppError> {
    let resp = client
        .get(format!("{DRIVE_API}/files/{file_id}"))
        .query(&[("alt", "media")])
        .send()
        .await
        .map_err(drive_err)?;

    if !resp.status().is_success() {
        let status = resp.status();
        return Err(drive_err(format!("download failed ({status})")));
    }
    resp.text().await.map_err(drive_err)
}

/// List all files in a Drive folder.
pub async fn list_files_in_folder(
    client: &reqwest::Client,
    folder_id: &str,
) -> Result<Vec<DriveFile>, AppError> {
    let mut all_files = Vec::new();
    let mut page_token: Option<String> = None;

    loop {
        let query = format!("'{folder_id}' in parents and trashed = false");
        let mut req = client.get(format!("{DRIVE_API}/files")).query(&[
            ("q", query.as_str()),
            ("fields", "files(id,name,mimeType,size),nextPageToken"),
            ("pageSize", "1000"),
        ]);
        if let Some(ref token) = page_token {
            req = req.query(&[("pageToken", token.as_str())]);
        }

        let resp = req.send().await.map_err(drive_err)?;
        let list: DriveFileList = resp.json().await.map_err(drive_err)?;

        all_files.extend(list.files);
        page_token = list.next_page_token;
        if page_token.is_none() {
            break;
        }
    }

    Ok(all_files)
}

/// Delete a file from Google Drive.
pub async fn delete_file(client: &reqwest::Client, file_id: &str) -> Result<(), AppError> {
    let resp = client
        .delete(format!("{DRIVE_API}/files/{file_id}"))
        .send()
        .await
        .map_err(drive_err)?;

    if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NOT_FOUND {
        let status = resp.status();
        return Err(drive_err(format!("delete failed ({status})")));
    }
    Ok(())
}

// ── Account info ───────────────────────────────────────────────────────

/// Get Google Drive storage quota and user email.
pub async fn get_about(client: &reqwest::Client) -> Result<DriveAbout, AppError> {
    let resp = client
        .get(format!("{DRIVE_API}/about"))
        .query(&[("fields", "storageQuota,user")])
        .send()
        .await
        .map_err(drive_err)?;
    resp.json().await.map_err(drive_err)
}

// ── Manifest operations ────────────────────────────────────────────────

/// Load the sync manifest from Google Drive.
pub async fn load_manifest(
    client: &reqwest::Client,
    vault_folder_id: &str,
) -> Result<(Option<String>, SyncManifest), AppError> {
    let query = format!(
        "name = '{MANIFEST_FILE_NAME}' and '{vault_folder_id}' in parents and trashed = false"
    );

    let resp = client
        .get(format!("{DRIVE_API}/files"))
        .query(&[("q", query.as_str()), ("fields", "files(id,name)")])
        .send()
        .await
        .map_err(drive_err)?;

    let list: DriveFileList = resp.json().await.map_err(drive_err)?;

    if let Some(manifest_file) = list.files.first() {
        let content = download_file(client, &manifest_file.id).await?;
        // A silent default here would look identical to "nothing synced yet" and
        // the next save_manifest call would overwrite the real remote manifest
        // with an empty one, forcing (or worse, masking) a full re-sync.
        let manifest: SyncManifest = serde_json::from_str(&content).map_err(|e| {
            tracing::error!(file_id = %manifest_file.id, error = %e, "unparseable sync manifest downloaded from Drive");
            drive_err(e)
        })?;
        Ok((Some(manifest_file.id.clone()), manifest))
    } else {
        Ok((None, SyncManifest::default()))
    }
}

/// Save the sync manifest back to Google Drive.
pub async fn save_manifest(
    client: &reqwest::Client,
    vault_folder_id: &str,
    manifest_file_id: Option<&str>,
    manifest: &SyncManifest,
) -> Result<String, AppError> {
    let content = serde_json::to_string_pretty(manifest).map_err(drive_err)?;
    let file = upload_file(
        client,
        vault_folder_id,
        MANIFEST_FILE_NAME,
        content.as_bytes(),
        manifest_file_id,
    )
    .await?;
    Ok(file.id)
}

// ============================================================================
// High-level sync operations (called by Tauri commands)
// ============================================================================

/// Vault names with a push or pull in flight (single-flight per vault).
///
/// Push and pull share one remote manifest, read at the start and rewritten at
/// the end, so a second run that overlaps the first would upload the same
/// files twice and the later `save_manifest` would overwrite the earlier one.
fn sync_busy() -> &'static Mutex<HashSet<String>> {
    static B: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Claim on one vault's Drive sync, released on `Drop` so an early return or a
/// panic cannot leave the vault refusing every later sync until restart.
#[must_use = "dropping the claim releases it"]
struct SyncClaim {
    vault: String,
}

impl SyncClaim {
    fn acquire(vault: &str) -> Result<Self, AppError> {
        let inserted = sync_busy()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(vault.to_string());
        if inserted {
            Ok(Self {
                vault: vault.to_string(),
            })
        } else {
            Err(AppError::Validation(format!(
                "a Drive sync is already running for vault {vault:?}; wait for it to finish"
            )))
        }
    }
}

impl Drop for SyncClaim {
    fn drop(&mut self) {
        sync_busy()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.vault);
    }
}

/// Push local vault files to Google Drive.
///
/// Walks the local vault directory, compares content hashes against the manifest,
/// and uploads changed/new files. Updates the manifest after each file.
pub async fn push_to_drive(
    token: &str,
    vault_path: &Path,
    vault_name: &str,
    folders_to_sync: &[String],
) -> Result<DriveSyncResult, AppError> {
    let _claim = SyncClaim::acquire(vault_name)?;
    let client = drive_client(token)?;
    let vault_folder_id = ensure_vault_folder(&client, vault_name).await?;
    let (manifest_id, mut manifest) = load_manifest(&client, &vault_folder_id).await?;
    manifest.vault_name = vault_name.to_string();

    let mut result = DriveSyncResult {
        uploaded: 0,
        downloaded: 0,
        deleted: 0,
        skipped: 0,
        errors: Vec::new(),
    };

    // Walk each configured sync folder
    for folder_name in folders_to_sync {
        let local_folder = vault_path.join(folder_name);
        if !local_folder.exists() {
            continue;
        }

        // Ensure the subfolder exists on Drive
        let drive_subfolder = ensure_folder(&client, folder_name, Some(&vault_folder_id)).await?;

        // Walk local files
        match walk_markdown_files_relative(&local_folder) {
            Ok(files) => {
                for (relative_path, full_path) in files {
                    let file_key = format!("{folder_name}/{relative_path}");

                    match std::fs::read_to_string(&full_path) {
                        Ok(content) => {
                            let hash = compute_content_hash(&content);
                            let existing_entry = manifest.files.get(&file_key).cloned();

                            // Check if file has changed locally since last sync
                            if let Some(entry) = existing_entry.as_ref() {
                                if entry.content_hash == hash {
                                    result.skipped += 1;
                                    continue;
                                }
                            }

                            // Local content diverged from what we last pushed.
                            // Re-read the Drive copy before overwriting it and
                            // refuse to clobber a concurrent Drive-side edit --
                            // mirrors `classify_push`'s guard on the local
                            // vault sync lane (mod.rs), which re-reads before
                            // every overwrite and classifies the outcome
                            // instead of trusting a single hash comparison.
                            // Without this, two sync engines in this plugin
                            // used two different conflict models: the local
                            // lane always re-read; this cloud lane uploaded
                            // whenever the local hash differed from the last
                            // sync, silently discarding a concurrent Drive
                            // edit with no record and no way to recover it.
                            if let Some(entry) = existing_entry.as_ref() {
                                match download_file(&client, &entry.drive_file_id).await {
                                    Ok(remote_content) => {
                                        let remote_hash = compute_content_hash(&remote_content);
                                        if remote_hash != entry.content_hash {
                                            if remote_hash == hash {
                                                // Converged by luck -- nothing
                                                // to upload, just advance the
                                                // manifest to the shared hash.
                                                manifest.files.insert(
                                                    file_key,
                                                    ManifestEntry {
                                                        drive_file_id: entry.drive_file_id.clone(),
                                                        content_hash: hash,
                                                        synced_at: Utc::now().to_rfc3339(),
                                                        size_bytes: content.len() as u64,
                                                    },
                                                );
                                                result.skipped += 1;
                                                continue;
                                            }
                                            result.errors.push(format!(
                                                "{file_key}: local and Drive both changed since last sync -- skipped push to avoid overwriting the Drive edit; resolve manually (e.g. pull first)"
                                            ));
                                            continue;
                                        }
                                    }
                                    Err(e) => {
                                        // Can't confirm the remote still
                                        // matches what we last synced -- fail
                                        // safe rather than risk clobbering an
                                        // edit we can't see.
                                        result.errors.push(format!(
                                            "{file_key}: could not verify current Drive content before push: {e}"
                                        ));
                                        continue;
                                    }
                                }
                            }

                            // Upload to Drive
                            let existing_id =
                                existing_entry.as_ref().map(|e| e.drive_file_id.as_str());
                            match upload_file(
                                &client,
                                &drive_subfolder,
                                &relative_path,
                                content.as_bytes(),
                                existing_id,
                            )
                            .await
                            {
                                Ok(file) => {
                                    manifest.files.insert(
                                        file_key,
                                        ManifestEntry {
                                            drive_file_id: file.id,
                                            content_hash: hash,
                                            synced_at: Utc::now().to_rfc3339(),
                                            size_bytes: content.len() as u64,
                                        },
                                    );
                                    result.uploaded += 1;
                                }
                                Err(e) => {
                                    result.errors.push(format!("{file_key}: {e}"));
                                }
                            }
                        }
                        Err(e) => {
                            result.errors.push(format!("read {file_key}: {e}"));
                        }
                    }
                }
            }
            Err(e) => {
                result.errors.push(format!("walk {folder_name}: {e}"));
            }
        }
    }

    manifest.last_full_sync = Some(Utc::now().to_rfc3339());
    if let Err(e) =
        save_manifest(&client, &vault_folder_id, manifest_id.as_deref(), &manifest).await
    {
        result.errors.push(format!("save manifest: {e}"));
    }

    Ok(result)
}

/// Pull files from Google Drive to local vault.
pub async fn pull_from_drive(
    token: &str,
    vault_path: &Path,
    vault_name: &str,
    folders_to_sync: &[String],
) -> Result<DriveSyncResult, AppError> {
    let _claim = SyncClaim::acquire(vault_name)?;
    let client = drive_client(token)?;
    let vault_folder_id = ensure_vault_folder(&client, vault_name).await?;
    let (manifest_id, mut manifest) = load_manifest(&client, &vault_folder_id).await?;

    let mut result = DriveSyncResult {
        uploaded: 0,
        downloaded: 0,
        deleted: 0,
        skipped: 0,
        errors: Vec::new(),
    };

    for folder_name in folders_to_sync {
        let local_folder = vault_path.join(folder_name);
        std::fs::create_dir_all(&local_folder).map_err(drive_err)?;

        // Find the subfolder on Drive
        let query = format!(
            "name = '{folder_name}' and '{vault_folder_id}' in parents and mimeType = 'application/vnd.google-apps.folder' and trashed = false"
        );
        let resp = client
            .get(format!("{DRIVE_API}/files"))
            .query(&[("q", query.as_str()), ("fields", "files(id)")])
            .send()
            .await
            .map_err(drive_err)?;
        let list: DriveFileList = resp.json().await.map_err(drive_err)?;

        let Some(drive_subfolder) = list.files.first() else {
            continue;
        };

        // List files on Drive
        let drive_files = list_files_in_folder(&client, &drive_subfolder.id).await?;

        for df in drive_files {
            if df.mime_type == "application/vnd.google-apps.folder" {
                continue; // Skip subdirectories for now
            }

            // Reject names that would escape the local sync folder before
            // joining. The Drive API returns user-controlled names verbatim;
            // `Path::join` doesn't normalise `..` so a naive join against
            // `df.name = "..\\..\\.ssh\\authorized_keys"` would write outside
            // the vault.
            let safe_name = match safe_drive_filename(&df.name) {
                Ok(s) => s,
                Err(reason) => {
                    result
                        .errors
                        .push(format!("rejected unsafe Drive filename: {reason}"));
                    continue;
                }
            };

            let file_key = format!("{folder_name}/{}", safe_name);
            let local_path = local_folder.join(safe_name);

            // Check if local file is already up-to-date with what we last
            // synced. If it matches, skip without downloading -- a file
            // neither side has touched since the last sync needs no re-check.
            let base_hash = manifest
                .files
                .get(&file_key)
                .map(|e| e.content_hash.clone());
            if let (Some(base), LocalFile::Present { hash }) =
                (base_hash.as_deref(), read_local_file(&local_path))
            {
                if hash == base {
                    result.skipped += 1;
                    continue;
                }
            }

            // Download from Drive
            match download_file(&client, &df.id).await {
                Ok(content) => {
                    let hash = compute_content_hash(&content);
                    // The local file is read AFTER the download, right before
                    // the decision: a note created or edited in the vault
                    // while the download was in flight is still seen.
                    let local = read_local_file(&local_path);
                    if apply_pulled_file(
                        &local_path,
                        &file_key,
                        &content,
                        &hash,
                        &local,
                        base_hash.as_deref(),
                        &mut result,
                    ) {
                        manifest.files.insert(
                            file_key,
                            ManifestEntry {
                                drive_file_id: df.id,
                                content_hash: hash,
                                synced_at: Utc::now().to_rfc3339(),
                                size_bytes: content.len() as u64,
                            },
                        );
                    }
                }
                Err(e) => {
                    result.errors.push(format!("download {file_key}: {e}"));
                }
            }
        }
    }

    manifest.last_full_sync = Some(Utc::now().to_rfc3339());
    if let Err(e) =
        save_manifest(&client, &vault_folder_id, manifest_id.as_deref(), &manifest).await
    {
        result.errors.push(format!("save manifest: {e}"));
    }

    Ok(result)
}

/// What the vault holds at a pull target, read immediately before deciding.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalFile {
    Absent,
    Present {
        hash: String,
    },
    /// Something is there that could not be read as text (non-UTF-8, a
    /// directory, a locked file). It is NOT ours to replace.
    Unreadable(String),
}

fn read_local_file(path: &Path) -> LocalFile {
    match std::fs::read_to_string(path) {
        Ok(text) => LocalFile::Present {
            hash: compute_content_hash(&text),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => LocalFile::Absent,
        Err(e) => LocalFile::Unreadable(e.to_string()),
    }
}

/// The pull's verdict for one file. Pure, so it is tested without a client.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PullDecision {
    /// Nothing local: write the Drive copy.
    Write,
    /// The local bytes already equal Drive's: record the Drive hash, no write.
    Adopt,
    /// Leave the local file alone, nothing to record.
    Skip,
    /// Leave the local file alone and report why.
    Conflict(String),
}

/// Decide what a pull does with one Drive file.
///
/// The vault has no undo, so the rule is: the Drive copy is written ONLY where
/// nothing exists locally. A local file the manifest has never seen (first
/// pull on a machine that already had the vault, or a manifest that failed to
/// save last run) is not proven to be a copy of anything this sync wrote, so a
/// difference is a conflict, never an overwrite. That `None` arm used to fall
/// through to the write.
fn decide_pull(local: &LocalFile, base_hash: Option<&str>, drive_hash: &str) -> PullDecision {
    match local {
        LocalFile::Absent => PullDecision::Write,
        LocalFile::Unreadable(e) => PullDecision::Conflict(format!(
            "the local file could not be read ({e}) -- skipped pull to avoid overwriting it"
        )),
        LocalFile::Present { hash } if hash == drive_hash => PullDecision::Adopt,
        LocalFile::Present { hash } => match base_hash {
            None => PullDecision::Conflict(
                "exists locally with different content and has no sync record -- skipped pull to avoid overwriting the local note; resolve manually (e.g. push first)"
                    .to_string(),
            ),
            // Local matches the last sync (it was short-circuited before the
            // download in the loop): keep the pre-existing behaviour.
            Some(base) if base == hash => PullDecision::Skip,
            // Drive also changed since last sync AND disagrees with the local
            // edit: a real conflict.
            Some(base) if base != drive_hash => PullDecision::Conflict(
                "local and Drive both changed since last sync -- skipped pull to avoid overwriting the local edit; resolve manually (e.g. push first)"
                    .to_string(),
            ),
            // Drive matches the last-synced base: only the local side moved.
            Some(_) => PullDecision::Skip,
        },
    }
}

/// Apply [`decide_pull`] for one file. Returns true when the manifest should
/// now record the Drive hash for `file_key`.
fn apply_pulled_file(
    local_path: &Path,
    file_key: &str,
    content: &str,
    drive_hash: &str,
    local: &LocalFile,
    base_hash: Option<&str>,
    result: &mut DriveSyncResult,
) -> bool {
    match decide_pull(local, base_hash, drive_hash) {
        PullDecision::Write => {
            // Temp-file + rename like every other vault write in this module:
            // a truncating write killed midway left a partial note.
            if let Err(e) = super::atomic_write(local_path, content.as_bytes()) {
                result.errors.push(format!("write {file_key}: {e}"));
                return false;
            }
            result.downloaded += 1;
            true
        }
        PullDecision::Adopt => {
            result.skipped += 1;
            true
        }
        PullDecision::Skip => {
            result.skipped += 1;
            false
        }
        PullDecision::Conflict(why) => {
            result.errors.push(format!("{file_key}: {why}"));
            false
        }
    }
}

/// Get Drive connection status and storage info.
pub async fn get_drive_status(token: &str, vault_name: &str) -> Result<DriveStatus, AppError> {
    let client = drive_client(token)?;

    let about = get_about(&client).await?;

    // Try to load manifest for file count
    let manifest_count = match ensure_vault_folder(&client, vault_name).await {
        Ok(vault_folder_id) => load_manifest(&client, &vault_folder_id)
            .await
            .map(|(_, m)| m.files.len() as u32)
            .unwrap_or(0),
        Err(_) => 0,
    };

    Ok(DriveStatus {
        connected: true,
        email: about.user.and_then(|u| u.email_address),
        storage_used_bytes: about
            .storage_quota
            .as_ref()
            .and_then(|q| q.usage.as_ref())
            .and_then(|u| u.parse().ok()),
        storage_limit_bytes: about
            .storage_quota
            .as_ref()
            .and_then(|q| q.limit.as_ref())
            .and_then(|l| l.parse().ok()),
        last_sync_at: None, // Loaded from manifest
        manifest_file_count: manifest_count,
    })
}

// ============================================================================
// Helpers
// ============================================================================

/// Recursively walk a directory and collect all .md files with their relative
/// paths. Propagates the first `read_dir` error (matches the pre-extraction
/// behavior — a Drive sync that silently skipped an unreadable local
/// subdirectory could push a stale/incomplete snapshot without the caller
/// knowing).
fn walk_markdown_files_relative(
    dir: &Path,
) -> Result<Vec<(String, std::path::PathBuf)>, std::io::Error> {
    let opts = WalkOptions {
        max_depth: WalkOptions::UNBOUNDED_DEPTH,
        on_error: ErrorPolicy::Abort,
        skip_hidden_files: false,
    };
    let files = walk_markdown_files(dir, &opts)?;
    Ok(files
        .into_iter()
        .map(|path| (relative_path(dir, &path), path))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only: outer guard so a missing client deadline fails, not hangs.
    const OUTER_GUARD: Duration = Duration::from_secs(5);
    const TEST_DEADLINE: Duration = Duration::from_millis(200);
    const IPC_CEILING: Duration = Duration::from_secs(10 * 60);

    /// A Drive call against a server that accepts and never answers must fail
    /// at the client deadline instead of hanging the sequential sync.
    #[tokio::test]
    async fn stalled_drive_call_fails_at_the_client_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _held = tokio::spawn(async move {
            // Hold the accepted socket open without ever replying.
            let _conn = listener.accept().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let client = build_drive_client("t", TEST_DEADLINE).unwrap();
        // The outer guard keeps a missing client deadline a failure, not a hang.
        let res = tokio::time::timeout(
            OUTER_GUARD,
            client.get(format!("http://{addr}/stall")).send(),
        )
        .await
        .expect("the client deadline must fire before the 5 s outer guard");
        let err = res.unwrap_err();
        assert!(err.is_timeout(), "expected a timeout, got {err}");
    }

    /// A second sync of a vault that is already syncing is refused (not run
    /// alongside), another vault is unaffected, and dropping the claim frees
    /// the vault again.
    #[test]
    fn a_second_sync_of_the_same_vault_is_refused_until_the_first_ends() {
        let first = SyncClaim::acquire("vault-single-flight-test").unwrap();
        assert!(matches!(
            SyncClaim::acquire("vault-single-flight-test"),
            Err(AppError::Validation(_))
        ));
        let other = SyncClaim::acquire("vault-single-flight-other").unwrap();
        drop(first);
        let again = SyncClaim::acquire("vault-single-flight-test");
        assert!(again.is_ok(), "released claim must free the vault");
        drop(other);
    }

    fn empty_result() -> DriveSyncResult {
        DriveSyncResult {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            errors: Vec::new(),
        }
    }

    /// A temp vault folder this test owns; never a real vault.
    fn temp_vault(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("drive_pull_{tag}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pull_one(path: &Path, drive: &str, base: Option<&str>, r: &mut DriveSyncResult) -> bool {
        let local = read_local_file(path);
        apply_pulled_file(
            path,
            "Notes/a.md",
            drive,
            &compute_content_hash(drive),
            &local,
            base,
            r,
        )
    }

    /// F2: a local note the manifest has never seen is not replaced by a
    /// differing Drive copy - it used to fall through to the write.
    #[test]
    fn an_unmanifested_local_note_is_not_overwritten() {
        let dir = temp_vault("unmanifested");
        let p = dir.join("a.md");
        std::fs::write(&p, "laptop edit").unwrap();
        let mut r = empty_result();

        let record = pull_one(&p, "drive copy", None, &mut r);

        assert!(!record, "no manifest entry may be recorded for a conflict");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "laptop edit");
        assert_eq!(r.downloaded, 0);
        assert_eq!(r.errors.len(), 1);
        assert!(r.errors[0].contains("Notes/a.md"), "{:?}", r.errors);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// F2: identical content with no manifest entry is adopted, not rewritten.
    #[test]
    fn an_unmanifested_identical_note_is_adopted_without_a_write() {
        let dir = temp_vault("adopt");
        let p = dir.join("a.md");
        std::fs::write(&p, "same").unwrap();
        let before = std::fs::metadata(&p).unwrap().modified().unwrap();
        let mut r = empty_result();

        assert!(pull_one(&p, "same", None, &mut r), "the hash is adopted");
        assert_eq!((r.skipped, r.downloaded), (1, 0));
        assert!(r.errors.is_empty());
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// F2: a local file that cannot be read as text is reported, not replaced.
    #[test]
    fn an_unreadable_local_file_is_not_overwritten() {
        let dir = temp_vault("unreadable");
        let p = dir.join("a.md");
        let bytes = [0xff_u8, 0xfe, 0x00, 0x41];
        std::fs::write(&p, bytes).unwrap();
        let mut r = empty_result();

        assert!(!pull_one(&p, "drive copy", Some("whatever"), &mut r));
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
        assert_eq!(r.downloaded, 0);
        assert_eq!(r.errors.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// F2: with nothing local the Drive copy is written whole.
    #[test]
    fn an_absent_local_file_is_written() {
        let dir = temp_vault("absent");
        let p = dir.join("a.md");
        let mut r = empty_result();

        assert!(pull_one(&p, "drive copy", None, &mut r));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "drive copy");
        assert_eq!(r.downloaded, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decide_pull_keeps_the_manifest_known_rules() {
        let local = LocalFile::Present { hash: "L".into() };
        // Local edited, Drive unchanged since base: leave the edit.
        assert_eq!(decide_pull(&local, Some("B"), "B"), PullDecision::Skip);
        // Both moved: conflict.
        assert!(matches!(
            decide_pull(&local, Some("B"), "D"),
            PullDecision::Conflict(_)
        ));
        // Converged.
        assert_eq!(decide_pull(&local, Some("B"), "L"), PullDecision::Adopt);
    }

    #[test]
    fn production_deadlines_stay_far_below_the_ipc_ceiling() {
        // One stalled call must fail well inside the 30 min wrapper budget.
        assert!(DRIVE_REQUEST_TIMEOUT < IPC_CEILING);
        assert!(DRIVE_CONNECT_TIMEOUT < DRIVE_REQUEST_TIMEOUT);
    }
}
