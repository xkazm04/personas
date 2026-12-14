use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State as AxumState},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use tokio::sync::watch;

use rusqlite::params;

use crate::db::models::webhook_log::CreateWebhookRequestLogInput;
use crate::db::models::CreatePersonaEventInput;
use crate::db::models::PersonaEvent;
use crate::db::repos::communication::events as event_repo;
use crate::db::repos::resources::triggers as trigger_repo;
use crate::db::repos::resources::webhook_log as webhook_log_repo;
use crate::db::DbPool;
use crate::engine::rate_limiter::{RateLimiter, WEBHOOK_TRIGGER_WINDOW};
use crate::engine::tier::TierConfig;
use crate::error::AppError;

type HmacSha256 = Hmac<Sha256>;

/// Which route table :9420 is actually serving, published for observers.
///
/// Deferred-fix #39 recorded that the port serves one of two route tables
/// (34 routes with the management API + pairing, or 3 webhook-only routes)
/// and that "nothing logs which one you got" — the only observable
/// difference was `/api/personas` answering 404 instead of 401. That made
/// the KP bridge (`/api/kp/*`) and device pairing (`/pair/*`) silently
/// unreachable on a degraded boot. The flag is set once, immediately before
/// `axum::serve`, and reported by `/health` so a caller can tell the two
/// tables apart without guessing from a 404.
static MANAGEMENT_ROUTES_LIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// True when :9420 is serving the full table (management API + pairing).
pub fn management_routes_live() -> bool {
    MANAGEMENT_ROUTES_LIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Shared state for the webhook HTTP server.
#[derive(Clone)]
pub struct WebhookState {
    pub pool: DbPool,
    pub rate_limiter: Arc<RateLimiter>,
    pub tier_config: Arc<std::sync::Mutex<TierConfig>>,
}

/// Port for the webhook + management HTTP server. Defaults to 9420; override
/// with `PERSONAS_WEBHOOK_PORT` so a second app instance on the same device
/// (parallel-CLI testing / multi-driver, ADR 2026-05-26) can bind a distinct
/// port instead of colliding on 9420.
pub fn webhook_port() -> u16 {
    std::env::var("PERSONAS_WEBHOOK_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(9420)
}

/// Start the webhook HTTP server on [`webhook_port`] (default 9420).
///
/// Returns a shutdown sender -- drop it (or send) to stop the server.
pub async fn start_webhook_server(
    pool: DbPool,
    rate_limiter: Arc<RateLimiter>,
    tier_config: Arc<std::sync::Mutex<TierConfig>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = WebhookState {
        pool,
        rate_limiter,
        tier_config,
    };

    // 1 MB body limit to prevent OOM DoS via oversized payloads
    const MAX_BODY_BYTES: usize = 1024 * 1024;

    let app = Router::new()
        .route("/webhook/{trigger_id}", post(handle_webhook))
        .route("/webhook/{trigger_id}", get(webhook_info))
        .route("/health", get(health))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(Arc::new(state));
    #[cfg(feature = "p2p")]
    let app = app.merge(super::share_link::share_link_router());

    let addr = SocketAddr::from(([127, 0, 0, 1], webhook_port()));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    unset_listener_inheritance(&listener);
    MANAGEMENT_ROUTES_LIVE.store(false, std::sync::atomic::Ordering::Relaxed);
    tracing::warn!(
        management = false,
        "Webhook server listening on http://{} — WEBHOOK-ONLY route table:          /api/* (management API, KP bridge) and /pair/* are NOT served on this boot",
        addr
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.changed().await;
            tracing::info!("Webhook server shutting down");
        })
        .await?;

    Ok(())
}

/// Start the webhook HTTP server with management API routes on port 9420.
///
/// The management API adds /api/* routes for persona execution, lab operations,
/// and version management — used by the Personas MCP server for Claude Desktop.
pub async fn start_webhook_server_with_management(
    pool: DbPool,
    rate_limiter: Arc<RateLimiter>,
    tier_config: Arc<std::sync::Mutex<TierConfig>>,
    app_handle: tauri::AppHandle,
    process_registry: Arc<crate::ActiveProcessRegistry>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Warm the paired-origin CORS allowlist from persisted keys so approvals
    // survive restarts (Direction 1).
    super::management_api::load_paired_origins(&pool);
    // The pairing router lives in `personas-engine`, below the crate that owns
    // the CORS allowlist. Hand it the notifier rather than move the static, so
    // a headless auto-approval (§13) updates the same allowlist a human
    // approval does.
    personas_engine::pairing::set_paired_origin_hook(super::management_api::add_paired_origin);

    let webhook_state = WebhookState {
        pool: pool.clone(),
        rate_limiter: rate_limiter.clone(),
        tier_config,
    };
    let pool_for_pairing = pool.clone();

    let mgmt_state = super::management_api::ManagementState {
        pool,
        app: app_handle.clone(),
        process_registry,
        // Share the webhook server's limiter so per-key management-API limits
        // and webhook-trigger limits draw from one instance.
        rate_limiter,
    };

    const MAX_BODY_BYTES: usize = 1024 * 1024;

    let app = Router::new()
        .route("/webhook/{trigger_id}", post(handle_webhook))
        .route("/webhook/{trigger_id}", get(webhook_info))
        .route("/health", get(health))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(Arc::new(webhook_state))
        .merge(super::management_api::management_router(mgmt_state))
        // Pairing entry points (/pair/request, /pair/claim) — permissive CORS,
        // no api-key middleware; the nonce + user approval are the gate (Dir 1).
        .merge(super::pairing::pairing_router(app_handle, pool_for_pairing));
    #[cfg(feature = "p2p")]
    let app = app.merge(super::share_link::share_link_router());

    let addr = SocketAddr::from(([127, 0, 0, 1], webhook_port()));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    unset_listener_inheritance(&listener);
    MANAGEMENT_ROUTES_LIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    tracing::info!(
        management = true,
        "Webhook server listening on http://{} — full route table          (webhook + management API incl. /api/kp/*, + /pair/*)",
        addr
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            // Wait until the shutdown signal is sent
            let _ = shutdown_rx.changed().await;
            tracing::info!("Webhook server shutting down");
        })
        .await?;

    Ok(())
}

/// Health check endpoint.
async fn health() -> impl IntoResponse {
    // `management` names the route table this boot actually bound (see
    // MANAGEMENT_ROUTES_LIVE). `/api/kp/*` and `/pair/*` exist only when it
    // is true; a caller that needs them probes here instead of inferring a
    // missing route from a 404.
    // `headlessBridge` names the test mode (`PERSONAS_HEADLESS_BRIDGE=1`,
    // docs/architecture/cloud-integration-bridge.md §13). An unattended driver
    // VERIFIES the mode here instead of inferring it from a pairing that
    // happened to auto-approve — the difference between "the mode is on" and
    // "a human happened to click fast" must never be a guess.
    Json(health_body(chrono::Utc::now().timestamp_millis()))
}

/// The `/health` body. `timestamp` (epoch ms) is the web dashboard's
/// `HealthResponse.timestamp`. This route is unauthenticated, so it carries no
/// activity counts: the web's `workers` and `hasSubscription` are served by
/// the authenticated `GET /api/status`, not here.
fn health_body(timestamp_ms: i64) -> serde_json::Value {
    serde_json::json!({
        "status": "ok",
        "service": "personas-webhook",
        "management": management_routes_live(),
        "headlessBridge": personas_engine::headless::enabled(),
        "timestamp": timestamp_ms,
    })
}

/// GET /webhook/{trigger_id} -- confirms the webhook endpoint exists and
/// documents active window behavior without leaking internal metadata.
async fn webhook_info(
    AxumState(state): AxumState<Arc<WebhookState>>,
    Path(trigger_id): Path<String>,
) -> impl IntoResponse {
    match trigger_repo::get_by_id(&state.pool, &trigger_id) {
        Ok(trigger) => {
            if trigger.trigger_type != "webhook" {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({ "error": "Not found" })),
                );
            }

            // Build active window info for callers
            let active_window_info = match trigger.parse_active_window() {
                Some(aw) if aw.enabled && !aw.days.is_empty() => {
                    let utc_now = chrono::Utc::now();
                    let is_active = aw.is_active_at(utc_now);
                    let retry_after = if is_active {
                        None
                    } else {
                        aw.seconds_until_next_open(utc_now)
                    };
                    serde_json::json!({
                        "has_active_window": true,
                        "currently_active": is_active,
                        "retry_after_seconds": retry_after,
                        "note": "Webhooks received outside the active window are rejected with HTTP 422 and a Retry-After header."
                    })
                }
                _ => serde_json::json!({
                    "has_active_window": false,
                    "currently_active": true,
                }),
            };

            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "trigger_id": trigger.id,
                    "trigger_type": "webhook",
                    "accepts": "POST",
                    "active_window": active_window_info,
                })),
            )
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Not found" })),
        ),
    }
}

#[derive(Serialize)]
struct WebhookResponse {
    accepted: bool,
    event_id: Option<String>,
    error: Option<String>,
}

/// Serialize request headers to a JSON string for logging. The request log is
/// plaintext, so credential-bearing values (`x-gitlab-token`, `authorization`,
/// signatures, cookies) are redacted; names are kept.
fn serialize_headers(headers: &HeaderMap) -> String {
    personas_engine::webhook_ingest::headers_for_log(
        headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.to_str().ok())),
    )
}

/// POST /webhook/{trigger_id} -- receive webhook payload, validate HMAC, publish event.
async fn handle_webhook(
    AxumState(state): AxumState<Arc<WebhookState>>,
    Path(trigger_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let headers_json = serialize_headers(&headers);
    let body_str = String::from_utf8_lossy(&body).to_string();
    // The event payload itself is encrypted at rest (see mark_triggered_and_publish
    // below via crypto::encrypt_for_db). Don't undermine that by also writing the
    // identical raw body into webhook_request_logs in plaintext — inbound webhooks
    // routinely carry secrets/PII (GitHub payloads, third-party tokens). Redact the
    // logged body to headers + status only; the durable, encrypted copy lives on the
    // persona_event row.
    let body_for_log = if body_str.is_empty() {
        None
    } else {
        Some("[redacted: see encrypted persona_event payload]".to_string())
    };

    let (status, extra_headers, response) =
        process_webhook(&state, &trigger_id, &headers, &body).await;

    // Log the request regardless of outcome
    let log_input = CreateWebhookRequestLogInput {
        trigger_id: trigger_id.clone(),
        method: "POST".into(),
        headers: Some(headers_json),
        body: body_for_log,
        status_code: status.as_u16() as i32,
        response_body: serde_json::to_string(&response).ok(),
        event_id: response.event_id.clone(),
        error_message: response.error.clone(),
    };
    if let Err(e) = webhook_log_repo::create(&state.pool, log_input) {
        tracing::warn!("Failed to log webhook request: {}", e);
    }

    (status, extra_headers, Json(response))
}

/// No extra response headers.
fn no_headers() -> HeaderMap {
    HeaderMap::new()
}

/// Max failed-authentication responses per trigger per window before the
/// sender is answered 429 instead of 401. Separate from the authenticated
/// bucket so unsigned floods can never consume a real delivery's allowance.
const WEBHOOK_AUTH_FAIL_MAX: usize = 30;

/// Response for a request that failed HMAC verification. Counts the failure
/// in a per-trigger "failed auth" bucket (never consulted before HMAC, so a
/// signed delivery is unaffected) and degrades 401 to 429 once it is spent.
fn auth_failure_response(
    state: &WebhookState,
    trigger_id: &str,
    message: &str,
) -> (StatusCode, HeaderMap, WebhookResponse) {
    let key = format!("webhook-auth-fail:{}", trigger_id);
    let (status, error) =
        match state
            .rate_limiter
            .check(&key, WEBHOOK_AUTH_FAIL_MAX, WEBHOOK_TRIGGER_WINDOW)
        {
            Ok(()) => (StatusCode::UNAUTHORIZED, message.to_string()),
            Err(retry_after) => (
                StatusCode::TOO_MANY_REQUESTS,
                format!("Too many failed authentications. Retry after {retry_after}s"),
            ),
        };
    (
        status,
        no_headers(),
        WebhookResponse {
            accepted: false,
            event_id: None,
            error: Some(error),
        },
    )
}

/// Core webhook processing logic, separated for clean logging.
async fn process_webhook(
    state: &WebhookState,
    trigger_id: &str,
    headers: &HeaderMap,
    body: &Bytes,
) -> (StatusCode, HeaderMap, WebhookResponse) {
    // 1. Look up the trigger
    let trigger = match trigger_repo::get_by_id(&state.pool, trigger_id) {
        Ok(t) => t,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                no_headers(),
                WebhookResponse {
                    accepted: false,
                    event_id: None,
                    error: Some("Trigger not found".into()),
                },
            );
        }
    };

    // 2. Verify it's a webhook trigger and enabled
    if trigger.trigger_type != "webhook" {
        return (
            StatusCode::BAD_REQUEST,
            no_headers(),
            WebhookResponse {
                accepted: false,
                event_id: None,
                error: Some("Not a webhook trigger".into()),
            },
        );
    }

    if !trigger.enabled {
        return (
            StatusCode::FORBIDDEN,
            no_headers(),
            WebhookResponse {
                accepted: false,
                event_id: None,
                error: Some("Trigger is disabled".into()),
            },
        );
    }

    // 3. Parse config once -- typed access replaces manual JSON extraction
    let cfg = trigger.parse_config();
    let (webhook_secret, cfg_event_type) = match &cfg {
        crate::db::models::TriggerConfig::Webhook {
            webhook_secret,
            event_type,
            ..
        } => (webhook_secret.clone(), event_type.clone()),
        _ => (None, None),
    };

    // HMAC validation is mandatory. Webhook triggers must have a non-empty
    // secret (enforced at creation time). Reject unsigned or secretless requests.
    match webhook_secret {
        Some(ref secret) if !secret.is_empty() => {
            let signature = headers
                .get("x-hub-signature-256") // GitHub
                .or_else(|| headers.get("x-signature-256")) // Generic
                .or_else(|| headers.get("x-webhook-signature")) // Custom
                .and_then(|v| v.to_str().ok());

            match signature {
                Some(sig) => {
                    if !verify_hmac_sha256(secret, body, sig) {
                        return auth_failure_response(state, trigger_id, "Invalid HMAC signature");
                    }
                }
                None => {
                    return auth_failure_response(
                        state,
                        trigger_id,
                        "Missing signature header (x-hub-signature-256, x-signature-256, or x-webhook-signature)",
                    );
                }
            }
        }
        _ => {
            // No secret configured or empty -- reject as misconfigured.
            tracing::warn!(
                trigger_id = %trigger_id,
                "Webhook trigger has no HMAC secret configured -- rejecting request",
            );
            return (
                StatusCode::FORBIDDEN,
                no_headers(),
                WebhookResponse {
                    accepted: false,
                    event_id: None,
                    error: Some("Webhook trigger has no HMAC secret configured".into()),
                },
            );
        }
    }

    // 2a. Author gate. The signature names the relay (GitHub, GitLab, ...),
    // not the person who caused the event: on a public repo any stranger's
    // comment or push is a validly signed delivery. Decide on the author the
    // relay itself authenticates before anything is woken; denied events are
    // recorded (the request log row) and not run, and answered 202 so the
    // relay does not retry them.
    let payload_json = serde_json::from_slice::<serde_json::Value>(body).ok();
    let author = match decide_author(trigger.config.as_deref(), payload_json.as_ref()) {
        AuthorDecision::NoAuthor => None,
        AuthorDecision::Allowed(login) => Some(login),
        AuthorDecision::Denied(login) => {
            tracing::info!(
                trigger_id = %trigger_id,
                author = %login,
                "Webhook author not allowed for this trigger; recorded, not woken",
            );
            return (
                StatusCode::ACCEPTED,
                no_headers(),
                WebhookResponse {
                    accepted: false,
                    event_id: None,
                    error: Some(format!(
                        "Author '{login}' is not allowed to wake this trigger (change 'Who can wake it' in the trigger's settings)"
                    )),
                },
            );
        }
    };

    // 2b. Rate limit: max webhook calls per trigger per minute (tier-aware).
    // Runs AFTER the HMAC check on purpose: the trigger id is the URL path, so
    // anyone who knows it could otherwise burn the bucket with unsigned POSTs
    // and starve the real sender. Unsigned traffic has its own bucket
    // (`auth_failure_response`).
    let webhook_trigger_max = state
        .tier_config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .webhook_trigger_max;
    // Per-author bucket first: with a relay, every stranger's event is the
    // real sender's delivery, so the endpoint bucket alone lets one author
    // starve the rest. The endpoint bucket below stays as the ceiling.
    if let Some(ref login) = author {
        let author_max = webhook_trigger_max.div_ceil(2).max(1);
        let author_key = format!("webhook-author:{}:{}", trigger_id, login);
        if let Err(retry_after) =
            state
                .rate_limiter
                .check(&author_key, author_max, WEBHOOK_TRIGGER_WINDOW)
        {
            tracing::warn!(
                trigger_id = %trigger_id,
                author = %login,
                retry_after = retry_after,
                "Webhook rate limited per author",
            );
            return (
                StatusCode::TOO_MANY_REQUESTS,
                no_headers(),
                WebhookResponse {
                    accepted: false,
                    event_id: None,
                    error: Some(format!(
                        "Rate limited: max {author_max} webhook calls/minute per author. Retry after {retry_after}s"
                    )),
                },
            );
        }
    }
    let rate_key = format!("webhook:{}", trigger_id);
    if let Err(retry_after) =
        state
            .rate_limiter
            .check(&rate_key, webhook_trigger_max, WEBHOOK_TRIGGER_WINDOW)
    {
        tracing::warn!(
            trigger_id = %trigger_id,
            retry_after = retry_after,
            "Webhook rate limited",
        );
        return (
            StatusCode::TOO_MANY_REQUESTS,
            no_headers(),
            WebhookResponse {
                accepted: false,
                event_id: None,
                error: Some(format!(
                    "Rate limited: max {} webhook calls/minute per trigger. Retry after {}s",
                    webhook_trigger_max, retry_after
                )),
            },
        );
    }

    // 3b. Active window gate — return 422 so webhook senders know to retry
    let utc_now = chrono::Utc::now();
    if !trigger.is_within_active_window(utc_now) {
        let retry_after_secs = trigger
            .parse_active_window()
            .and_then(|aw| aw.seconds_until_next_open(utc_now));

        let mut resp_headers = HeaderMap::new();
        if let Some(secs) = retry_after_secs {
            if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
                resp_headers.insert("retry-after", val);
            }
        }

        let msg = match retry_after_secs {
            Some(secs) => format!(
                "Trigger is outside its active hours window. Retry after {}s",
                secs
            ),
            None => "Trigger is outside its active hours window".into(),
        };

        tracing::debug!(
            trigger_id = %trigger_id,
            retry_after = ?retry_after_secs,
            "Webhook received outside active window, rejecting with 422",
        );
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            resp_headers,
            WebhookResponse {
                accepted: false,
                event_id: None,
                error: Some(msg),
            },
        );
    }

    // 4. Parse body as JSON payload (or use raw string)
    let payload = match payload_json {
        Some(v) => Some(serde_json::to_string(&v).unwrap_or_default()),
        None => {
            // Not JSON -- wrap as raw text
            let text = String::from_utf8_lossy(body);
            if text.is_empty() {
                None
            } else {
                Some(serde_json::json!({ "raw": text.to_string() }).to_string())
            }
        }
    };

    // 5. Extract event_type from typed config or default
    let event_type = cfg_event_type.unwrap_or_else(|| "webhook_received".to_string());

    // 6+7. Publish the event (durable record) and best-effort mark the trigger
    //       as fired in a single SQLite transaction. The event insert always
    //       happens; a concurrent trigger-version conflict no longer drops it.
    let input = CreatePersonaEventInput {
        event_type,
        source_type: "webhook".into(),
        source_id: Some(trigger_id.to_string()),
        target_persona_id: Some(trigger.persona_id.clone()),
        project_id: None,
        payload,
        use_case_id: trigger.use_case_id.clone(),
    };
    match mark_triggered_and_publish(&state.pool, trigger_id, trigger.trigger_version, input) {
        Ok(event) => {
            tracing::info!(
                trigger_id = %trigger_id,
                persona_id = %trigger.persona_id,
                event_id = %event.id,
                "Webhook received and event published",
            );

            (
                StatusCode::OK,
                no_headers(),
                WebhookResponse {
                    accepted: true,
                    event_id: Some(event.id),
                    error: None,
                },
            )
        }
        Err(AppError::Validation(msg)) => {
            tracing::warn!(trigger_id = %trigger_id, "Webhook rejected by event validation: {}", msg);
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                no_headers(),
                WebhookResponse {
                    accepted: false,
                    event_id: None,
                    error: Some(msg),
                },
            )
        }
        Err(e) => {
            tracing::error!(trigger_id = %trigger_id, "Failed to process webhook: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                no_headers(),
                WebhookResponse {
                    accepted: false,
                    event_id: None,
                    error: Some("Failed to process webhook".into()),
                },
            )
        }
    }
}

/// Who may wake a webhook trigger, decided on the event's author.
#[derive(Debug, PartialEq, Eq)]
enum AuthorDecision {
    /// The payload names no outside author (a service reporting its own
    /// event): the signature check is the whole gate.
    NoAuthor,
    /// Allowed author, lowercased (the per-author rate-limit key).
    Allowed(String),
    /// Author outside the gate: record, do not wake.
    Denied(String),
}

/// The author the relay authenticates, and the account that owns the source.
///
/// GitHub / Gitea / Forgejo: `sender.login`, owner `repository.owner.login`.
/// GitLab: `user_username` (or `user.username`), owner the first segment of
/// `project.path_with_namespace`.
fn delivery_author(payload: &serde_json::Value) -> Option<(String, Option<String>)> {
    let str_at = |ptr: &str| {
        payload
            .pointer(ptr)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(login) = str_at("/sender/login") {
        return Some((login, str_at("/repository/owner/login")));
    }
    let gitlab_user = str_at("/user_username").or_else(|| str_at("/user/username"))?;
    let owner = str_at("/project/path_with_namespace")
        .and_then(|p| p.split('/').next().map(str::to_string));
    Some((gitlab_user, owner))
}

/// Decide whether this delivery's author may wake the trigger.
///
/// `allowed_authors` in the trigger config (a JSON array of logins, or a
/// comma-separated string; `"*"` admits anyone) is the allowlist. Without it
/// the default is the owner check: only the account that owns the repository
/// or project (the connected account's own identity) wakes the agent.
fn decide_author(config: Option<&str>, payload: Option<&serde_json::Value>) -> AuthorDecision {
    let Some((author, owner)) = payload.and_then(delivery_author) else {
        return AuthorDecision::NoAuthor;
    };
    let author = author.to_lowercase();
    let allowlist: Option<Vec<String>> = config
        .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok())
        .and_then(|cfg| match cfg.get("allowed_authors") {
            Some(serde_json::Value::Array(items)) => Some(
                items
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect(),
            ),
            Some(serde_json::Value::String(s)) => Some(
                s.split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect(),
            ),
            _ => None,
        });
    let allowed = match allowlist {
        Some(list) => list.iter().any(|a| a == "*" || *a == author),
        None => owner.is_some_and(|o| o.to_lowercase() == author),
    };
    if allowed {
        AuthorDecision::Allowed(author)
    } else {
        AuthorDecision::Denied(author)
    }
}

/// Verify HMAC-SHA256 signature.
///
/// Supports both `sha256=<hex>` format (GitHub-style) and plain hex.
///
/// Exposed `pub(crate)` so the smee relay can reuse this constant-time
/// verifier instead of duplicating crypto (see `engine::smee_relay`).
pub(crate) fn verify_hmac_sha256(secret: &str, body: &[u8], signature: &str) -> bool {
    // Strip "sha256=" prefix if present
    let hex_sig = signature.strip_prefix("sha256=").unwrap_or(signature);

    // Use a dummy 32-byte value when hex decode fails so that both valid-hex
    // and invalid-hex signatures follow the same constant-time comparison path,
    // preventing timing side-channels that leak whether the hex was valid.
    let dummy = [0u8; 32];
    let (expected_bytes, hex_valid) = match hex::decode(hex_sig) {
        Ok(b) => (b, true),
        Err(_) => (dummy.to_vec(), false),
    };

    let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
        Ok(m) => m,
        Err(_) => return false,
    };

    mac.update(body);
    // Always run the constant-time comparison, then AND with hex_valid
    // so invalid hex is still rejected without leaking timing information.
    mac.verify_slice(&expected_bytes).is_ok() && hex_valid
}

/// Publish a webhook's `persona_event` and best-effort mark its trigger as
/// fired, in a single SQLite transaction.
///
/// The event insert is the durable record of an externally-received webhook
/// and is committed unconditionally — a genuine DB error on the insert still
/// aborts and surfaces (so the delivery can be retried / dead-lettered).
///
/// The trigger bookkeeping (`last_triggered_at` / `trigger_version` bump) keeps
/// its optimistic-concurrency guard to avoid racing the scheduler, but a 0-row
/// CAS result is treated as success-after-publish (logged, not an error): a
/// concurrent burst delivery or scheduler tick already advanced the version, so
/// we keep the published event instead of discarding it over a metadata race.
fn mark_triggered_and_publish(
    pool: &DbPool,
    trigger_id: &str,
    expected_version: i32,
    input: CreatePersonaEventInput,
) -> Result<PersonaEvent, AppError> {
    let now = chrono::Utc::now().to_rfc3339();

    let mut conn = pool.get()?;
    let tx = conn.transaction().map_err(AppError::Database)?;

    // Publish the event FIRST. The persona_event row is the durable "we
    // received this external webhook" record and must always be persisted.
    // A genuine DB error here aborts the transaction and surfaces as an
    // error (HTTP 500 / DLQ) so the delivery is retried rather than lost.
    // The shared insert validates the type strings and the 64 KB payload cap
    // (so /webhook and the smee path agree) before anything is written.
    let event_id = event_repo::publish_in(&tx, &input)?;

    // Best-effort trigger bookkeeping. The optimistic-concurrency (CAS) guard
    // still prevents this webhook from advancing trigger metadata that a
    // concurrent scheduler tick (or a sibling burst webhook) already advanced.
    // But a 0-row result is NOT an error: it just means someone else already
    // bumped trigger_version, so we skip the metadata bump and keep the
    // already-inserted event. We must never discard a legitimately-received
    // external event over a benign metadata race.
    let trigger_rows = tx
        .execute(
            "UPDATE persona_triggers
         SET last_triggered_at = ?1, next_trigger_at = NULL, updated_at = ?1,
             trigger_version = trigger_version + 1
         WHERE id = ?2 AND trigger_version = ?3",
            params![now, trigger_id, expected_version],
        )
        .map_err(AppError::Database)?;

    if trigger_rows == 0 {
        tracing::warn!(
            trigger_id = %trigger_id,
            expected_version = expected_version,
            "Trigger version conflict during webhook bookkeeping — a concurrent \
             update already advanced the trigger; event published, skipping \
             best-effort metadata bump",
        );
    }

    tx.commit().map_err(AppError::Database)?;

    event_repo::get_by_id(pool, &event_id)
}

/// Windows: clear HANDLE_FLAG_INHERIT on the listener socket. Sockets are
/// inheritable by default, the app spawns many children (claude sessions,
/// shell helpers), and a child that outlives a killed desktop keeps the
/// LISTEN handle alive — a ghost :9420/:9421 owned by a dead PID that no
/// restart can bind past (bench nights 2026-08-25, twice, two ports). A
/// listener no child can inherit dies with this process, always.
fn unset_listener_inheritance(listener: &tokio::net::TcpListener) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Foundation::{
            SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT,
        };
        let raw = listener.as_raw_socket();
        // SAFETY: the raw socket is a valid handle for the lifetime of
        // `listener`, and clearing the inherit flag does not invalidate it.
        let _ = unsafe {
            SetHandleInformation(HANDLE(raw as _), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))
        };
    }
    #[cfg(not(windows))]
    {
        let _ = listener;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_adds_only_a_timestamp_and_no_activity_counts() {
        let body = health_body(1_767_323_045_000);
        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "headlessBridge",
                "management",
                "service",
                "status",
                "timestamp"
            ]
        );
        assert_eq!(body["status"], "ok");
        assert_eq!(body["service"], "personas-webhook");
        assert_eq!(body["timestamp"], 1_767_323_045_000_i64);
    }

    /// The 1 MB body limit admits payloads the bus refuses (64 KB cap). A
    /// signed 70 KB delivery must be rejected as a validation error, not stored.
    #[tokio::test]
    async fn signed_delivery_over_the_bus_payload_cap_is_rejected() {
        let (state, id) = rate_limited_state(10);
        let body = Bytes::from(format!(r#"{{"blob":"{}"}}"#, "a".repeat(70 * 1024)));
        let mut mac = HmacSha256::new_from_slice(b"s3cret").unwrap();
        mac.update(&body);
        let sig = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", HeaderValue::from_str(&sig).unwrap());
        let (status, _, resp) = process_webhook(&state, &id, &headers, &body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", resp.error);
        assert!(!resp.accepted);
        let conn = crate::db::PoolExt::conn(&state.pool, "test:webhook-cap").unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) AS n FROM persona_events", [], |r| {
                r.get("n")
            })
            .unwrap();
        assert_eq!(n, 0, "an oversized delivery must not reach the bus");
    }

    fn rate_limited_state(max: usize) -> (WebhookState, String) {
        use crate::db::models::CreateTriggerInput;
        let pool = crate::db::init_test_db().unwrap();
        let persona_id = crate::db::repos::core::personas::create(
            &pool,
            crate::db::models::CreatePersonaInput {
                name: "wh".into(),
                system_prompt: "prompt".into(),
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
                design_context: None,
                notification_channels: None,
                lifecycle: None,
            },
        )
        .unwrap()
        .id;
        let trigger = trigger_repo::create(
            &pool,
            CreateTriggerInput {
                persona_id,
                trigger_type: "webhook".into(),
                config: Some(r#"{"webhook_secret":"s3cret","event_type":"x"}"#.into()),
                enabled: Some(true),
                use_case_id: None,
            },
        )
        .unwrap();
        let mut tier = TierConfig::free();
        tier.webhook_trigger_max = max;
        (
            WebhookState {
                pool,
                rate_limiter: Arc::new(RateLimiter::new()),
                tier_config: Arc::new(std::sync::Mutex::new(tier)),
            },
            trigger.id,
        )
    }

    /// Unsigned POSTs to a known trigger id must not spend the allowance of
    /// signed deliveries (rate limit used to run before HMAC).
    #[tokio::test]
    async fn unsigned_flood_does_not_starve_signed_delivery() {
        let (state, id) = rate_limited_state(3);
        let body = Bytes::from_static(b"{}");
        for _ in 0..10 {
            let (status, _, _) = process_webhook(&state, &id, &HeaderMap::new(), &body).await;
            assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let mut mac = HmacSha256::new_from_slice(b"s3cret").unwrap();
        mac.update(&body);
        let sig = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", HeaderValue::from_str(&sig).unwrap());
        let (status, _, resp) = process_webhook(&state, &id, &headers, &body).await;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "{:?}", resp.error);
        assert_ne!(status, StatusCode::UNAUTHORIZED, "{:?}", resp.error);
    }

    /// The failed-auth bucket still bounds an unsigned flood.
    #[tokio::test]
    async fn unsigned_flood_is_itself_throttled() {
        let (state, id) = rate_limited_state(3);
        let body = Bytes::from_static(b"{}");
        let mut last = StatusCode::OK;
        for _ in 0..(WEBHOOK_AUTH_FAIL_MAX + 1) {
            last = process_webhook(&state, &id, &HeaderMap::new(), &body)
                .await
                .0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    }

    fn signed(body: &[u8]) -> HeaderMap {
        let mut mac = HmacSha256::new_from_slice(b"s3cret").unwrap();
        mac.update(body);
        let sig = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", HeaderValue::from_str(&sig).unwrap());
        headers
    }

    fn github_event(sender: &str, owner: &str) -> Bytes {
        Bytes::from(format!(
            r#"{{"action":"created","sender":{{"login":"{sender}"}},"repository":{{"owner":{{"login":"{owner}"}}}}}}"#
        ))
    }

    fn event_count(state: &WebhookState) -> i64 {
        let conn = crate::db::PoolExt::conn(&state.pool, "test:webhook-author").unwrap();
        conn.query_row("SELECT COUNT(*) AS n FROM persona_events", [], |r| {
            r.get("n")
        })
        .unwrap()
    }

    /// A validly signed event caused by a stranger on a public repo must not
    /// wake the agent, and must not spend the owner's allowance.
    #[tokio::test]
    async fn stranger_signed_event_is_recorded_not_woken() {
        let (state, id) = rate_limited_state(3);
        for _ in 0..10 {
            let body = github_event("mallory", "alice");
            let (status, _, resp) = process_webhook(&state, &id, &signed(&body), &body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{:?}", resp.error);
            assert!(!resp.accepted);
        }
        assert_eq!(event_count(&state), 0, "a stranger must not wake the agent");

        let body = github_event("alice", "alice");
        let (status, _, resp) = process_webhook(&state, &id, &signed(&body), &body).await;
        assert_eq!(status, StatusCode::OK, "{:?}", resp.error);
        assert!(resp.accepted);
        assert_eq!(event_count(&state), 1);
    }

    /// One allowed author cannot spend the whole endpoint bucket.
    #[tokio::test]
    async fn one_author_cannot_starve_another() {
        let (state, id) = rate_limited_state(4);
        crate::db::PoolExt::conn(&state.pool, "test:webhook-author")
            .unwrap()
            .execute(
                "UPDATE persona_triggers SET config = ?1 WHERE id = ?2",
                params![
                    r#"{"webhook_secret":"s3cret","event_type":"x","allowed_authors":["bob","carol"]}"#,
                    id
                ],
            )
            .unwrap();
        let mut limited = false;
        for _ in 0..4 {
            let body = github_event("bob", "acme");
            let (status, _, _) = process_webhook(&state, &id, &signed(&body), &body).await;
            limited |= status == StatusCode::TOO_MANY_REQUESTS;
        }
        assert!(limited, "bob is bounded by his own bucket");
        let body = github_event("Carol", "acme");
        let (status, _, resp) = process_webhook(&state, &id, &signed(&body), &body).await;
        assert_eq!(status, StatusCode::OK, "{:?}", resp.error);
    }

    #[test]
    fn author_decision_defaults_and_allowlist() {
        let gh = |s: &str, o: &str| -> serde_json::Value {
            serde_json::json!({"sender": {"login": s}, "repository": {"owner": {"login": o}}})
        };
        // No author in the payload: signature-only (a service reporting itself).
        assert_eq!(
            decide_author(None, Some(&serde_json::json!({"build": 1}))),
            AuthorDecision::NoAuthor
        );
        assert_eq!(decide_author(None, None), AuthorDecision::NoAuthor);
        // Default: owner only.
        assert_eq!(
            decide_author(None, Some(&gh("Alice", "alice"))),
            AuthorDecision::Allowed("alice".into())
        );
        assert_eq!(
            decide_author(None, Some(&gh("eve", "alice"))),
            AuthorDecision::Denied("eve".into())
        );
        // Allowlist replaces the owner default; "*" opts out.
        let cfg = r#"{"allowed_authors":"eve, frank"}"#;
        assert_eq!(
            decide_author(Some(cfg), Some(&gh("eve", "alice"))),
            AuthorDecision::Allowed("eve".into())
        );
        assert_eq!(
            decide_author(Some(cfg), Some(&gh("alice", "alice"))),
            AuthorDecision::Denied("alice".into())
        );
        assert_eq!(
            decide_author(Some(r#"{"allowed_authors":["*"]}"#), Some(&gh("x", "y"))),
            AuthorDecision::Allowed("x".into())
        );
        // GitLab shape.
        let gl = serde_json::json!({"user_username": "dana", "project": {"path_with_namespace": "dana/app"}});
        assert_eq!(
            decide_author(None, Some(&gl)),
            AuthorDecision::Allowed("dana".into())
        );
    }

    #[test]
    fn test_hmac_verification_valid() {
        let secret = "test-secret";
        let body = b"hello world";

        // Compute expected HMAC
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let result = mac.finalize();
        let hex_sig = hex::encode(result.into_bytes());

        assert!(verify_hmac_sha256(secret, body, &hex_sig));
        assert!(verify_hmac_sha256(
            secret,
            body,
            &format!("sha256={hex_sig}")
        ));
    }

    #[test]
    fn test_hmac_verification_invalid() {
        assert!(!verify_hmac_sha256("secret", b"body", "deadbeef"));
        assert!(!verify_hmac_sha256("secret", b"body", "sha256=deadbeef"));
        assert!(!verify_hmac_sha256("secret", b"body", "not-hex"));
    }
}
