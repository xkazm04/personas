use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::Utc;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;
use tauri::{AppHandle, State};
use tokio_util::sync::CancellationToken;

use crate::db::models::{OcrDocument, OcrResult};
use crate::db::repos::resources::{credentials, ocr as repo};
use crate::db::DbPool;
use crate::engine::path_safety::{validate_file_access_path, ALLOWED_OCR_EXTENSIONS};
use crate::error::AppError;
use crate::ipc_auth::require_auth_sync;
use crate::AppState;
use crate::SHARED_HTTP;

// ---------------------------------------------------------------------------
// Gemini Vision OCR
// ---------------------------------------------------------------------------

// NOT bumped to gemini-3.8-flash on 2026-09-02, deliberately, and this is the reason so
// nobody re-derives it. 3.8 Flash shipped that day and IS the current text/agentic Flash
// (the fleet moved other call sites to it the same day), but this is a VISION path: it
// posts inline image bytes. On 2026-09-02 the provider had published the id on its model
// list while the spec table carrying INPUT MODALITIES was still unpublished, so 3.8's
// image-input support was undocumented rather than confirmed. Swapping an OCR engine on
// the assumption that a Flash model is multimodal is exactly the guess this codebase
// should not make: if it is wrong, every OCR call fails at once.
//
// TO CLOSE: re-read the model page for gemini-3.8-flash; if it lists image input, bump
// this constant and the vision connector options in scripts/connectors/builtin/
// gemini-vision.json together. Nothing else here needs to change.
const DEFAULT_GEMINI_MODEL: &str = "gemini-3.5-flash";
const OCR_SYSTEM_PROMPT: &str =
    "Extract ALL text from this image/document. Preserve the original structure, \
     paragraphs, headers, lists, and tables as closely as possible. \
     Return ONLY the extracted text, no commentary.";

/// Hard cap on bytes sent to a Vision OCR backend. 20 MB matches Gemini's
/// documented inline-data ceiling and keeps base64-encoded payloads within
/// reasonable HTTP body size for any provider; larger files should be
/// pre-split or run through a native PDF text path.
const MAX_OCR_FILE_BYTES: u64 = 20 * 1024 * 1024;

/// Deadline for one Claude CLI OCR run. The renderer gives up at 300 s
/// (`ocrDriveFileClaude` in src/api/drive/fs.ts); this must stay below that so
/// the backend never saves a document the drawer already reported as failed,
/// and never leaves the CLI running on the user's plan after the UI moved on.
const CLAUDE_OCR_DEADLINE: std::time::Duration = std::time::Duration::from_secs(280);

/// Await `fut` for at most `deadline`; an expiry is an `AppError::Internal`
/// naming the limit. The future is dropped on expiry, and the OCR child is
/// spawned with `kill_on_drop`, so dropping it ends the process.
async fn within_deadline<T>(
    deadline: std::time::Duration,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, AppError> {
    tokio::time::timeout(deadline, fut).await.map_err(|_| {
        AppError::Internal(format!(
            "Claude Code OCR timed out after {} s and was stopped",
            deadline.as_secs()
        ))
    })
}

/// Registry of in-flight OCR cancellation tokens, keyed by client-supplied
/// `operation_id`. Each entry pairs the `CancellationToken` with a process-
/// unique registration handle so that two runs sharing an `operation_id`
/// (a stale/reused id from a re-mounted drawer, or a hardcoded default) do
/// not corrupt each other's cancellation identity: the second `register`
/// overwrites the first's entry, and when the first run finishes its guard
/// only removes the entry if the stored handle still matches its own —
/// otherwise it leaves the newer run's live token in place.
///
/// The `cancel_ocr_operation` command pulls the token out and signals it;
/// the OCR call's `tokio::select!` resolves to the cancellation arm and
/// returns an "OCR cancelled" error.
static OCR_CANCEL_TOKENS: LazyLock<Mutex<HashMap<String, (u64, CancellationToken)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Monotonic source of per-registration handles. Each `register_cancel_token`
/// call claims a fresh value, giving every in-flight run a unique identity
/// even when they share an `operation_id`.
static OCR_CANCEL_HANDLE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Register a cancellation token for `operation_id`, returning the token and
/// the unique handle that identifies this particular registration. If another
/// run is already registered under the same id, its entry is overwritten (it
/// stays cancellable via the new token) and its guard becomes a no-op on drop.
fn register_cancel_token(operation_id: &str) -> (u64, CancellationToken) {
    let token = CancellationToken::new();
    let handle = OCR_CANCEL_HANDLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut map = OCR_CANCEL_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(operation_id.to_string(), (handle, token.clone()));
    (handle, token)
}

/// Remove the registry entry for `operation_id` only when it still belongs to
/// the registration identified by `handle`. This identity check is what keeps
/// a finished run from deleting a newer same-id run's still-live token.
fn deregister_cancel_token(operation_id: &str, handle: u64) {
    let mut map = OCR_CANCEL_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    if let std::collections::hash_map::Entry::Occupied(entry) = map.entry(operation_id.to_string())
    {
        if entry.get().0 == handle {
            entry.remove();
        }
    }
}

/// RAII guard that removes the cancellation token from the registry when
/// the OCR call returns or panics, preventing the map from growing on
/// dropped futures. Removal is identity-guarded by the unique registration
/// `handle`: a guard only clears its own entry, so a finished run never
/// evicts a newer run that reused the same `operation_id`.
struct CancelGuard<'a> {
    operation_id: &'a str,
    handle: u64,
}
impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        deregister_cancel_token(self.operation_id, self.handle);
    }
}

#[derive(Debug, Deserialize)]
struct GeminiResponse {
    candidates: Option<Vec<GeminiCandidate>>,
    /// Present when the *prompt* was rejected before generation started. It is
    /// the only place the reason appears in that case: `candidates` is absent
    /// entirely, so without this field a refusal is indistinguishable from a
    /// document that genuinely contains no text.
    #[serde(rename = "promptFeedback")]
    prompt_feedback: Option<GeminiPromptFeedback>,
    #[serde(rename = "usageMetadata")]
    usage_metadata: Option<GeminiUsage>,
}

#[derive(Debug, Deserialize)]
struct GeminiPromptFeedback {
    #[serde(rename = "blockReason")]
    block_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeminiCandidate {
    content: Option<GeminiContent>,
    /// Why generation stopped. `STOP` is the healthy value; `MAX_TOKENS` means
    /// the text we got is a prefix of the page, and `SAFETY` / `RECITATION`
    /// mean it is not the page at all.
    #[serde(rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeminiContent {
    parts: Option<Vec<GeminiPart>>,
}

#[derive(Debug, Deserialize)]
struct GeminiPart {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeminiUsage {
    #[serde(rename = "totalTokenCount")]
    total_token_count: Option<u32>,
}

/// Text recovered from a response, plus whether it is the whole of what the
/// model meant to send.
#[derive(Debug)]
struct ExtractedText {
    text: String,
    /// The model stopped at its output limit, so `text` is a prefix of the
    /// page rather than the page. Recorded rather than refused: a partial
    /// reading is still worth having, but it must not be stored as if it were
    /// complete.
    truncated: bool,
}

/// Pull the OCR text out of a response, or say why there is none.
///
/// This used to end in `.unwrap_or_default()`, which turned every unmatched
/// response shape — a safety block, a recitation stop, an empty candidate
/// list — into an empty string that was persisted as a document and returned
/// as success. The user was shown a completed OCR containing no text, and
/// nothing anywhere recorded that the provider had refused. Failure has to be
/// spelled differently from "this page was blank".
///
/// It also read only `parts[0]`, so a response the provider split across
/// several parts was silently truncated at the first one.
fn extract_text(response: &GeminiResponse) -> Result<ExtractedText, String> {
    // A blocked prompt has no candidates at all, so check it first: it is the
    // most specific reason available and the only one present in that case.
    if let Some(reason) = response
        .prompt_feedback
        .as_ref()
        .and_then(|f| f.block_reason.as_deref())
    {
        return Err(format!("the provider blocked the request ({reason})"));
    }

    let Some(candidate) = response.candidates.as_ref().and_then(|c| c.first()) else {
        return Err("the provider returned no candidates".into());
    };

    // Every part, not just the first: the provider may split one page's text
    // across several, and taking `parts[0]` drops the rest without a trace.
    let text = candidate
        .content
        .as_ref()
        .and_then(|c| c.parts.as_ref())
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.text.as_deref())
                .collect::<Vec<_>>()
                .concat()
        })
        .unwrap_or_default();

    let finish = candidate.finish_reason.as_deref();

    if text.trim().is_empty() {
        return Err(match finish {
            Some("MAX_TOKENS") => "the model hit its output limit before emitting any text".into(),
            Some(reason) if reason != "STOP" => {
                format!("the provider stopped without returning text ({reason})")
            }
            _ => "the provider returned an empty result".into(),
        });
    }

    Ok(ExtractedText {
        text,
        truncated: finish == Some("MAX_TOKENS"),
    })
}

/// Detect MIME type from file extension.
fn mime_from_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("bmp") => "image/bmp",
        Some("tiff" | "tif") => "image/tiff",
        _ => "application/octet-stream",
    }
}

#[tauri::command]
pub async fn ocr_with_gemini(
    state: State<'_, Arc<AppState>>,
    file_path: String,
    api_key: String,
    model: Option<String>,
    prompt: Option<String>,
    operation_id: Option<String>,
) -> Result<OcrResult, AppError> {
    require_auth_sync(&state)?;

    let path = validate_file_access_path(&file_path, Some(ALLOWED_OCR_EXTENSIONS))
        .map_err(AppError::Validation)?;
    if !path.exists() {
        return Err(AppError::Validation(format!("File not found: {file_path}")));
    }
    run_gemini_ocr(
        &state.db,
        &path,
        file_path,
        &api_key,
        model,
        prompt,
        operation_id,
    )
    .await
}

/// Shared Gemini OCR core. Reads the file, POSTs it to the Generative
/// Language API, parses the response, persists an `OcrDocument` row and
/// returns the result. Used by both `ocr_with_gemini` (API key from form
/// input) and `ocr_drive_file_gemini` (API key resolved from a vault
/// credential).
///
/// When `operation_id` is `Some`, registers a `CancellationToken` so the
/// frontend can call `cancel_ocr_operation` to abort the in-flight
/// reqwest call instead of letting the user pay for tokens on a closed
/// drawer.
async fn run_gemini_ocr(
    pool: &DbPool,
    path: &Path,
    file_path_for_record: String,
    api_key: &str,
    model: Option<String>,
    prompt: Option<String>,
    operation_id: Option<String>,
) -> Result<OcrResult, AppError> {
    let file_size = tokio::fs::metadata(path)
        .await
        .map_err(|e| AppError::Internal(format!("Cannot stat file: {e}")))?
        .len();
    if file_size > MAX_OCR_FILE_BYTES {
        return Err(AppError::Validation(format!(
            "File is too large for OCR ({} MB). Limit is {} MB.",
            file_size / (1024 * 1024),
            MAX_OCR_FILE_BYTES / (1024 * 1024),
        )));
    }

    let file_bytes = tokio::fs::read(path)
        .await
        .map_err(|e| AppError::Internal(format!("Cannot read file: {e}")))?;
    let b64_data = B64.encode(&file_bytes);
    let mime = mime_from_path(path);
    let model_name = model.as_deref().unwrap_or(DEFAULT_GEMINI_MODEL);
    let user_prompt = prompt.as_deref().unwrap_or(OCR_SYSTEM_PROMPT);

    let body = serde_json::json!({
        "contents": [{
            "parts": [
                { "text": user_prompt },
                { "inlineData": { "mimeType": mime, "data": b64_data } }
            ]
        }]
    });

    let start = Instant::now();
    // Send the credential via the `x-goog-api-key` header rather than a `?key=`
    // query param: reqwest's error Display includes the request URL on
    // connect/timeout/request failures, so a key in the URL would leak into
    // AppError::Internal -> toasts, console, and Sentry breadcrumbs.
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
        model_name
    );

    // Register a cancellation token (when an operation_id is supplied) and pair
    // it with an identity-guarded RAII guard so this run's drop only evicts its
    // own registration, never a newer same-id run's live token.
    let (cancel_token, _guard) = match operation_id.as_deref() {
        Some(op_id) => {
            let (handle, token) = register_cancel_token(op_id);
            (
                Some(token),
                Some(CancelGuard {
                    operation_id: op_id,
                    handle,
                }),
            )
        }
        None => (None, None),
    };

    let request_future = SHARED_HTTP
        .post(&url)
        .header("x-goog-api-key", api_key)
        .json(&body)
        .send();
    let resp = match cancel_token.as_ref() {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return Err(AppError::Internal("OCR cancelled".into())),
            r = request_future => r,
        },
        None => request_future.await,
    }
    .map_err(|e| AppError::Internal(format!("Gemini API request failed: {e}")))?;

    let status = resp.status();
    let read_body = resp.text();
    let resp_text = match cancel_token.as_ref() {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return Err(AppError::Internal("OCR cancelled".into())),
            t = read_body => t,
        },
        None => read_body.await,
    }
    .map_err(|e| AppError::Internal(format!("Failed to read Gemini response: {e}")))?;

    if !status.is_success() {
        return Err(AppError::Internal(format!(
            "Gemini API error ({}): {}",
            status, resp_text
        )));
    }

    let duration_ms = start.elapsed().as_millis() as i64;

    let gemini: GeminiResponse = serde_json::from_str(&resp_text)
        .map_err(|e| AppError::Internal(format!("Failed to parse Gemini response: {e}")))?;

    let ExtractedText {
        text: extracted_text,
        truncated,
    } = extract_text(&gemini).map_err(|why| {
        tracing::warn!(model = model_name, reason = %why, "OCR returned no text");
        AppError::Internal(format!("OCR produced no text: {why}"))
    })?;

    // A prefix of the page is worth keeping, but it must not be stored as if
    // it were the page. Nothing else on this record can say so, so it is
    // recorded here and logged.
    let structured_data = truncated.then(|| {
        tracing::warn!(
            model = model_name,
            chars = extracted_text.len(),
            "OCR hit the model's output limit; extracted text is truncated"
        );
        serde_json::json!({ "truncated": true, "reason": "MAX_TOKENS" }).to_string()
    });

    let token_count = gemini.usage_metadata.and_then(|u| u.total_token_count);

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".into());

    let now = Utc::now().to_rfc3339();
    let id = uuid::Uuid::new_v4().to_string();

    let doc = OcrDocument {
        id,
        file_name,
        file_path: Some(file_path_for_record),
        provider: "gemini".into(),
        model: Some(model_name.into()),
        extracted_text,
        structured_data,
        prompt,
        duration_ms,
        token_count,
        created_at: now,
    };

    let saved = repo::insert_document(pool, &doc)?;

    Ok(OcrResult {
        document: saved,
        raw_response: Some(resp_text),
    })
}

/// Drive-integrated Gemini OCR. Takes a drive-relative path and a vault
/// credential ID, resolves the managed drive root + sandbox-validates the
/// path, fetches the credential's decrypted `api_key` field, and runs
/// Gemini OCR pinned to the backend default model (`gemini-3.5-flash`).
///
/// This is the entry point used by the Drive plugin's "Extract text" flow.
#[tauri::command]
pub async fn ocr_drive_file_gemini(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    rel_path: String,
    credential_id: String,
    prompt: Option<String>,
    operation_id: Option<String>,
) -> Result<OcrResult, AppError> {
    require_auth_sync(&state)?;

    // Resolve + sandbox the drive-relative path.
    let root = crate::commands::drive::managed_root(&app)?;
    let abs = crate::commands::drive::resolve_safe(&root, &rel_path)?;
    if !abs.exists() {
        return Err(AppError::NotFound(format!(
            "Drive file not found: {rel_path}"
        )));
    }
    // Extension check — path_safety::ALLOWED_OCR_EXTENSIONS is the source of
    // truth for which file types Gemini OCR accepts.
    let ext = abs
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !ALLOWED_OCR_EXTENSIONS.iter().any(|allowed| *allowed == ext) {
        return Err(AppError::Validation(format!(
            "File type not supported for OCR: .{ext}"
        )));
    }

    // Resolve the Gemini API key from the vault credential.
    let cred = credentials::get_by_id(&state.db, &credential_id)?;
    if cred.service_type != "google_gemini" {
        return Err(AppError::Validation(format!(
            "Credential '{}' is not a Google Gemini credential (service_type='{}')",
            cred.name, cred.service_type
        )));
    }
    let fields = credentials::get_decrypted_fields(&state.db, &cred)?;
    let api_key = fields
        .get("api_key")
        .or_else(|| fields.get("apiKey"))
        .ok_or_else(|| {
            AppError::Validation("Gemini credential is missing an 'api_key' field".into())
        })?
        .clone();

    let abs_display = abs.to_string_lossy().to_string();
    run_gemini_ocr(
        &state.db,
        &abs,
        abs_display,
        &api_key,
        None,
        prompt,
        operation_id,
    )
    .await
}

/// Cancel an in-flight OCR operation by its client-supplied `operation_id`.
/// Idempotent: returns `Ok(false)` if no token is registered (operation
/// already finished, never started, or already cancelled).
#[tauri::command]
pub async fn cancel_ocr_operation(
    state: State<'_, Arc<AppState>>,
    operation_id: String,
) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    let map = OCR_CANCEL_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    // Cancel whatever registration currently owns this operation_id (the most
    // recent run); its handle-guarded drop will clean the entry up.
    if let Some((_handle, token)) = map.get(&operation_id) {
        token.cancel();
        Ok(true)
    } else {
        Ok(false)
    }
}

// ---------------------------------------------------------------------------
// Claude CLI OCR (uses subscription, no API key needed)
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn ocr_with_claude(
    state: State<'_, Arc<AppState>>,
    file_path: String,
    prompt: Option<String>,
) -> Result<OcrResult, AppError> {
    require_auth_sync(&state)?;

    let path = validate_file_access_path(&file_path, Some(ALLOWED_OCR_EXTENSIONS))
        .map_err(AppError::Validation)?;
    if !path.exists() {
        return Err(AppError::Validation(format!("File not found: {file_path}")));
    }
    run_claude_ocr(&state.db, &path, file_path, prompt).await
}

/// Drive-integrated Claude CLI OCR. Resolves the managed-root sandbox and
/// extension allowlist exactly like `ocr_drive_file_gemini`, then runs the
/// shared Claude OCR core. Uses the user's existing Claude subscription
/// (no vault credential lookup; Claude binary discovery happens inside
/// the core).
#[tauri::command]
pub async fn ocr_drive_file_claude(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    rel_path: String,
    prompt: Option<String>,
) -> Result<OcrResult, AppError> {
    require_auth_sync(&state)?;

    let root = crate::commands::drive::managed_root(&app)?;
    let abs = crate::commands::drive::resolve_safe(&root, &rel_path)?;
    if !abs.exists() {
        return Err(AppError::NotFound(format!(
            "Drive file not found: {rel_path}"
        )));
    }
    let ext = abs
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !ALLOWED_OCR_EXTENSIONS.iter().any(|allowed| *allowed == ext) {
        return Err(AppError::Validation(format!(
            "File type not supported for OCR: .{ext}"
        )));
    }

    let abs_display = abs.to_string_lossy().to_string();
    run_claude_ocr(&state.db, &abs, abs_display, prompt).await
}

/// Shared Claude CLI OCR core. Reads the file, base64-encodes it into a
/// stdin-piped prompt, spawns the Claude binary, and persists an
/// `OcrDocument`. Used by both `ocr_with_claude` (legacy form-input flow)
/// and `ocr_drive_file_claude` (drive sandbox flow).
async fn run_claude_ocr(
    pool: &DbPool,
    path: &Path,
    file_path_for_record: String,
    prompt: Option<String>,
) -> Result<OcrResult, AppError> {
    let file_size = std::fs::metadata(path)
        .map_err(|e| AppError::Internal(format!("Cannot stat file: {e}")))?
        .len();
    if file_size > MAX_OCR_FILE_BYTES {
        return Err(AppError::Validation(format!(
            "File is too large for OCR ({} MB). Limit is {} MB.",
            file_size / (1024 * 1024),
            MAX_OCR_FILE_BYTES / (1024 * 1024),
        )));
    }

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".into());

    let user_prompt = prompt
        .clone()
        .unwrap_or_else(|| OCR_SYSTEM_PROMPT.to_string());

    // Read the file and encode as base64 so Claude can process it directly
    let file_bytes =
        std::fs::read(path).map_err(|e| AppError::Internal(format!("Failed to read file: {e}")))?;
    let file_b64 = B64.encode(&file_bytes);

    // Detect MIME type from extension
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tiff" | "tif" => "image/tiff",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    };

    // Build prompt with embedded file content for Claude to process
    let full_prompt = format!(
        "I have a file named '{}' (type: {}) encoded in base64 below. \
         Extract all text from this image/document.\n\n\
         Instructions: {}\n\n\
         Base64 content:\ndata:{};base64,{}\n\n\
         IMPORTANT: Output ONLY the extracted text. No commentary, no markdown code fences, \
         no explanation. Just the raw extracted text.",
        file_name, mime, user_prompt, mime, file_b64
    );

    // Find Claude Code binary
    use crate::engine::provider::CliProvider;
    let candidates = crate::engine::provider::claude::ClaudeProvider.binary_candidates();
    #[cfg(any(feature = "desktop", feature = "test-automation"))]
    let binary = candidates
        .iter()
        .find_map(|name| which::which(name).ok())
        .ok_or_else(|| AppError::Internal("Claude Code CLI not found in PATH".into()))?;
    // Fallback PATH search when the `which` crate isn't linked (default-feature
    // builds). Mirrors which::which's behavior: look for each candidate name
    // in each PATH entry, honoring platform-specific extension suffixes.
    #[cfg(not(any(feature = "desktop", feature = "test-automation")))]
    let binary = {
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let exts: &[&str] = if cfg!(target_os = "windows") {
            &["", ".exe", ".cmd", ".bat"]
        } else {
            &[""]
        };
        candidates
            .iter()
            .find_map(|name| {
                std::env::split_paths(&path_var).find_map(|dir| {
                    for ext in exts {
                        let candidate = dir.join(format!("{name}{ext}"));
                        if candidate.is_file() {
                            return Some(candidate);
                        }
                    }
                    None
                })
            })
            .ok_or_else(|| AppError::Internal("Claude Code CLI not found in PATH".into()))?
    };

    let start = Instant::now();

    // Spawn Claude CLI with prompt piped via stdin to avoid OS argument length limits
    // (base64-encoded images can be very large).
    // On Windows, Claude CLI is a .cmd wrapper — must use cmd /c.
    let output = {
        use tokio::io::AsyncWriteExt;

        #[cfg(target_os = "windows")]
        let mut cmd = {
            let mut cmd = tokio::process::Command::new("cmd");
            cmd.args([
                "/c",
                binary.to_str().unwrap_or("claude"),
                "-p",
                "-",
                "--output-format",
                "text",
            ])
            .creation_flags(0x08000000);
            cmd
        };

        #[cfg(not(target_os = "windows"))]
        let mut cmd = {
            let mut cmd = tokio::process::Command::new(&binary);
            cmd.args(["-p", "-", "--output-format", "text"]);
            cmd
        };

        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // Subscription billing only: an ANTHROPIC_API_KEY in the app's own
        // environment must never reach this CLI child (same strip as every
        // other Claude spawn; 8720a99152 found this site without it).
        crate::engine::cli_process::force_subscription_auth(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| AppError::ProcessSpawn(format!("Failed to spawn Claude Code: {e}")))?;

        // Write prompt to stdin then close it
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(full_prompt.as_bytes())
                .await
                .map_err(|e| AppError::Internal(format!("Failed to write to Claude stdin: {e}")))?;
            drop(stdin); // Close stdin so Claude starts processing
        }

        within_deadline(CLAUDE_OCR_DEADLINE, child.wait_with_output())
            .await?
            .map_err(|e| AppError::Internal(format!("Failed to read Claude output: {e}")))?
    };

    let duration_ms = start.elapsed().as_millis() as i64;

    let extracted_text = if output.status.success() {
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::Internal(format!("Claude Code failed: {stderr}")));
    };

    // Exiting 0 with nothing on stdout is a failure wearing a success's exit
    // code, and storing it would put an empty document in the user's OCR
    // history with no record that anything went wrong. Same rule as the
    // Gemini path above: an empty extraction is never a result.
    if extracted_text.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(AppError::Internal(if detail.is_empty() {
            "OCR produced no text: Claude Code exited successfully but wrote nothing".into()
        } else {
            format!("OCR produced no text: Claude Code wrote only: {detail}")
        }));
    }

    let now = Utc::now().to_rfc3339();
    let id = uuid::Uuid::new_v4().to_string();

    let doc = OcrDocument {
        id,
        file_name,
        file_path: Some(file_path_for_record),
        provider: "claude".into(),
        model: Some("claude-code-cli".into()),
        extracted_text,
        structured_data: None,
        prompt,
        duration_ms,
        token_count: None,
        created_at: now,
    };

    let saved = repo::insert_document(pool, &doc)?;

    Ok(OcrResult {
        document: saved,
        raw_response: None,
    })
}

// ---------------------------------------------------------------------------
// CRUD
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The renderer's IPC timeout for `ocrDriveFileClaude` (src/api/drive/fs.ts).
    const RENDERER_OCR_TIMEOUT_MS: u64 = 300_000;

    #[test]
    fn claude_ocr_deadline_expires_before_the_renderer_gives_up() {
        assert!(CLAUDE_OCR_DEADLINE.as_millis() < u128::from(RENDERER_OCR_TIMEOUT_MS));
    }

    #[tokio::test]
    async fn a_run_past_its_deadline_is_an_error_not_a_wait() {
        let err = within_deadline(
            std::time::Duration::from_millis(20),
            std::future::pending::<()>(),
        )
        .await
        .expect_err("a pending run must hit the deadline");
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    fn parse(json: &str) -> Result<ExtractedText, String> {
        extract_text(&serde_json::from_str::<GeminiResponse>(json).expect("fixture parses"))
    }

    #[test]
    fn healthy_response_yields_its_text() {
        let got = parse(
            r#"{"candidates":[{"content":{"parts":[{"text":"Invoice 41"}]},
                "finishReason":"STOP"}]}"#,
        )
        .expect("should extract");
        assert_eq!(got.text, "Invoice 41");
        assert!(!got.truncated);
    }

    /// The provider may split one page across several parts. Reading only
    /// `parts[0]` dropped the rest with no error and no log line.
    #[test]
    fn every_part_is_concatenated() {
        let got = parse(
            r#"{"candidates":[{"content":{"parts":[
                {"text":"page one "},{"text":"and "},{"text":"page two"}]},
                "finishReason":"STOP"}]}"#,
        )
        .expect("should extract");
        assert_eq!(got.text, "page one and page two");
    }

    /// The bug this module was carrying: a refusal has no candidates at all,
    /// and the reason lives only in `promptFeedback`.
    #[test]
    fn blocked_prompt_is_an_error_naming_the_reason() {
        let err = parse(r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#)
            .expect_err("a block is not a result");
        assert!(err.contains("blocked"), "{err}");
        assert!(err.contains("SAFETY"), "{err}");
    }

    #[test]
    fn safety_stop_after_generation_is_an_error_naming_the_reason() {
        let err = parse(r#"{"candidates":[{"finishReason":"SAFETY"}]}"#)
            .expect_err("a refusal is not a result");
        assert!(err.contains("SAFETY"), "{err}");
    }

    #[test]
    fn no_candidates_is_an_error_not_an_empty_string() {
        assert!(parse(r#"{}"#).is_err());
        assert!(parse(r#"{"candidates":[]}"#).is_err());
    }

    /// Whitespace-only is the same failure as empty; it must not persist as a
    /// document that looks like a blank page.
    #[test]
    fn whitespace_only_text_is_an_error() {
        assert!(parse(
            r#"{"candidates":[{"content":{"parts":[{"text":"   \n  "}]},
                "finishReason":"STOP"}]}"#
        )
        .is_err());
    }

    /// A prefix of the page is kept, but flagged - storing it as complete is
    /// the same defect one layer down.
    #[test]
    fn output_limit_with_text_is_kept_but_marked_truncated() {
        let got = parse(
            r#"{"candidates":[{"content":{"parts":[{"text":"first half"}]},
                "finishReason":"MAX_TOKENS"}]}"#,
        )
        .expect("partial text is still worth keeping");
        assert_eq!(got.text, "first half");
        assert!(got.truncated);
    }

    #[test]
    fn output_limit_with_no_text_is_an_error() {
        let err = parse(r#"{"candidates":[{"finishReason":"MAX_TOKENS"}]}"#)
            .expect_err("no text is no result");
        assert!(err.contains("output limit"), "{err}");
    }
}
