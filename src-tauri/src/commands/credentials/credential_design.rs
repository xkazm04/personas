use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;
use tauri::State;

use crate::db::repos::resources::audit_log;
use crate::db::repos::resources::connectors as connector_repo;
use crate::engine::credential_design;
use crate::engine::healthcheck::{
    resolve_template, validate_field_values, validate_healthcheck_url, validate_template_url,
    HealthProbeState,
};
use crate::error::AppError;

use crate::AppState;

use super::ai_artifact_flow::{
    run_claude_prompt, spawn_ai_artifact_task, AiArtifactMessages, AiArtifactParams, ArtifactSpend,
};
use super::shared::build_credential_task_cli_args;
use crate::engine::event_registry::event_name;
use personas_macros::requires;

// -- Credential design messages ----------------------------------

const DESIGN_MESSAGES: AiArtifactMessages = AiArtifactMessages {
    status_event: event_name::CREDENTIAL_DESIGN_STATUS,
    progress_event: event_name::CREDENTIAL_DESIGN_OUTPUT,
    id_field: "design_id",
    initial_status: "analyzing",
    init_progress: "Analyzing service requirements...",
    streaming_progress: "Designing connector structure...",
    complete_prefix: "Analysis complete",
    success_progress: "Connector designed successfully",
    extraction_failed_error: "Failed to extract connector design from Claude output. Try describing the service more specifically.",
    log_label: "credential_design",
    timeout_secs: 600,
};

// -- Commands ----------------------------------------------------

#[tauri::command]
#[requires(privileged)]
pub async fn start_credential_design(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    instruction: String,
) -> Result<serde_json::Value, AppError> {
    let connectors = connector_repo::get_all(&state.db)?;

    let design_prompt =
        credential_design::build_credential_design_prompt(&instruction, &connectors);

    let cli_args = build_credential_task_cli_args();

    let design_id = uuid::Uuid::new_v4().to_string();
    let registry = state.process_registry.clone();
    // begin_run (not set_id): atomically install this run, cancel the previous
    // one, and take its PID to kill — so two concurrent starts can't both pass a
    // get_id()/set_id() guard, spawn duplicate CLIs, and silently discard one
    // result. Mirrors design/analysis.rs.
    let (old_pid, _cancelled) = registry.begin_run("credential_design", design_id.clone());
    if let Some(pid) = old_pid {
        crate::engine::kill_process(pid);
    }

    let truncated = if instruction.len() > 120 {
        format!(
            "{}...",
            crate::utils::text::truncate_on_char_boundary(&instruction, 120)
        )
    } else {
        instruction.clone()
    };
    let _ = audit_log::insert(
        &state.db,
        &design_id,
        "credential_design",
        "design_started",
        None,
        None,
        Some(&truncated),
    );

    let design_id_clone = design_id.clone();
    let spend_pool = state.db.clone();

    // spawn_ai_artifact_task (ai_artifact_flow.rs) is the panic-safe wrapper
    // around run_ai_artifact_task — a panic mid-run now cleans up the process
    // registry and emits a "failed" status instead of wedging the UI on
    // "analyzing" forever.
    spawn_ai_artifact_task(AiArtifactParams {
        app,
        task_id: design_id_clone,
        prompt_text: design_prompt,
        cli_args,
        registry,
        domain: "credential_design".into(),
        track_pid: true,
        messages: DESIGN_MESSAGES,
        extractor: credential_design::extract_credential_design_result,
        spend: Some(ArtifactSpend {
            pool: spend_pool,
            source: "design".into(),
            trigger_kind: "credential_design".into(),
            model: None,
            persona_id: None,
            project_id: None,
        }),
    });

    Ok(json!({ "design_id": design_id }))
}

#[tauri::command]
#[requires(privileged)]
pub fn cancel_credential_design(state: State<'_, Arc<AppState>>) -> Result<(), AppError> {
    // Cancel the active credential design and kill the CLI child process.
    if let Some(pid) = state.process_registry.cancel("credential_design") {
        tracing::info!(pid = pid, "Killing credential design CLI child process");
        crate::engine::kill_process(pid);
    }

    Ok(())
}

#[tauri::command]
#[requires(privileged)]
pub async fn test_credential_design_healthcheck(
    state: State<'_, Arc<AppState>>,
    instruction: String,
    connector: serde_json::Value,
    field_values: serde_json::Value,
) -> Result<CredentialDesignHealthcheckResult, AppError> {
    let mut values_map: HashMap<String, String> = serde_json::from_value(field_values)
        .map_err(|e| AppError::Validation(format!("Invalid field values: {e}")))?;

    // Server-side OAuth token binding: after an OAuth consent the renderer
    // only holds a session ref — resolve it (without consuming the session)
    // so the design-flow healthcheck can substitute real tokens into its
    // endpoint/header templates.
    if let Some(session_ref) = values_map.remove("oauth_session_ref") {
        crate::commands::credentials::oauth::redeem_oauth_session_into_fields(
            &session_ref,
            &mut values_map,
            false,
        )?;
    }

    let field_keys: Vec<String> = values_map.keys().cloned().collect();
    let prompt_text = credential_design::build_credential_healthcheck_prompt(
        &instruction,
        &connector,
        &field_keys,
    );

    let cli_args = build_credential_task_cli_args();
    let output_text = run_claude_prompt(
        prompt_text,
        &cli_args,
        300,
        "Claude produced no output for healthcheck generation",
    )
    .await
    .map_err(AppError::Internal)?;

    let config =
        credential_design::extract_healthcheck_config_result(&output_text).ok_or_else(|| {
            AppError::Internal("Failed to extract healthcheck config from Claude output".into())
        })?;

    if config
        .get("skip")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        let reason = config
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("No reliable test endpoint available")
            .to_string();
        return Ok(DesignProbeOutcome::Skipped { reason }.into_result(config));
    }

    let endpoint = config
        .get("endpoint")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            AppError::Internal("Claude did not provide a valid healthcheck endpoint".into())
        })?;

    let method = config
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("GET")
        .to_uppercase();

    let expected_status = config
        .get("expected_status")
        .and_then(|v| v.as_u64())
        .map(|v| v as u16);

    // Pre-resolution SSRF defense: reject templates where user field values
    // could control the target host (e.g. {{base_url}} in authority position)
    validate_template_url(endpoint)?;
    validate_field_values(&values_map)?;

    let resolved_endpoint = resolve_template(endpoint, &values_map);

    // Post-resolution SSRF defense: reject private/internal addresses
    validate_healthcheck_url(&resolved_endpoint)?;

    // Use the SSRF-safe client (DNS-rebinding resolver + redirect re-validation)
    // to prevent both DNS rebinding attacks (a hostname that passes
    // validate_healthcheck_url with a public IP, then re-resolves to a private
    // one at connection time) and redirect-based SSRF (an upstream response
    // carrying `Location: http://<private-ip-literal>/...`, which bypasses DNS
    // entirely and would otherwise be auto-followed by reqwest's default
    // redirect policy — including this request's Authorization header).
    let client =
        crate::engine::url_safety::build_ssrf_safe_client(std::time::Duration::from_secs(10));

    let mut request = match method.as_str() {
        "POST" => client.post(&resolved_endpoint),
        "PUT" => client.put(&resolved_endpoint),
        "PATCH" => client.patch(&resolved_endpoint),
        _ => client.get(&resolved_endpoint),
    };

    if let Some(headers_obj) = config.get("headers").and_then(|v| v.as_object()) {
        for (key, val) in headers_obj {
            // Accept scalar header values, not just strings. The previous
            // `val.as_str()`-only path silently dropped a header whose value
            // was a number/bool (e.g. an auth header serialized as a non-string)
            // — the healthcheck then ran *without* that header and mis-reported.
            // Coerce scalars to their string form; skip genuinely non-scalar
            // (object/array/null) values loudly instead of silently.
            let raw = match val {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => {
                    tracing::warn!(
                        header = %key,
                        "healthcheck: skipping non-scalar header value (cannot be sent as a header)"
                    );
                    continue;
                }
            };
            let resolved = resolve_template(&raw, &values_map);
            request = request.header(key, resolved);
        }
    }

    let response = request.send().await;

    let outcome = match response {
        Ok(resp) => DesignProbeOutcome::Answered {
            status: resp.status().as_u16(),
            expected: expected_status,
        },
        // Strip the request URL from the reqwest error before it reaches the
        // toast/log: the resolved endpoint may carry credential values in its
        // query/path (e.g. `?apikey={{api_key}}`), and reqwest::Error's Display
        // includes that URL. `.without_url()` keeps the failure detail (timeout/
        // connect/etc.) while dropping the secret-bearing URL.
        Err(e) => DesignProbeOutcome::NotReached {
            detail: e.without_url().to_string(),
        },
    };
    Ok(outcome.into_result(config))
}

/// What the design-flow healthcheck returns. `state` is the verdict; the
/// renderer branches on it and never on `message` prose. `success` keeps its
/// old meaning (a live probe passed) for back-compat readers, so it is `true`
/// only for `Verified`.
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CredentialDesignHealthcheckResult {
    pub success: bool,
    pub state: HealthProbeState,
    pub message: String,
    #[ts(type = "Record<string, unknown> | null")]
    pub healthcheck_config: Option<serde_json::Value>,
}

/// The three ways a design probe can end, before they are typed.
#[derive(Debug)]
enum DesignProbeOutcome {
    /// Claude found no reliable test endpoint (`skip: true`): nothing was
    /// probed, and nothing can be. `Unverifiable`, not a rejection.
    Skipped { reason: String },
    /// The request never got an HTTP answer (offline, DNS, timeout, refused).
    /// Says nothing about the key: `Unreachable`.
    NotReached { detail: String },
    /// The service answered; the status decides `Verified` vs `Failed`.
    Answered { status: u16, expected: Option<u16> },
}

impl DesignProbeOutcome {
    fn into_result(self, config: serde_json::Value) -> CredentialDesignHealthcheckResult {
        let (state, message) = match self {
            DesignProbeOutcome::Skipped { reason } => (
                HealthProbeState::Unverifiable,
                format!("Claude skipped automatic healthcheck: {reason}"),
            ),
            DesignProbeOutcome::NotReached { detail } => (
                HealthProbeState::Unreachable,
                format!("Claude healthcheck request failed: {detail}"),
            ),
            DesignProbeOutcome::Answered { status, expected } => {
                let passed = expected.map_or((200..300).contains(&status), |exp| exp == status);
                let message = if passed {
                    format!("Claude healthcheck passed (HTTP {status})")
                } else if let Some(exp) = expected {
                    format!("Claude healthcheck failed (HTTP {status}, expected {exp})")
                } else {
                    format!("Claude healthcheck failed (HTTP {status})")
                };
                let state = if passed {
                    HealthProbeState::Verified
                } else {
                    HealthProbeState::Failed
                };
                (state, message)
            }
        };
        CredentialDesignHealthcheckResult {
            success: state == HealthProbeState::Verified,
            state,
            message,
            healthcheck_config: Some(config),
        }
    }
}

#[cfg(test)]
mod design_probe_tests {
    use super::*;

    fn cfg() -> serde_json::Value {
        json!({ "endpoint": "https://api.example.com/me" })
    }

    #[test]
    fn a_skipped_probe_is_unverifiable_not_failed() {
        let r = DesignProbeOutcome::Skipped {
            reason: "no endpoint".into(),
        }
        .into_result(cfg());
        assert_eq!(r.state, HealthProbeState::Unverifiable);
        assert!(!r.success);
    }

    #[test]
    fn a_transport_error_is_unreachable_not_failed() {
        let r = DesignProbeOutcome::NotReached {
            detail: "operation timed out".into(),
        }
        .into_result(cfg());
        assert_eq!(r.state, HealthProbeState::Unreachable);
        assert!(!r.success);
    }

    #[test]
    fn an_http_401_is_failed_and_a_2xx_is_verified() {
        let failed = DesignProbeOutcome::Answered {
            status: 401,
            expected: None,
        }
        .into_result(cfg());
        assert_eq!(failed.state, HealthProbeState::Failed);
        assert!(!failed.success);
        let passed = DesignProbeOutcome::Answered {
            status: 204,
            expected: None,
        }
        .into_result(cfg());
        assert_eq!(passed.state, HealthProbeState::Verified);
        assert!(passed.success);
        let wrong = DesignProbeOutcome::Answered {
            status: 200,
            expected: Some(201),
        }
        .into_result(cfg());
        assert_eq!(wrong.state, HealthProbeState::Failed);
    }

    #[test]
    fn the_wire_shape_carries_the_state_token() -> Result<(), serde_json::Error> {
        let r = DesignProbeOutcome::Skipped { reason: "x".into() }.into_result(cfg());
        let v = serde_json::to_value(&r)?;
        assert_eq!(v["state"], "unverifiable");
        assert_eq!(
            v["healthcheckConfig"]["endpoint"],
            "https://api.example.com/me"
        );
        Ok(())
    }
}
