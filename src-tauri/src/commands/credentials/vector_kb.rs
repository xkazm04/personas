//! Tauri commands for vector knowledge base CRUD, ingestion, and search.

use std::sync::Arc;

use rusqlite::params;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_dialog::DialogExt;

use crate::background_job::spawn_guarded;
use crate::db::models::{
    KbDocument, KbEntity, KbExtractionRun, KbExtractionSchema, KbSearchQuery, KbSearchResponse,
    KnowledgeBase, VectorSearchResult,
};
use crate::db::repos::resources::audit_log;
use crate::db::{DbPool, UserDbPool};
use crate::engine::event_registry::event_name;
use crate::engine::vector_store::SqliteVectorStore;
use crate::engine::{kb_extract, kb_ingest};
use crate::error::AppError;
use crate::ipc_auth::require_auth;
use crate::AppState;

/// Maximum recursion depth when scanning directories.
const MAX_DIR_DEPTH: usize = 10;
/// Maximum number of files to collect from a directory scan.
const MAX_DIR_FILES: usize = 5000;
/// Maximum allowed top_k for vector search.
const MAX_TOP_K: usize = 200;

// ============================================================================
// Knowledge Base CRUD
// ============================================================================

#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn create_knowledge_base(
    state: State<'_, Arc<AppState>>,
    name: String,
    description: Option<String>,
) -> Result<KnowledgeBase, AppError> {
    require_auth(&state).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let credential_id = format!("kb-cred-{id}");
    let now = chrono::Utc::now().to_rfc3339();

    let embedder = state
        .embedding_manager
        .as_ref()
        .ok_or_else(|| AppError::Internal("Embedding manager not initialized".into()))?;
    let dims = embedder.dimensions() as i32;
    let model_name = embedder.model_name().to_string();

    // Step 1: Create vector index first — easiest to roll back (just DROP TABLE)
    let vs = state
        .vector_store
        .as_ref()
        .ok_or_else(|| AppError::Internal("Vector store not initialized".into()))?;
    vs.create_index(&id, dims as usize)?;

    // Step 2: Write both DB records. If either fails, clean up the vector index.
    let db_result: Result<(), AppError> = (|| {
        // Create KB record in user database
        {
            let conn = state.user_db.get()?;
            conn.execute(
                "INSERT INTO knowledge_bases (id, credential_id, name, description, embedding_model, embedding_dims, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![id, credential_id, name, description, model_name, dims, now],
            )?;
        }

        // Create credential entry in main DB so it appears in the vault
        {
            let conn = state.db.get()?;
            conn.execute(
                "INSERT OR IGNORE INTO persona_credentials
                 (id, name, service_type, encrypted_data, iv, metadata, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    credential_id,
                    format!("KB: {name}"),
                    "personas_vector_db",
                    "{}",
                    "",
                    format!(r#"{{"is_builtin":false,"kb_id":"{id}","description":"Vector knowledge base for semantic search."}}"#),
                    now,
                ],
            )?;
        }
        Ok(())
    })();

    if let Err(e) = db_result {
        tracing::error!(error = %e, kb_id = %id, "DB insert failed, cleaning up vector index");
        let _ = vs.drop_index(&id);
        // Best-effort cleanup of any partially written DB records
        if let Ok(conn) = state.user_db.get() {
            let _ = conn.execute("DELETE FROM knowledge_bases WHERE id = ?1", params![id]);
        }
        if let Ok(conn) = state.db.get() {
            let _ = conn.execute(
                "DELETE FROM persona_credentials WHERE id = ?1",
                params![credential_id],
            );
        }
        return Err(e);
    }

    let kb = kb_ingest::get_kb(&state.user_db, &id)?;

    audit_log::insert_warn(
        &state.db,
        &credential_id,
        &name,
        "kb_create",
        Some(&format!("model={model_name}, dims={dims}")),
    );

    Ok(kb)
}

#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn list_knowledge_bases(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<KnowledgeBase>, AppError> {
    require_auth(&state).await?;
    let conn = state.user_db.get()?;
    let mut stmt = conn.prepare(
        "SELECT id, credential_id, name, description, embedding_model, embedding_dims,
                chunk_size, chunk_overlap, document_count, chunk_count, status,
                created_at, updated_at
         FROM knowledge_bases ORDER BY created_at DESC",
    )?;

    let rows = stmt
        .query_map([], |row| {
            Ok(KnowledgeBase {
                id: row.get(0)?,
                credential_id: row.get(1)?,
                name: row.get(2)?,
                description: row.get(3)?,
                embedding_model: row.get(4)?,
                embedding_dims: row.get(5)?,
                chunk_size: row.get(6)?,
                chunk_overlap: row.get(7)?,
                document_count: row.get(8)?,
                chunk_count: row.get(9)?,
                status: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(rows)
}

#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn get_knowledge_base(
    state: State<'_, Arc<AppState>>,
    kb_id: String,
) -> Result<KnowledgeBase, AppError> {
    require_auth(&state).await?;
    kb_ingest::get_kb(&state.user_db, &kb_id)
}

#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn delete_knowledge_base(
    state: State<'_, Arc<AppState>>,
    kb_id: String,
) -> Result<(), AppError> {
    require_auth(&state).await?;

    // Get KB to find credential_id
    let kb = kb_ingest::get_kb(&state.user_db, &kb_id)?;

    // Cancel any active ingestion job for this KB before dropping tables.
    {
        let mut jobs = state.kb_ingest_jobs.lock().await;
        if let Some(token) = jobs.remove(&kb_id) {
            tracing::info!(kb_id = %kb_id, "Cancelling active ingestion job before KB deletion");
            token.cancel();
        }
    }
    // Brief yield to let the cancelled task observe the token and stop writing.
    tokio::task::yield_now().await;

    // Drop vector index
    if let Some(vs) = &state.vector_store {
        vs.drop_index(&kb_id)?;
    }

    // Delete from user DB in a transaction for consistency
    {
        let mut conn = state.user_db.get()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM kb_chunks WHERE kb_id = ?1", params![kb_id])?;
        tx.execute("DELETE FROM kb_documents WHERE kb_id = ?1", params![kb_id])?;
        tx.execute("DELETE FROM knowledge_bases WHERE id = ?1", params![kb_id])?;
        tx.commit()?;
    }

    // Delete credential from main DB
    {
        let conn = state.db.get()?;
        conn.execute(
            "DELETE FROM persona_credentials WHERE id = ?1",
            params![kb.credential_id],
        )?;
    }

    audit_log::insert_warn(&state.db, &kb.credential_id, &kb.name, "kb_delete", None);

    Ok(())
}

// ============================================================================
// Path Security
// ============================================================================

/// Directories and path components that must never be ingested.
/// Blocks credential files, SSH keys, system config, and other sensitive data.
const SENSITIVE_PATH_COMPONENTS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".gpg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".config/gcloud",
    ".password-store",
];

/// Exact sensitive file names (case-insensitive) that should be blocked.
const SENSITIVE_FILE_NAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".netrc",
    ".npmrc",
    "credentials.json",
    "service-account.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "known_hosts",
];

#[cfg(target_os = "windows")]
const SENSITIVE_PREFIXES: &[&str] = &["C:\\Windows\\", "C:\\ProgramData\\"];

#[cfg(not(target_os = "windows"))]
const SENSITIVE_PREFIXES: &[&str] = &["/etc/", "/var/", "/private/etc/"];

/// Reject paths that point to known sensitive files or system directories.
fn validate_path_safety(path: &str) -> Result<(), AppError> {
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_lowercase();

    // Block system directories
    for prefix in SENSITIVE_PREFIXES {
        let check = prefix.replace('\\', "/").to_lowercase();
        if lower.starts_with(&check) {
            return Err(AppError::Forbidden(format!(
                "Ingesting files from system directory is not allowed: {path}"
            )));
        }
    }

    // Block paths containing sensitive directory components
    for component in SENSITIVE_PATH_COMPONENTS {
        let pattern = format!("/{component}/");
        let pattern_end = format!("/{component}");
        if lower.contains(&pattern) || lower.ends_with(&pattern_end) {
            return Err(AppError::Forbidden(format!(
                "Path contains sensitive directory '{component}': {path}"
            )));
        }
        // Also check backslash variant for Windows
        let win_pattern = format!("\\{component}\\").to_lowercase();
        let win_end = format!("\\{component}").to_lowercase();
        if lower.contains(&win_pattern) || lower.ends_with(&win_end) {
            return Err(AppError::Forbidden(format!(
                "Path contains sensitive directory '{component}': {path}"
            )));
        }
    }

    // Block sensitive file names
    if let Some(file_name) = std::path::Path::new(path)
        .file_name()
        .and_then(|f| f.to_str())
    {
        let file_lower = file_name.to_lowercase();
        for sensitive in SENSITIVE_FILE_NAMES {
            if file_lower == sensitive.to_lowercase() {
                return Err(AppError::Forbidden(format!(
                    "Ingesting sensitive file is not allowed: {file_name}"
                )));
            }
        }
    }

    Ok(())
}

// ============================================================================
// Native File/Directory Pickers
// ============================================================================

/// Open the native OS file picker and return selected file paths.
/// This ensures paths are user-chosen via the OS dialog, not programmatically injected.
#[tauri::command]
#[tracing::instrument(skip(app, state))]
pub async fn kb_pick_files(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<String>, AppError> {
    require_auth(&state).await?;
    let app_clone = app.clone();
    let paths = tokio::task::spawn_blocking(move || {
        app_clone
            .dialog()
            .file()
            .set_title("Select files to ingest")
            .add_filter(
                "Supported Files",
                &[
                    "txt", "md", "html", "htm", "csv", "json", "yaml", "yml", "toml", "log", "rs",
                    "py", "js", "ts", "tsx", "jsx",
                ],
            )
            .blocking_pick_files()
    })
    .await
    .map_err(|e| AppError::Internal(format!("Dialog task failed: {e}")))?;

    match paths {
        Some(file_paths) => {
            let result: Vec<String> = file_paths
                .into_iter()
                .filter_map(|fp| fp.into_path().ok())
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            Ok(result)
        }
        None => Ok(Vec::new()), // User cancelled
    }
}

/// Open the native OS directory picker and return the selected path.
#[tauri::command]
#[tracing::instrument(skip(app, state))]
pub async fn kb_pick_directory(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Option<String>, AppError> {
    require_auth(&state).await?;
    let app_clone = app.clone();
    let path = tokio::task::spawn_blocking(move || {
        app_clone
            .dialog()
            .file()
            .set_title("Select directory to scan")
            .blocking_pick_folder()
    })
    .await
    .map_err(|e| AppError::Internal(format!("Dialog task failed: {e}")))?;

    match path {
        Some(fp) => {
            let p = fp
                .into_path()
                .map_err(|e| AppError::Internal(format!("Invalid path: {e}")))?;
            Ok(Some(p.to_string_lossy().to_string()))
        }
        None => Ok(None), // User cancelled
    }
}

// ============================================================================
// Document Ingestion
// ============================================================================

/// Shared helper that resolves embedder/vector_store from AppState, creates a
/// background ingestion job, and handles audit logging + error emission
/// consistently for both file and directory ingestion paths.
async fn spawn_ingest_job(
    app: &tauri::AppHandle,
    state: &AppState,
    kb: KnowledgeBase,
    file_paths: Vec<String>,
    audit_action: &str,
) -> Result<String, AppError> {
    let embedder = state
        .embedding_manager
        .as_ref()
        .ok_or_else(|| AppError::Internal("Embedding manager not initialized".into()))?
        .clone();
    let vector_store = state
        .vector_store
        .as_ref()
        .ok_or_else(|| AppError::Internal("Vector store not initialized".into()))?
        .clone();

    let file_count = file_paths.len();
    let job_id = uuid::Uuid::new_v4().to_string();
    let user_db = state.user_db.clone();
    let cancel = tokio_util::sync::CancellationToken::new();
    let job_id_clone = job_id.clone();
    let audit_pool = state.db.clone();
    let kb_cred_id = kb.credential_id.clone();
    let kb_name = kb.name.clone();
    let kb_id = kb.id.clone();
    let app = app.clone();
    let ingest_jobs = state.kb_ingest_jobs.clone();

    // Register the cancellation token so delete_knowledge_base can cancel us.
    // (async lock — kb_ingest_jobs is a tokio Mutex and this runs on the
    // runtime; blocking_lock() here is a documented panic.)
    {
        let mut jobs = ingest_jobs.lock().await;
        // One background job per KB: a second insert would evict the running
        // job's token (delete could no longer cancel it), and a reindex
        // drops/recreates the vector index under a running ingest.
        if jobs.contains_key(&kb_id) {
            return Err(AppError::Validation(
                "Another ingestion or reindex job is already running for this knowledge base"
                    .into(),
            ));
        }
        jobs.insert(kb_id.clone(), cancel.clone());
    }

    audit_log::insert_warn(
        &audit_pool,
        &kb_cred_id,
        &kb_name,
        audit_action,
        Some(&format!("{file_count} file(s)")),
    );

    let app_for_panic = app.clone();
    let ingest_jobs_for_panic = ingest_jobs.clone();
    let kb_id_for_panic = kb_id.clone();
    let audit_pool_for_panic = audit_pool.clone();
    let kb_cred_id_for_panic = kb_cred_id.clone();
    let kb_name_for_panic = kb_name.clone();
    let job_id_for_panic = job_id_clone.clone();

    spawn_guarded(
        "KB ingest",
        job_id_for_panic.clone(),
        async move {
            let result = kb_ingest::ingest_files(
                app.clone(),
                user_db,
                embedder,
                vector_store,
                kb,
                file_paths,
                job_id_clone.clone(),
                cancel,
            )
            .await;

            // Unregister the job now that ingestion is done.
            {
                let mut jobs = ingest_jobs.lock().await;
                jobs.remove(&kb_id);
            }

            match &result {
                Ok(_) => {
                    audit_log::insert_warn(
                        &audit_pool,
                        &kb_cred_id,
                        &kb_name,
                        "kb_ingest_complete",
                        Some(&format!("{file_count} file(s) ingested")),
                    );
                }
                Err(e) => {
                    tracing::error!(error = %e, "Ingestion failed");
                    let _ = audit_log::insert(
                        &audit_pool,
                        &kb_cred_id,
                        &kb_name,
                        "kb_ingest_failed",
                        None,
                        None,
                        Some(&e.to_string()),
                    );
                    let _ = app.emit(
                        event_name::KB_INGEST_ERROR,
                        serde_json::json!({
                            "jobId": job_id_clone,
                            "error": e.to_string()
                        }),
                    );
                }
            }
        },
        move |msg| async move {
            {
                let mut jobs = ingest_jobs_for_panic.lock().await;
                jobs.remove(&kb_id_for_panic);
            }
            let _ = audit_log::insert(
                &audit_pool_for_panic,
                &kb_cred_id_for_panic,
                &kb_name_for_panic,
                "kb_ingest_failed",
                None,
                None,
                Some(&msg),
            );
            let _ = app_for_panic.emit(
                event_name::KB_INGEST_ERROR,
                serde_json::json!({
                    "jobId": job_id_for_panic,
                    "error": msg
                }),
            );
        },
    );

    Ok(job_id)
}

#[tauri::command]
#[tracing::instrument(skip(app, state))]
pub async fn kb_ingest_files(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    kb_id: String,
    file_paths: Vec<String>,
) -> Result<String, AppError> {
    require_auth(&state).await?;

    // Canonicalize all paths to prevent traversal, then validate safety
    let canonical_paths: Vec<String> = file_paths
        .iter()
        .map(|p| {
            let canonical = std::fs::canonicalize(p)
                .map(|c| c.to_string_lossy().to_string())
                .map_err(|_| AppError::Validation(format!("Invalid file path: {p}")))?;
            validate_path_safety(&canonical)?;
            Ok(canonical)
        })
        .collect::<Result<_, AppError>>()?;

    let kb = kb_ingest::get_kb(&state.user_db, &kb_id)?;
    spawn_ingest_job(&app, &state, kb, canonical_paths, "kb_ingest_files").await
}

#[tauri::command]
#[tracing::instrument(skip(state, text))]
pub async fn kb_ingest_text(
    state: State<'_, Arc<AppState>>,
    kb_id: String,
    title: String,
    text: String,
) -> Result<usize, AppError> {
    require_auth(&state).await?;
    let kb = kb_ingest::get_kb(&state.user_db, &kb_id)?;
    let embedder = state
        .embedding_manager
        .as_ref()
        .ok_or_else(|| AppError::Internal("Embedding manager not initialized".into()))?;
    let vector_store = state
        .vector_store
        .as_ref()
        .ok_or_else(|| AppError::Internal("Vector store not initialized".into()))?;

    kb_ingest::ingest_text(&state.user_db, embedder, vector_store, &kb, &title, &text).await
}

#[tauri::command]
#[tracing::instrument(skip(app, state))]
pub async fn kb_ingest_directory(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    kb_id: String,
    dir_path: String,
    patterns: Vec<String>,
) -> Result<String, AppError> {
    require_auth(&state).await?;

    // Canonicalize directory path to prevent traversal, then validate safety
    let canonical_dir = std::fs::canonicalize(&dir_path)
        .map_err(|_| AppError::Validation(format!("Invalid directory path: {dir_path}")))?;
    if !canonical_dir.is_dir() {
        return Err(AppError::Validation(format!("Not a directory: {dir_path}")));
    }
    validate_path_safety(&canonical_dir.to_string_lossy())?;

    let allowed_exts: Vec<String> = if patterns.is_empty() {
        vec![
            "txt", "md", "html", "htm", "csv", "json", "yaml", "yml", "toml", "log", "rs", "py",
            "js", "ts", "tsx", "jsx",
        ]
        .into_iter()
        .map(String::from)
        .collect()
    } else {
        patterns
            .iter()
            .map(|p| {
                p.trim_start_matches("*.")
                    .trim_start_matches('.')
                    .to_string()
            })
            .collect()
    };

    let mut file_paths = Vec::new();
    collect_files_recursive(
        &canonical_dir,
        &allowed_exts,
        &mut file_paths,
        0,
        &canonical_dir,
    )?;

    if file_paths.is_empty() {
        return Err(AppError::Validation(
            "No supported files found in directory".into(),
        ));
    }

    let kb = kb_ingest::get_kb(&state.user_db, &kb_id)?;
    spawn_ingest_job(&app, &state, kb, file_paths, "kb_ingest_directory").await
}

fn collect_files_recursive(
    dir: &std::path::Path,
    allowed_exts: &[String],
    out: &mut Vec<String>,
    depth: usize,
    root_boundary: &std::path::Path,
) -> Result<(), AppError> {
    if depth > MAX_DIR_DEPTH || out.len() >= MAX_DIR_FILES {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        // Canonicalize each entry to resolve symlinks, then verify it
        // remains within the approved root directory. This prevents
        // symlink escapes that could exfiltrate sensitive files.
        let canonical = match std::fs::canonicalize(&path) {
            Ok(c) => c,
            Err(_) => continue, // Skip unresolvable entries
        };
        if !canonical.starts_with(root_boundary) {
            tracing::warn!(
                path = %path.display(),
                resolved = %canonical.display(),
                boundary = %root_boundary.display(),
                "Skipping symlink that escapes directory boundary"
            );
            continue;
        }

        if canonical.is_dir() {
            collect_files_recursive(&canonical, allowed_exts, out, depth + 1, root_boundary)?;
        } else if out.len() < MAX_DIR_FILES {
            if let Some(ext) = canonical.extension().and_then(|e| e.to_str()) {
                if allowed_exts.iter().any(|a| a.eq_ignore_ascii_case(ext)) {
                    out.push(canonical.to_string_lossy().to_string());
                }
            }
        }
    }
    Ok(())
}

/// Re-embed an entire knowledge base end-to-end: drop + recreate the vec table
/// and re-embed every stored chunk with the current embedding model. Runs as a
/// background job with progress on the same `kb:ingest_progress` /
/// `kb:ingest_complete` events as ingestion (returns the job id immediately).
///
/// Use it after the default embedding model changes (so a KB indexed with an
/// older model becomes searchable again) or to rebuild an index suspected of
/// drift. The job registers its CancellationToken under the KB id, so
/// `delete_knowledge_base` cancels an in-flight reindex just as it does an
/// ingest.
#[tauri::command]
#[tracing::instrument(skip(app, state))]
pub async fn kb_reindex(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    kb_id: String,
) -> Result<String, AppError> {
    require_auth(&state).await?;
    reindex_kb_internal(app, state.inner().clone(), kb_id).await
}

/// Body of [`kb_reindex`] without the IPC auth gate, callable from other
/// backend code that already holds an `Arc<AppState>` rather than a Tauri
/// `State`. The portability importer uses it: a bundle carries a knowledge
/// base's TEXT only, so the freshly imported KB has no vectors until this
/// runs.
pub async fn reindex_kb_internal(
    app: tauri::AppHandle,
    state: Arc<AppState>,
    kb_id: String,
) -> Result<String, AppError> {
    let state = &state;

    let kb = kb_ingest::get_kb(&state.user_db, &kb_id)?;

    let embedder = state
        .embedding_manager
        .as_ref()
        .ok_or_else(|| AppError::Internal("Embedding manager not initialized".into()))?
        .clone();
    let vector_store = state
        .vector_store
        .as_ref()
        .ok_or_else(|| AppError::Internal("Vector store not initialized".into()))?
        .clone();

    let job_id = uuid::Uuid::new_v4().to_string();
    let user_db = state.user_db.clone();
    let cancel = tokio_util::sync::CancellationToken::new();
    let job_id_clone = job_id.clone();
    let audit_pool = state.db.clone();
    let kb_cred_id = kb.credential_id.clone();
    let kb_name = kb.name.clone();
    let kb_id_task = kb.id.clone();
    let app_task = app.clone();
    let ingest_jobs = state.kb_ingest_jobs.clone();

    // Register the cancellation token so delete_knowledge_base can cancel us.
    {
        let mut jobs = ingest_jobs.lock().await;
        // One background job per KB: a second insert would evict the running
        // job's token (delete could no longer cancel it), and a reindex
        // drops/recreates the vector index under a running ingest.
        if jobs.contains_key(&kb_id_task) {
            return Err(AppError::Validation(
                "Another ingestion or reindex job is already running for this knowledge base"
                    .into(),
            ));
        }
        jobs.insert(kb_id_task.clone(), cancel.clone());
    }

    audit_log::insert_warn(&audit_pool, &kb_cred_id, &kb_name, "kb_reindex", None);

    let app_for_panic = app_task.clone();
    let ingest_jobs_for_panic = ingest_jobs.clone();
    let kb_id_for_panic = kb_id_task.clone();
    let audit_pool_for_panic = audit_pool.clone();
    let kb_cred_id_for_panic = kb_cred_id.clone();
    let kb_name_for_panic = kb_name.clone();
    let job_id_for_panic = job_id_clone.clone();

    spawn_guarded(
        "KB reindex",
        job_id_for_panic.clone(),
        async move {
            let result = kb_ingest::reindex_kb(
                app_task.clone(),
                user_db,
                embedder,
                vector_store,
                kb,
                job_id_clone.clone(),
                cancel,
            )
            .await;

            // Unregister the job now that reindex is done.
            {
                let mut jobs = ingest_jobs.lock().await;
                jobs.remove(&kb_id_task);
            }

            match &result {
                Ok(_) => {
                    audit_log::insert_warn(
                        &audit_pool,
                        &kb_cred_id,
                        &kb_name,
                        "kb_reindex_complete",
                        None,
                    );
                }
                Err(e) => {
                    tracing::error!(error = %e, "Reindex failed");
                    let _ = audit_log::insert(
                        &audit_pool,
                        &kb_cred_id,
                        &kb_name,
                        "kb_reindex_failed",
                        None,
                        None,
                        Some(&e.to_string()),
                    );
                    let _ = app_task.emit(
                        event_name::KB_INGEST_ERROR,
                        serde_json::json!({
                            "jobId": job_id_clone,
                            "error": e.to_string()
                        }),
                    );
                }
            }
        },
        move |msg| async move {
            {
                let mut jobs = ingest_jobs_for_panic.lock().await;
                jobs.remove(&kb_id_for_panic);
            }
            let _ = audit_log::insert(
                &audit_pool_for_panic,
                &kb_cred_id_for_panic,
                &kb_name_for_panic,
                "kb_reindex_failed",
                None,
                None,
                Some(&msg),
            );
            let _ = app_for_panic.emit(
                event_name::KB_INGEST_ERROR,
                serde_json::json!({
                    "jobId": job_id_for_panic,
                    "error": msg
                }),
            );
        },
    );

    Ok(job_id)
}

// ============================================================================
// Search
// ============================================================================

/// Overfetch multiplier for vector candidates before BM25 re-ranking.
/// We pull `top_k * RERANK_OVERFETCH` from the vector index (capped at
/// MAX_TOP_K), let BM25 reorder within that pool, then trim to top_k.
const RERANK_OVERFETCH: usize = 3;

/// Build an FTS5 MATCH expression from a free-text query.
///
/// Tokenizes on whitespace, escapes inner double-quotes, wraps each token as
/// an FTS5 quoted phrase, and joins with `OR`. This gives "any token matches"
/// semantics — appropriate for a re-ranker where we want to surface chunks
/// that mention any of the user's terms, not just chunks that mention all.
/// Returns an empty string when the query has no usable tokens; callers must
/// treat empty as "skip the FTS path".
fn build_fts5_query(query: &str) -> String {
    let tokens: Vec<String> = query
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    tokens.join(" OR ")
}

/// Reciprocal rank fusion over (vector_rank, fts_rank). The constant 60.0
/// follows the standard RRF recipe — small enough that top-ranked items
/// dominate, large enough that a chunk appearing only in the vector pool
/// still gets a non-trivial score even if BM25 ignores it.
///
/// Input order IS the vector ranking (rank = index + 1); `fts_ranks` maps
/// chunk_id → 1-based BM25 rank. Pure — extracted from `kb_search` so the
/// floor→RRF interaction is unit-testable.
fn rrf_rerank(
    matches: &[(String, f32)],
    fts_ranks: &std::collections::HashMap<String, usize>,
) -> Vec<(String, f32)> {
    const RRF_K: f32 = 60.0;
    let mut scored: Vec<(usize, f32)> = matches
        .iter()
        .enumerate()
        .map(|(idx, (cid, _))| {
            let v_rank = (idx + 1) as f32;
            let mut s = 1.0 / (RRF_K + v_rank);
            if let Some(fr) = fts_ranks.get(cid) {
                s += 1.0 / (RRF_K + (*fr as f32));
            }
            (idx, s)
        })
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    scored
        .into_iter()
        .map(|(idx, _)| matches[idx].clone())
        .collect()
}

#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn kb_search(
    state: State<'_, Arc<AppState>>,
    query: KbSearchQuery,
) -> Result<KbSearchResponse, AppError> {
    require_auth(&state).await?;

    let embedder = state
        .embedding_manager
        .as_ref()
        .ok_or_else(|| AppError::Internal("Embedding manager not initialized".into()))?;
    let vector_store = state
        .vector_store
        .as_ref()
        .ok_or_else(|| AppError::Internal("Vector store not initialized".into()))?;

    let top_k = query.top_k.unwrap_or(10).min(MAX_TOP_K);

    // Audit log the search (log query length, not raw text)
    audit_log::insert_warn(
        &state.db,
        &format!("kb:{}", query.kb_id),
        &query.kb_id,
        "kb_search",
        Some(&format!("query_len={}, top_k={top_k}", query.query.len())),
    );

    // Reconcile the query embedder with the model/dims this KB's index was built
    // with. embedding_model/embedding_dims are recorded at create time but were
    // never re-read on search, so a default-model change (new app version, edited
    // constant) silently embedded queries with the wrong model — either a hard
    // sqlite-vec dimension error or, worse, plausible-but-wrong neighbours
    // (bug-hunt 2026-06-07 mcp #2).
    let (kb_model, kb_dims): (String, i64) = {
        let conn = state.user_db.get()?;
        conn.query_row(
            "SELECT embedding_model, embedding_dims FROM knowledge_bases WHERE id = ?1",
            params![query.kb_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| AppError::NotFound(format!("Knowledge base not found: {}", query.kb_id)))?
    };
    if kb_model.as_str() != embedder.model_name() || kb_dims != embedder.dimensions() as i64 {
        return Err(AppError::Validation(format!(
            "This knowledge base was indexed with model '{kb_model}' ({kb_dims} dims) but the current \
             embedding model is '{}' ({} dims). Re-index the knowledge base to search it.",
            embedder.model_name(),
            embedder.dimensions()
        )));
    }

    // Embed the query
    let query_vec = embedder.embed_query(&query.query).await?;
    if query_vec.len() as i64 != kb_dims {
        return Err(AppError::Internal(format!(
            "Query embedding produced {} dims, expected {kb_dims}",
            query_vec.len()
        )));
    }

    // Vector search with overfetch: BM25 re-ranks within this pool. Vector
    // ranking is canonical — `score`/`distance` per chunk are unchanged. Only
    // the result ordering (and which chunks fall outside the top_k cut) can
    // shift relative to pure-vector behavior.
    let pool_size = top_k
        .saturating_mul(RERANK_OVERFETCH)
        .clamp(top_k, MAX_TOP_K);
    let mut matches = vector_store.search(&query.kb_id, &query_vec, pool_size)?;

    // Shared relevance floor — the same primitive (and threshold) the
    // companion brain uses (`retrieval::MAX_VECTOR_DISTANCE`, L2 over
    // MiniLM-normalized vectors; both stores embed with the same family).
    // Applied to the vector pool BEFORE RRF so BM25 can't resurrect a
    // semantically-unrelated chunk, and BEFORE truncation so the caller
    // learns how much noise was cut. Without this floor, small corpora
    // returned pure top-K-by-rank garbage: the least-irrelevant chunks padded
    // every result set because `min_score` is rarely set. `min_score` still
    // applies afterward (in the hydration loop) when it is stricter.
    let (kept, floor_filtered) =
        crate::retrieval::filter_by_distance_floor(&matches, crate::retrieval::MAX_VECTOR_DISTANCE);
    matches = kept;

    if matches.is_empty() {
        return Ok(KbSearchResponse {
            results: Vec::new(),
            floor_filtered,
        });
    }

    // BM25 re-rank within the vector candidate pool. Vector candidates always
    // win the `score` field; BM25 only nudges ordering when a chunk also
    // contains the user's literal tokens. Failures here degrade to vector-only
    // ordering — never block the search.
    let fts_query = build_fts5_query(&query.query);
    if !fts_query.is_empty() && matches.len() > 1 {
        let candidate_ids: Vec<&str> = matches.iter().map(|(id, _)| id.as_str()).collect();
        let chunk_ids_json = match serde_json::to_string(&candidate_ids) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to serialize FTS candidate IDs; falling back to vector ranking");
                String::new()
            }
        };

        if !chunk_ids_json.is_empty() {
            let fts_ranks: std::collections::HashMap<String, usize> = match state.user_db.get() {
                Ok(conn) => {
                    let result: Result<std::collections::HashMap<String, usize>, rusqlite::Error> =
                        (|| {
                            let mut stmt = conn.prepare_cached(
                                "SELECT c.id
                             FROM kb_chunks_fts f
                             JOIN kb_chunks c ON c.rowid = f.rowid
                             WHERE f.content MATCH ?1
                               AND c.kb_id = ?2
                               AND c.id IN (SELECT value FROM json_each(?3))
                             ORDER BY bm25(kb_chunks_fts) ASC",
                            )?;
                            let mut map = std::collections::HashMap::new();
                            let rows = stmt.query_map(
                                params![fts_query, query.kb_id, chunk_ids_json],
                                |row| row.get::<_, String>(0),
                            )?;
                            for (i, row) in rows.flatten().enumerate() {
                                map.insert(row, i + 1);
                            }
                            Ok(map)
                        })();
                    match result {
                        Ok(map) => map,
                        Err(e) => {
                            tracing::warn!(error = %e, "BM25 re-rank query failed; falling back to vector ranking");
                            std::collections::HashMap::new()
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Could not acquire user_db conn for BM25 re-rank");
                    std::collections::HashMap::new()
                }
            };

            if !fts_ranks.is_empty() {
                matches = rrf_rerank(&matches, &fts_ranks);
            }
        }
    }

    // Trim back to the caller's top_k after re-ranking — but ONLY when no
    // selector filter is set. `min_score` is a threshold (post-filtering it is
    // correct), whereas `filter_source` SELECTS a subset: trimming first would
    // hand the caller "however many of the global top_k happen to live under
    // that path", which is usually a handful and often zero, rather than the
    // top_k best matches within that path. When a selector is present we carry
    // the whole candidate pool (already bounded by MAX_TOP_K) into hydration
    // and cut to top_k after filtering, in the loop below.
    if query.filter_source.is_none() {
        matches.truncate(top_k);
    }

    // Hydrate results with chunk and document metadata in a single batch query.
    // Uses json_each() with a single JSON array parameter so the query shape is
    // stable regardless of result count, allowing SQLite to cache the query plan.
    let conn = state.user_db.get()?;

    let chunk_ids_json = serde_json::to_string(
        &matches
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
    )
    .map_err(|e| AppError::Internal(format!("Failed to serialize chunk IDs: {e}")))?;

    let mut stmt = conn.prepare_cached(
        "SELECT c.id, c.document_id, c.content, c.metadata_json,
                c.source_page, c.extraction_confidence,
                d.title, d.source_path
         FROM kb_chunks c
         JOIN kb_documents d ON d.id = c.document_id
         WHERE c.id IN (SELECT value FROM json_each(?1))",
    )?;

    let rows = stmt.query_map(params![chunk_ids_json], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<i32>>(4)?,
            row.get::<_, f32>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<String>>(7)?,
        ))
    })?;

    // Collect hydrated rows keyed by chunk_id
    let mut hydrated: std::collections::HashMap<String, HydratedChunk> =
        std::collections::HashMap::with_capacity(matches.len());
    for (cid, doc_id, content, meta_json, source_page, confidence, doc_title, source_path) in
        rows.flatten()
    {
        hydrated.insert(
            cid,
            HydratedChunk {
                document_id: doc_id,
                content,
                metadata_json: meta_json,
                source_page,
                extraction_confidence: confidence,
                document_title: doc_title,
                source_path,
            },
        );
    }

    let results = select_search_results(&matches, &mut hydrated, top_k, &query);

    Ok(KbSearchResponse {
        results,
        floor_filtered,
    })
}

/// A `kb_chunks` ⨝ `kb_documents` row, hydrated for one candidate match.
struct HydratedChunk {
    document_id: String,
    content: String,
    metadata_json: Option<String>,
    source_page: Option<i32>,
    extraction_confidence: f32,
    document_title: String,
    source_path: Option<String>,
}

/// Apply the caller's filters over the candidate pool in ranking order and cut
/// at `top_k`.
///
/// The cut happens HERE, after filtering — not before. `filter_source` selects
/// a subset of the corpus, so trimming the pool to `top_k` first would return
/// "however many of the global top_k happen to live under that path" (usually a
/// handful, often zero) instead of the `top_k` best matches within it. When no
/// selector is set the caller has already trimmed to `top_k`, so this loop is a
/// straight pass-through.
fn select_search_results(
    matches: &[(String, f32)],
    hydrated: &mut std::collections::HashMap<String, HydratedChunk>,
    top_k: usize,
    query: &KbSearchQuery,
) -> Vec<VectorSearchResult> {
    let mut results = Vec::with_capacity(top_k.min(matches.len()));

    for (chunk_id, distance) in matches {
        if results.len() >= top_k {
            break;
        }
        let Some(chunk) = hydrated.remove(chunk_id) else {
            continue;
        };

        // Convert distance to a 0-1 score (lower distance = higher score)
        let score = 1.0 / (1.0 + distance);

        // Apply min_score filter
        if let Some(min) = query.min_score {
            if score < min {
                continue;
            }
        }

        // Apply source filter
        if let Some(ref filter) = query.filter_source {
            match chunk.source_path {
                Some(ref sp) if sp.starts_with(filter) => {}
                _ => continue,
            }
        }

        let metadata = chunk
            .metadata_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok());

        results.push(VectorSearchResult {
            chunk_id: chunk_id.clone(),
            document_id: chunk.document_id,
            document_title: chunk.document_title,
            content: chunk.content,
            score,
            distance: *distance,
            source_path: chunk.source_path,
            source_page: chunk.source_page,
            extraction_confidence: chunk.extraction_confidence,
            metadata,
        });
    }

    results
}

// ============================================================================
// Document Management
// ============================================================================

#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn kb_list_documents(
    state: State<'_, Arc<AppState>>,
    kb_id: String,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<KbDocument>, AppError> {
    require_auth(&state).await?;
    kb_ingest::list_kb_documents(
        &state.user_db,
        &kb_id,
        limit.map(i64::from),
        offset.map(i64::from),
    )
}

/// A Markdown overview of everything in a knowledge base — read this before
/// searching it. Costs a few hundred tokens and tells an agent what the corpus
/// contains, how large each document is, and which parts are unreadable scans.
#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn kb_corpus_map(
    state: State<'_, Arc<AppState>>,
    kb_id: String,
) -> Result<String, AppError> {
    require_auth(&state).await?;
    kb_ingest::kb_corpus_map(&state.user_db, &kb_id)
}

// ============================================================================
// Structured Extraction (LLM document -> typed rows) — see vector/DESIGN.md
// ============================================================================

/// Pass 1: propose an extraction schema by sampling the KB. Synchronous (one
/// LLM call) — the user reviews/edits the result before running extraction.
#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn kb_infer_schema(
    state: State<'_, Arc<AppState>>,
    kb_id: String,
) -> Result<KbExtractionSchema, AppError> {
    require_auth(&state).await?;
    kb_extract::infer_schema(&state.user_db, &kb_id).await
}

/// Pass 2: run extraction against an approved schema. Creates a run row and
/// processes documents in a background task; progress arrives on
/// `kb-extraction-progress`. Returns the run id immediately.
#[tauri::command]
#[tracing::instrument(skip(app, state, schema))]
pub async fn kb_run_extraction(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    kb_id: String,
    schema: KbExtractionSchema,
) -> Result<String, AppError> {
    require_auth(&state).await?;

    let run_id = uuid::Uuid::new_v4().to_string();
    kb_extract::create_run(&state.user_db, &kb_id, &run_id, &schema)?;

    let user_db = state.user_db.clone();
    let run_id_task = run_id.clone();
    // Who waits: this task. `run_extraction` itself finalizes the ledger row
    // and emits the terminal event on every Ok/Err path, so an Err here is
    // only logged. A panic skips both, so it is caught and given the same
    // terminal outcome: a `failed` row and a `failed` event, never a Run
    // button that spins until the modal closes.
    let (panic_app, panic_db, panic_kb, panic_run) =
        (app.clone(), user_db.clone(), kb_id.clone(), run_id.clone());
    crate::background_job::spawn_guarded(
        "kb_extraction",
        run_id.clone(),
        async move {
            if let Err(e) =
                kb_extract::run_extraction(app, user_db, kb_id, run_id_task.clone(), schema).await
            {
                tracing::error!(run_id = %run_id_task, error = %e, "KB extraction run failed");
            }
        },
        move |panic_msg| async move {
            let reason = format!("KB extraction run panicked: {panic_msg}");
            if let Err(e) = kb_extract::finalize_run(&panic_db, &panic_run, 0, Some(&reason)) {
                tracing::error!(run_id = %panic_run, error = %e, "Failed to record panicked KB extraction run");
            }
            kb_extract::emit_progress(
                &panic_app,
                &kb_extract::failed_progress(&panic_kb, &panic_run, &reason),
            );
        },
    );

    Ok(run_id)
}

/// All extraction runs for a KB, newest first.
#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn kb_list_extraction_runs(
    state: State<'_, Arc<AppState>>,
    kb_id: String,
) -> Result<Vec<KbExtractionRun>, AppError> {
    require_auth(&state).await?;
    kb_extract::list_runs(&state.user_db, &kb_id)
}

/// Extracted entities for a KB, optionally filtered to one entity type.
#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn kb_list_entities(
    state: State<'_, Arc<AppState>>,
    kb_id: String,
    entity_type: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<KbEntity>, AppError> {
    require_auth(&state).await?;
    kb_extract::list_entities(
        &state.user_db,
        &kb_id,
        entity_type.as_deref(),
        limit.map(i64::from),
        offset.map(i64::from),
    )
}

#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn kb_delete_document(
    state: State<'_, Arc<AppState>>,
    document_id: String,
) -> Result<(), AppError> {
    require_auth(&state).await?;
    let mut conn = state.user_db.get()?;

    // Run all deletes (vectors, chunks, document) and counter update in a
    // single transaction so the database never enters an inconsistent state.
    let tx = conn.transaction()?;

    // Look up KB ID and chunk IDs inside the transaction
    let kb_id: String = tx.query_row(
        "SELECT kb_id FROM kb_documents WHERE id = ?1",
        params![document_id],
        |row| row.get(0),
    )?;

    let chunk_ids: Vec<String> = {
        let mut stmt = tx.prepare("SELECT id FROM kb_chunks WHERE document_id = ?1")?;
        let ids = stmt
            .query_map(params![document_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids
    };

    // Delete vectors from the vec0 virtual table (same SQLite DB).
    //
    // Documents are only ever ingested while the vector store is present
    // (kb_ingest requires it), so every chunk has corresponding vectors in the
    // vec0 index. If the store is unavailable now (init failed / ml disabled),
    // deleting the chunk and document rows below while leaving their vectors
    // behind would permanently desync the vec0 index from the relational tables:
    // kb_search would return orphaned vectors and silently shrink results.
    // Refuse the partial delete instead -- the transaction rolls back on this
    // early return, keeping the operation all-or-nothing. The user can retry
    // once the knowledge-base engine is initialized.
    match &state.vector_store {
        Some(_) => {
            crate::engine::vector_store::delete_vectors_by_chunks(&tx, &kb_id, &chunk_ids)?;
        }
        None => {
            return Err(AppError::Execution(
                "Vector store is unavailable; refusing to delete document because its \
                 vectors cannot be removed (this would desync the vector index). \
                 Retry once the knowledge-base engine is initialized."
                    .to_string(),
            ));
        }
    }

    // Delete chunks, then the document row
    tx.execute(
        "DELETE FROM kb_chunks WHERE document_id = ?1",
        params![document_id],
    )?;
    tx.execute(
        "DELETE FROM kb_documents WHERE id = ?1",
        params![document_id],
    )?;

    // Update counters in the same transaction
    tx.execute(
        "UPDATE knowledge_bases SET
            document_count = (SELECT COUNT(*) FROM kb_documents WHERE kb_id = ?1 AND status = 'indexed'),
            chunk_count = (SELECT COUNT(*) FROM kb_chunks WHERE kb_id = ?1),
            updated_at = datetime('now')
         WHERE id = ?1",
        params![kb_id],
    )?;

    tx.commit()?;

    audit_log::insert_warn(
        &state.db,
        &format!("kb:{kb_id}"),
        &kb_id,
        "kb_doc_delete",
        Some(&format!("doc={document_id}, chunks={}", chunk_ids.len())),
    );

    Ok(())
}

// ============================================================================
// Startup Reconciliation
// ============================================================================

/// Detect and clean up orphaned KB records left by crashes during creation.
///
/// Checks for two inconsistency types:
/// 1. KB exists in `user_db.knowledge_bases` but has no matching credential in
///    `db.persona_credentials` — delete the orphaned user_db record and drop
///    the vector index if it exists.
/// 2. Credential exists in `db.persona_credentials` (service_type =
///    `personas_vector_db`) but has no matching KB in `user_db.knowledge_bases`
///    — delete the orphaned credential.
pub fn reconcile_orphaned_kb_records(
    db: &DbPool,
    user_db: &UserDbPool,
    vector_store: &SqliteVectorStore,
) {
    let mut cleaned = 0u32;

    // Case 1: KB rows in user_db without a matching credential in main db
    if let Ok(user_conn) = user_db.get() {
        let kb_rows: Vec<(String, String)> = (|| -> Result<Vec<_>, rusqlite::Error> {
            let mut stmt = user_conn.prepare("SELECT id, credential_id FROM knowledge_bases")?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })()
        .unwrap_or_default();

        for (kb_id, cred_id) in &kb_rows {
            let cred_exists = (|| -> Result<bool, rusqlite::Error> {
                let conn = db
                    .get()
                    .map_err(|e| rusqlite::Error::InvalidParameterName(e.to_string()))?;
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM persona_credentials WHERE id = ?1",
                    params![cred_id],
                    |row| row.get(0),
                )?;
                Ok(count > 0)
            })()
            .unwrap_or(true); // If we can't check, assume it exists (don't delete)

            if !cred_exists {
                tracing::warn!(
                    kb_id = %kb_id,
                    credential_id = %cred_id,
                    "Orphaned KB record found (no matching credential), cleaning up"
                );
                let _ = vector_store.drop_index(kb_id);
                let _ = user_conn.execute("DELETE FROM kb_chunks WHERE kb_id = ?1", params![kb_id]);
                let _ =
                    user_conn.execute("DELETE FROM kb_documents WHERE kb_id = ?1", params![kb_id]);
                let _ =
                    user_conn.execute("DELETE FROM knowledge_bases WHERE id = ?1", params![kb_id]);
                cleaned += 1;
            }
        }
    }

    // Case 2: Credential rows in main db without a matching KB in user_db
    if let Ok(main_conn) = db.get() {
        let cred_rows: Vec<(String, Option<String>)> = (|| -> Result<Vec<_>, rusqlite::Error> {
            let mut stmt = main_conn.prepare(
                "SELECT id, metadata FROM persona_credentials WHERE service_type = 'personas_vector_db'",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })()
        .unwrap_or_default();

        for (cred_id, metadata) in &cred_rows {
            let kb_id = metadata
                .as_deref()
                .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
                .and_then(|v| v.get("kb_id")?.as_str().map(String::from));

            let Some(kb_id) = kb_id else { continue };

            let kb_exists = (|| -> Result<bool, rusqlite::Error> {
                let conn = user_db
                    .get()
                    .map_err(|e| rusqlite::Error::InvalidParameterName(e.to_string()))?;
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM knowledge_bases WHERE id = ?1",
                    params![kb_id],
                    |row| row.get(0),
                )?;
                Ok(count > 0)
            })()
            .unwrap_or(true); // If we can't check, assume it exists

            if !kb_exists {
                tracing::warn!(
                    credential_id = %cred_id,
                    kb_id = %kb_id,
                    "Orphaned KB credential found (no matching knowledge_base), cleaning up"
                );
                let _ = main_conn.execute(
                    "DELETE FROM persona_credentials WHERE id = ?1",
                    params![cred_id],
                );
                let _ = vector_store.drop_index(&kb_id);
                cleaned += 1;
            }
        }
    }

    if cleaned > 0 {
        tracing::info!("KB reconciliation: cleaned up {cleaned} orphaned record(s)");
    }
}

#[cfg(test)]
mod search_floor_tests {
    use super::*;
    use crate::engine::vector_store::SqliteVectorStore;
    use crate::retrieval::{filter_by_distance_floor, MAX_VECTOR_DISTANCE};
    use r2d2_sqlite::SqliteConnectionManager;

    const KB_ID: &str = "cccccccc-1111-2222-3333-444444444444";

    fn vec_pool() -> crate::db::UserDbPool {
        crate::engine::vector_store::ensure_vec_registered_pub();
        let tmp = std::env::temp_dir().join(format!("kb_floor_test_{}.db", uuid::Uuid::new_v4()));
        let manager = SqliteConnectionManager::file(&tmp);
        r2d2::Pool::builder().max_size(2).build(manager).unwrap()
    }

    /// Seeded-vector proof of the kb_search floor pipeline: vectors beyond the
    /// shared MAX_VECTOR_DISTANCE floor are dropped (and counted) BEFORE RRF,
    /// and the hits inside the floor keep an IDENTICAL RRF ranking to what
    /// they'd have had if the far vectors never existed.
    #[test]
    fn floor_drops_far_seeded_vectors_and_preserves_rrf_ranking() {
        let pool = vec_pool();
        let vs = SqliteVectorStore::new(pool.clone());
        vs.create_index(KB_ID, 4).unwrap();

        // Unit query vector; L2 distance to a unit vector at angle θ is
        // sqrt(2(1-cosθ)). Near vectors are well inside the 1.30 floor; the
        // two "far" ones are orthogonal / opposite (distance √2 / 2.0).
        let query = [1.0f32, 0.0, 0.0, 0.0];
        let seeds: &[(&str, [f32; 4])] = &[
            ("near-a", [1.0, 0.0, 0.0, 0.0]),         // d = 0
            ("near-b", [0.9, 0.435_889_9, 0.0, 0.0]), // unit, d ≈ 0.447
            ("near-c", [0.6, 0.8, 0.0, 0.0]),         // unit, d ≈ 0.894
            ("far-x", [0.0, 1.0, 0.0, 0.0]),          // orthogonal, d ≈ 1.414
            ("far-y", [-1.0, 0.0, 0.0, 0.0]),         // opposite,  d = 2
        ];
        let entries: Vec<(String, Vec<f32>)> = seeds
            .iter()
            .map(|(id, v)| (id.to_string(), v.to_vec()))
            .collect();
        vs.insert_vectors(KB_ID, &entries).unwrap();

        let matches = vs.search(KB_ID, &query, 10).unwrap();
        assert_eq!(matches.len(), 5);

        // Floor BEFORE RRF — exactly what kb_search does.
        let (kept, dropped) = filter_by_distance_floor(&matches, MAX_VECTOR_DISTANCE);
        assert_eq!(dropped, 2, "both far vectors must be floor-filtered");
        let kept_ids: Vec<&str> = kept.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(kept_ids, vec!["near-a", "near-b", "near-c"]);

        // RRF over the floored pool, with an FTS signal boosting near-c.
        let mut fts_ranks = std::collections::HashMap::new();
        fts_ranks.insert("near-c".to_string(), 1usize);
        let ranked = rrf_rerank(&kept, &fts_ranks);

        // Same RRF over a pool that NEVER contained the far vectors: the
        // in-floor hits' ranking must be identical — the floor removes noise
        // without perturbing how the surviving hits order among themselves.
        let clean: Vec<(String, f32)> = matches
            .iter()
            .filter(|(id, _)| id.starts_with("near"))
            .cloned()
            .collect();
        let ranked_clean = rrf_rerank(&clean, &fts_ranks);
        assert_eq!(ranked, ranked_clean, "floor must not perturb RRF ranking");

        // And the FTS boost actually reordered within the floored pool —
        // proving RRF ran on the floored pool, not on raw vector order:
        // near-c fuses 1/(60+3) + 1/(60+1) ≈ 0.0323, beating near-a's
        // vector-only 1/(60+1) ≈ 0.0164.
        let ranked_ids: Vec<&str> = ranked.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ranked_ids, vec!["near-c", "near-a", "near-b"]);
    }
}

#[cfg(test)]
mod search_filter_tests {
    use super::*;
    use std::collections::HashMap;

    fn chunk(source_path: &str) -> HydratedChunk {
        HydratedChunk {
            document_id: "doc".into(),
            content: "body".into(),
            metadata_json: None,
            source_page: None,
            extraction_confidence: 1.0,
            document_title: "title".into(),
            source_path: Some(source_path.into()),
        }
    }

    /// A pool where only every 5th chunk lives under `/reports/`. The caller
    /// asks for 3 results scoped to that path.
    fn sparse_pool() -> (Vec<(String, f32)>, HashMap<String, HydratedChunk>) {
        let mut matches = Vec::new();
        let mut hydrated = HashMap::new();
        for i in 0..30 {
            let id = format!("c{i}");
            let path = if i % 5 == 0 {
                "/reports/q3"
            } else {
                "/notes/x"
            };
            matches.push((id.clone(), i as f32 * 0.01));
            hydrated.insert(id, chunk(path));
        }
        (matches, hydrated)
    }

    fn scoped_query() -> KbSearchQuery {
        KbSearchQuery {
            kb_id: "kb".into(),
            query: "q".into(),
            top_k: Some(3),
            min_score: None,
            filter_source: Some("/reports/".into()),
        }
    }

    /// The regression: cutting the pool to top_k BEFORE applying `filter_source`
    /// leaves the caller with only the scoped chunks that happened to land in
    /// the global top 3 — here exactly one (`c0`), not the three that exist.
    #[test]
    fn pre_truncating_the_pool_starves_a_scoped_search() {
        let (matches, mut hydrated) = sparse_pool();
        let mut truncated = matches.clone();
        truncated.truncate(3); // the old ordering

        let results = select_search_results(&truncated, &mut hydrated, 3, &scoped_query());
        assert_eq!(results.len(), 1, "old ordering under-fills a scoped search");
    }

    /// The fix: filtering over the whole candidate pool and cutting afterwards
    /// returns a full top_k of in-scope hits, still in ranking order.
    #[test]
    fn filtering_before_the_cut_fills_top_k_in_ranking_order() {
        let (matches, mut hydrated) = sparse_pool();

        let results = select_search_results(&matches, &mut hydrated, 3, &scoped_query());

        assert_eq!(results.len(), 3);
        let ids: Vec<&str> = results.iter().map(|r| r.chunk_id.as_str()).collect();
        assert_eq!(ids, vec!["c0", "c5", "c10"]);
        assert!(results
            .iter()
            .all(|r| r.source_path.as_deref() == Some("/reports/q3")));
    }

    /// A chunk with no `source_path` can never satisfy a source filter.
    #[test]
    fn null_source_path_is_excluded_by_a_source_filter() {
        let matches = vec![("c0".to_string(), 0.1)];
        let mut hydrated = HashMap::new();
        hydrated.insert(
            "c0".to_string(),
            HydratedChunk {
                source_path: None,
                ..chunk("/reports/q3")
            },
        );

        let results = select_search_results(&matches, &mut hydrated, 3, &scoped_query());
        assert!(results.is_empty());
    }

    /// `min_score` stays a threshold, not a selector — it trims, and the loop
    /// never returns more than top_k.
    #[test]
    fn min_score_trims_and_top_k_caps() {
        let (matches, mut hydrated) = sparse_pool();
        let query = KbSearchQuery {
            top_k: Some(4),
            min_score: None,
            filter_source: None,
            ..scoped_query()
        };

        let results = select_search_results(&matches, &mut hydrated, 4, &query);
        assert_eq!(results.len(), 4, "unscoped search fills top_k");

        // score = 1/(1+distance); distance 0.00..0.29 over the pool, so a 0.99
        // floor keeps only the first few.
        let (matches, mut hydrated) = sparse_pool();
        let strict = KbSearchQuery {
            min_score: Some(0.99),
            ..query
        };
        let results = select_search_results(&matches, &mut hydrated, 4, &strict);
        assert!(
            results.len() < 4 && !results.is_empty(),
            "min_score trims the result set, got {}",
            results.len()
        );
    }
}
