use std::sync::Arc;

use tauri::State;

use crate::db::repos::core::personas;
use crate::db::repos::resources::{audit_log, credentials as cred_repo, deployment_history, tools};
use crate::error::AppError;
use crate::gitlab;
use crate::gitlab::client::GitLabClient;
use crate::gitlab::types::*;
use crate::AppState;
use personas_macros::requires;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const DEFAULT_GITLAB_URL: &str = "https://gitlab.com";

/// Resolve the GitLab instance URL: use the provided value if non-empty,
/// otherwise fall back to the default (gitlab.com).
fn resolve_instance_url(instance_url: Option<&str>) -> String {
    instance_url
        .map(|u| u.trim())
        .filter(|u| !u.is_empty())
        .map(|u| u.trim_end_matches('/').to_string())
        .unwrap_or_else(|| DEFAULT_GITLAB_URL.to_string())
}

async fn get_gitlab_client(state: &AppState) -> Result<Arc<GitLabClient>, AppError> {
    state
        .gitlab_client
        .lock()
        .await
        .clone()
        .ok_or_else(|| AppError::GitLab("Not connected to GitLab".into()))
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Connect to GitLab using a Personal Access Token.
/// Validates the token, stores it in keyring, and initialises the in-memory client.
///
/// `instance_url` is optional — when omitted or empty, defaults to `https://gitlab.com`.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_connect(
    state: State<'_, Arc<AppState>>,
    token: String,
    instance_url: Option<String>,
) -> Result<GitLabUser, AppError> {
    if token.trim().is_empty() {
        return Err(AppError::GitLab("GitLab token must not be empty".into()));
    }

    let base_url = resolve_instance_url(instance_url.as_deref());
    let client = Arc::new(GitLabClient::new(
        base_url.clone(),
        token.trim().to_string(),
    )?);

    let user = client
        .validate_token()
        .await
        .map_err(|e| AppError::GitLab(format!("Failed to validate GitLab token: {e}")))?;

    gitlab::config::store_gitlab_config(token.trim())
        .map_err(|e| AppError::GitLab(format!("Failed to store GitLab config: {e}")))?;
    gitlab::config::store_gitlab_instance_url(&base_url)
        .map_err(|e| AppError::GitLab(format!("Failed to store GitLab instance URL: {e}")))?;

    *state.gitlab_client.lock().await = Some(client);
    *state.gitlab_config_cache.lock().await =
        Some((std::time::Instant::now(), user.username.clone()));

    tracing::info!(username = %user.username, base_url = %base_url, "Connected to GitLab");
    Ok(user)
}

/// Connect to GitLab using a credential stored in the Vault.
/// Decrypts the `personal_access_token` field and delegates to the same connect flow.
///
/// The instance URL is resolved in order: explicit `instance_url` parameter → vault
/// credential `instance_url` field → default (`https://gitlab.com`).
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_connect_from_vault(
    state: State<'_, Arc<AppState>>,
    credential_id: String,
    instance_url: Option<String>,
) -> Result<GitLabUser, AppError> {
    let credential = cred_repo::get_by_id(&state.db, &credential_id)?;
    let fields = cred_repo::get_decrypted_fields(&state.db, &credential)?;
    if let Err(e) = audit_log::log_decrypt(
        &state.db,
        &credential.id,
        &credential.name,
        "gitlab:connect_from_vault",
        None,
        None,
    ) {
        tracing::warn!(credential_id = %credential.id, error = %e, "Failed to write audit log for credential decrypt");
    }

    let token = fields.get("personal_access_token").ok_or_else(|| {
        AppError::GitLab("Vault credential missing personal_access_token field".into())
    })?;

    if token.trim().is_empty() {
        return Err(AppError::GitLab("GitLab token in vault is empty".into()));
    }

    // Resolve instance URL: explicit param > vault field > default
    let vault_url = fields.get("instance_url").map(|s| s.as_str());
    let effective_url = instance_url.as_deref().or(vault_url);
    let base_url = resolve_instance_url(effective_url);

    let client = Arc::new(GitLabClient::new(
        base_url.clone(),
        token.trim().to_string(),
    )?);

    let user = client
        .validate_token()
        .await
        .map_err(|e| AppError::GitLab(format!("Failed to validate GitLab token: {e}")))?;

    gitlab::config::store_gitlab_config(token.trim())
        .map_err(|e| AppError::GitLab(format!("Failed to store GitLab config: {e}")))?;
    gitlab::config::store_gitlab_instance_url(&base_url)
        .map_err(|e| AppError::GitLab(format!("Failed to store GitLab instance URL: {e}")))?;

    *state.gitlab_client.lock().await = Some(client);

    tracing::info!(username = %user.username, credential_id = %credential_id, base_url = %base_url, "Connected to GitLab via vault credential");
    Ok(user)
}

/// Disconnect from GitLab. Clears keyring and drops in-memory client.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_disconnect(state: State<'_, Arc<AppState>>) -> Result<(), AppError> {
    gitlab::config::clear_gitlab_config();
    *state.gitlab_client.lock().await = None;
    *state.gitlab_config_cache.lock().await = None;
    tracing::info!("Disconnected from GitLab");
    Ok(())
}

/// Return the current GitLab connection configuration, if any.
/// Caches the token validation result for 60 seconds to avoid repeated HTTP round-trips.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_get_config(
    state: State<'_, Arc<AppState>>,
) -> Result<Option<GitLabConfig>, AppError> {
    let maybe_client = state.gitlab_client.lock().await.clone();
    match maybe_client {
        Some(client) => {
            let base_url = client.base_url().to_string();

            // Check TTL cache first (60s)
            {
                let cache = state.gitlab_config_cache.lock().await;
                if let Some((ts, ref username)) = *cache {
                    if ts.elapsed().as_secs() < 60 {
                        return Ok(Some(GitLabConfig {
                            base_url,
                            is_connected: true,
                            username: username.clone(),
                        }));
                    }
                }
            }

            match client.validate_token().await {
                Ok(user) => {
                    *state.gitlab_config_cache.lock().await =
                        Some((std::time::Instant::now(), user.username.clone()));
                    Ok(Some(GitLabConfig {
                        base_url,
                        is_connected: true,
                        username: user.username,
                    }))
                }
                Err(_) => {
                    *state.gitlab_config_cache.lock().await = None;
                    Ok(Some(GitLabConfig {
                        base_url,
                        is_connected: false,
                        username: String::new(),
                    }))
                }
            }
        }
        None => {
            if gitlab::config::load_gitlab_config().is_some() {
                let stored_url = gitlab::config::load_gitlab_instance_url()
                    .unwrap_or_else(|| DEFAULT_GITLAB_URL.to_string());
                Ok(Some(GitLabConfig {
                    base_url: stored_url,
                    is_connected: false,
                    username: String::new(),
                }))
            } else {
                Ok(None)
            }
        }
    }
}

/// List GitLab projects accessible to the authenticated user.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_list_projects(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<GitLabProject>, AppError> {
    let client = get_gitlab_client(&state).await?;
    client.list_projects().await
}

/// Deploy a persona as a GitLab Duo Agent to a project.
///
/// When `provision_credentials` is true, the persona's tool credentials are
/// resolved, decrypted, and pushed as masked+protected CI/CD variables to the
/// GitLab project. The system prompt includes env var name hints (never values)
/// so the deployed agent knows how to authenticate with external services.
///
/// Falls back to AGENTS.md via Repository Files API if the Duo Agent API is unavailable.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_deploy_persona(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    project_id: i64,
    provision_credentials: bool,
) -> Result<GitLabDeployResult, AppError> {
    let client = get_gitlab_client(&state).await?;

    let persona = personas::get_by_id(&state.db, &persona_id)?;
    let persona_tools = tools::get_tools_for_persona(&state.db, &persona_id)?;

    // Resolve credentials if requested
    let mut credentials_provisioned: u32 = 0;
    let credential_hints: Option<Vec<String>>;

    if provision_credentials {
        let resolved = gitlab::converter::resolve_credentials_for_gitlab(
            &state.db,
            &persona_tools,
            &persona_id,
            &persona.name,
        );

        // Push all credentials as masked CI/CD variables concurrently
        futures_util::future::try_join_all(resolved.variables.iter().map(|variable| {
            let client = &client;
            async move {
                client
                    .upsert_variable(project_id, variable)
                    .await
                    .map_err(|e| {
                        AppError::GitLab(format!(
                            "Failed to provision credential '{}': {}",
                            variable.key, e
                        ))
                    })
            }
        }))
        .await?;

        credentials_provisioned = resolved.entries.len() as u32;
        credential_hints = Some(resolved.hints);

        if credentials_provisioned > 0 {
            tracing::info!(
                persona_id = %persona_id,
                project_id = project_id,
                count = credentials_provisioned,
                "Provisioned credentials as GitLab CI/CD variables"
            );
        }
    } else {
        credential_hints = None;
    }

    // Build the agent definition with credential hints in the prompt
    let hint_refs: Vec<&str> = credential_hints
        .as_ref()
        .map(|h| h.iter().map(|s| s.as_str()).collect())
        .unwrap_or_default();
    let hint_slice: Option<&[&str]> = if hint_refs.is_empty() {
        None
    } else {
        Some(&hint_refs)
    };

    let definition = gitlab::converter::persona_to_agent(&persona, &persona_tools, hint_slice);

    // Try the Duo Agent API first
    let result = match client.create_duo_agent(project_id, &definition).await {
        Ok(agent) => {
            tracing::info!(
                persona_id = %persona_id,
                project_id = project_id,
                agent_id = %agent.id,
                "Deployed persona as Duo Agent via API"
            );
            GitLabDeployResult {
                agent_id: Some(agent.id),
                web_url: agent.web_url,
                method: "api".to_string(),
                credentials_provisioned,
                tag_created: false,
                version: None,
            }
        }
        Err(_api_err) => {
            // Fallback: create/update AGENTS.md in the repo
            let project = client.get_project(project_id).await?;
            let branch = project.default_branch.as_deref().unwrap_or("main");
            let md_content =
                gitlab::converter::persona_to_agents_md(&persona, &persona_tools, hint_slice);

            client
                .upsert_agents_md(project_id, branch, &md_content)
                .await?;

            tracing::info!(
                persona_id = %persona_id,
                project_id = project_id,
                "Deployed persona via AGENTS.md fallback"
            );

            GitLabDeployResult {
                agent_id: None,
                web_url: Some(format!("{}/blob/{}/AGENTS.md", project.web_url, branch)),
                method: "agents_md".to_string(),
                credentials_provisioned,
                tag_created: false,
                version: None,
            }
        }
    };

    // Record deployment in history
    if let Err(e) = deployment_history::insert(
        &state.db,
        &persona_id,
        &persona.name,
        project_id,
        &result.method,
        result.credentials_provisioned,
        "success",
        result.agent_id.as_deref(),
        result.web_url.as_deref(),
        Some(&persona.system_prompt),
        None,
        "gitlab",
    ) {
        tracing::warn!(
            persona_id = %persona_id,
            project_id = project_id,
            "Failed to record deployment in history: {e}"
        );
    }

    Ok(result)
}

/// Revoke provisioned credentials from a GitLab project.
///
/// Accepts a list of CI/CD variable keys to delete. `gitlab_undeploy_agent`
/// does NOT call this: it removes only the variables it can prove it
/// provisioned for the undeployed agent (`revoke_provisioned_variables`).
/// This command deletes whatever keys the caller names.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_revoke_credentials(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    variable_keys: Vec<String>,
) -> Result<u32, AppError> {
    let client = get_gitlab_client(&state).await?;
    let mut revoked: u32 = 0;

    for key in &variable_keys {
        match client.delete_variable(project_id, key).await {
            Ok(()) => {
                revoked += 1;
                tracing::info!(project_id = project_id, key = %key, "Revoked CI/CD variable");
            }
            Err(e) => {
                // Variable may not exist (already deleted, or was never created)
                tracing::warn!(
                    project_id = project_id,
                    key = %key,
                    "Failed to revoke CI/CD variable: {}",
                    e
                );
            }
        }
    }

    Ok(revoked)
}

/// List deployed Duo Agents for a project.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_list_agents(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
) -> Result<Vec<GitLabAgent>, AppError> {
    let client = get_gitlab_client(&state).await?;
    match client.list_duo_agents(project_id).await {
        Ok(agents) => Ok(agents),
        Err(ref e) if e.to_string().contains("404") || e.to_string().contains("501") => {
            // Duo Agent API not available on this GitLab instance — return empty list
            Ok(vec![])
        }
        Err(e) => Err(e),
    }
}

/// Probe the REAL status of every known GitLab deployment in a project.
///
/// This is the honest replacement for the dashboard's old "every row is
/// `active` by construction" behaviour. It reconciles the LIVE Duo Agent
/// registry (`list_duo_agents`, a real GitLab API call) against
/// `deployment_history`:
///
/// - Each live agent → `active` (confirmed present in GitLab right now).
/// - A history deploy whose persona has no live agent → `file-based` when it
///   was deployed via AGENTS.md, or `failed` when it once had a live Duo agent
///   that is now gone.
/// - If the live probe cannot be performed (API unreachable / Duo API not
///   available), api-method deploys fall back to `unknown` (never a false
///   green); file-based deploys stay `file-based` because that fact is recorded
///   at deploy time, not probed live.
///
/// Deduplicated by persona slug, newest history row wins.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_deployment_status(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
) -> Result<Vec<GitLabDeploymentStatus>, AppError> {
    let client = get_gitlab_client(&state).await?;

    // History is the local audit trail; safe to read even if GitLab is down.
    let history =
        deployment_history::list_by_project(&state.db, project_id, 200).unwrap_or_default();

    // Real probe: fetch the live Duo Agent registry from GitLab.
    match client.list_duo_agents(project_id).await {
        Ok(agents) => {
            let mut out: Vec<GitLabDeploymentStatus> = Vec::new();
            let mut seen: Vec<String> = Vec::new();

            // Live agents are honestly `active`.
            for a in &agents {
                let hist = history
                    .iter()
                    .find(|h| h.agent_id.as_deref() == Some(a.id.as_str()));
                seen.push(slugify_persona_name(&a.name));
                out.push(GitLabDeploymentStatus {
                    agent_id: Some(a.id.clone()),
                    persona_id: hist.map(|h| h.persona_id.clone()),
                    persona_name: a.name.clone(),
                    method: "api".to_string(),
                    web_url: a.web_url.clone(),
                    status: "active".to_string(),
                    created_at: a
                        .created_at
                        .clone()
                        .or_else(|| hist.map(|h| h.created_at.clone())),
                });
            }

            // History rows with no matching live agent: file-based, or failed
            // (an api deploy whose agent has since vanished).
            for h in &history {
                let slug = slugify_persona_name(&h.persona_name);
                if seen.contains(&slug) {
                    continue;
                }
                seen.push(slug);
                let status = if h.method == "agents_md" {
                    "file-based"
                } else {
                    "failed"
                };
                out.push(GitLabDeploymentStatus {
                    agent_id: h.agent_id.clone(),
                    persona_id: Some(h.persona_id.clone()),
                    persona_name: h.persona_name.clone(),
                    method: h.method.clone(),
                    web_url: h.web_url.clone(),
                    status: status.to_string(),
                    created_at: Some(h.created_at.clone()),
                });
            }

            Ok(out)
        }
        // Duo Agent API not available on this instance, or unreachable — derive
        // an honest best-effort from history alone. Live truth is unknown, so
        // api-method deploys become `unknown` (never a false green); file-based
        // deploys remain `file-based` (a recorded, not probed, fact).
        Err(e) => {
            tracing::warn!(
                project_id = project_id,
                "Live Duo agent probe failed, deriving status from history only: {e}"
            );
            let mut out: Vec<GitLabDeploymentStatus> = Vec::new();
            let mut seen: Vec<String> = Vec::new();
            for h in &history {
                let slug = slugify_persona_name(&h.persona_name);
                if seen.contains(&slug) {
                    continue;
                }
                seen.push(slug);
                let status = if h.method == "agents_md" {
                    "file-based"
                } else {
                    "unknown"
                };
                out.push(GitLabDeploymentStatus {
                    agent_id: h.agent_id.clone(),
                    persona_id: Some(h.persona_id.clone()),
                    persona_name: h.persona_name.clone(),
                    method: h.method.clone(),
                    web_url: h.web_url.clone(),
                    status: status.to_string(),
                    created_at: Some(h.created_at.clone()),
                });
            }
            Ok(out)
        }
    }
}

/// Remove a deployed Duo Agent from a project, and the CI/CD variables this
/// app provisioned for it.
///
/// The agent is deleted first. Then every variable a deploy of this agent's
/// persona provisioned is removed, unless it cannot be proven to be this
/// app's for this agent, or another live deployment in the same project still
/// needs it (see [`revoke_provisioned_variables`]). If anything provisioned
/// is left behind, the call fails with a message naming the keys, so the
/// undeploy never reports plain success over secrets still in the project.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_undeploy_agent(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    agent_id: String,
) -> Result<(), AppError> {
    let client = get_gitlab_client(&state).await?;
    client.delete_duo_agent(project_id, &agent_id).await?;
    tracing::info!(
        project_id = project_id,
        agent_id = %agent_id,
        "Undeployed Duo Agent"
    );
    let report = revoke_provisioned_variables(&state, &client, project_id, &agent_id).await;
    match report.left_behind_message() {
        None => Ok(()),
        Some(msg) => Err(AppError::GitLab(msg)),
    }
}

/// What GitLab holds for one candidate key, as far as the undeploy could tell.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteVariable {
    /// The project has no variable with this key.
    Absent,
    /// The project's variable, with its value.
    Value(String),
    /// Present, but GitLab does not return its value (hidden).
    Hidden,
    /// The lookup failed; nothing is known.
    LookupFailed,
}

/// The undeploy's decision for each key a deploy of this persona provisions.
#[derive(Debug, Default, PartialEq, Eq)]
struct RevokePlan {
    /// GitLab holds exactly the value this app provisions: remove it.
    delete: Vec<String>,
    /// Another live deployment in the project provisions the same key: keep.
    shared: Vec<String>,
    /// Present, but not provably this app's value (changed in GitLab after the
    /// deploy, rotated in the vault, hidden, or unreadable): left and reported.
    unverified: Vec<String>,
}

/// Decide, per candidate `(key, value)`, whether undeploy may delete it.
///
/// Provenance rule: a key is this app's to delete only when (1) a deploy of
/// THIS agent's persona recorded provisioning (checked by the caller from
/// `deployment_history`), (2) the key is one that deploy derives from the
/// persona's tools (`<CONNECTOR>_<FIELD>`), and (3) GitLab's current value is
/// byte-equal to the vault value the deploy pushes. A key a user created by
/// hand with the same name but another value fails (3) and is never deleted.
/// A key any other live deployment in the project derives is kept.
fn plan_revocation(
    candidates: &[(String, String)],
    remote: &std::collections::HashMap<String, RemoteVariable>,
    needed_elsewhere: &std::collections::HashSet<String>,
) -> RevokePlan {
    let mut plan = RevokePlan::default();
    for (key, value) in candidates {
        let state = remote.get(key).unwrap_or(&RemoteVariable::LookupFailed);
        if *state == RemoteVariable::Absent {
            continue;
        }
        if needed_elsewhere.contains(key) {
            plan.shared.push(key.clone());
            continue;
        }
        match state {
            RemoteVariable::Value(v) if v == value => plan.delete.push(key.clone()),
            _ => plan.unverified.push(key.clone()),
        }
    }
    plan
}

/// What the undeploy did about the variables it provisioned.
#[derive(Debug, Default)]
struct RevokeReport {
    removed: Vec<String>,
    /// Deletes GitLab refused.
    failed: Vec<String>,
    /// Present but not provably this app's (see [`RevokePlan::unverified`]).
    unverified: Vec<String>,
    /// Provisioned at deploy time (by the recorded count) but no longer
    /// derivable from the persona's current tools, so not identifiable.
    unidentified: u32,
    /// The local deployment record could not be read, so nothing was checked.
    unchecked: bool,
}

impl RevokeReport {
    /// `None` when nothing this app provisioned is known to remain.
    ///
    /// Worded to stay clear of `translateGitLabError`'s substring rules (it
    /// rewrites any message containing e.g. "resolve" or "timeout").
    fn left_behind_message(&self) -> Option<String> {
        let mut keys: Vec<&str> = self
            .failed
            .iter()
            .chain(self.unverified.iter())
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys.dedup();
        if self.unchecked {
            return Some(
                "The agent was removed, but its deployment record could not be read, so CI/CD \
                 variables provisioned for it were not checked. Review them in GitLab under \
                 Settings > CI/CD > Variables."
                    .to_string(),
            );
        }
        if keys.is_empty() && self.unidentified == 0 {
            return None;
        }
        let mut msg = String::from("The agent was removed, but ");
        if !keys.is_empty() {
            msg.push_str(&format!(
                "{} CI/CD variable(s) provisioned for it are still in the project: {}.",
                keys.len(),
                keys.join(", ")
            ));
            if self.unidentified > 0 {
                msg.push_str(" Also, ");
            }
        }
        if self.unidentified > 0 {
            msg.push_str(&format!(
                "{} provisioned variable(s) could not be identified from the agent's current tools.",
                self.unidentified
            ));
        }
        msg.push_str(" Remove them in GitLab under Settings > CI/CD > Variables.");
        Some(msg)
    }
}

/// Personas with a deployment still live in the project after `removed_agent`
/// was deleted: a remaining Duo agent recorded in history, or a persona whose
/// newest deploy there is the AGENTS.md fallback (file-based, never undeployed
/// by this path). `live_agents = None` (the probe failed) counts every persona
/// in the history as live, so a failed probe can only keep more, never delete more.
fn live_personas(
    history: &[GitLabDeploymentRecord],
    live_agents: Option<&[GitLabAgent]>,
    removed_agent: &str,
) -> std::collections::HashSet<String> {
    let mut live = std::collections::HashSet::new();
    let mut newest_seen = std::collections::HashSet::new();
    // `history` is newest first.
    for h in history.iter().filter(|h| h.target == "gitlab") {
        if newest_seen.insert(h.persona_id.clone()) && h.method == "agents_md" {
            live.insert(h.persona_id.clone());
        }
        match live_agents {
            None => {
                if h.agent_id.as_deref() != Some(removed_agent) {
                    live.insert(h.persona_id.clone());
                }
            }
            Some(agents) => {
                if let Some(aid) = h.agent_id.as_deref() {
                    if aid != removed_agent && agents.iter().any(|a| a.id == aid) {
                        live.insert(h.persona_id.clone());
                    }
                }
            }
        }
    }
    live
}

/// Remove the CI/CD variables a deploy of `agent_id`'s persona provisioned
/// into `project_id`, and nothing else. Which variables those are is proven,
/// not assumed: see [`plan_revocation`]. An agent this app has no history row
/// for, or whose persona never provisioned into this project, revokes nothing.
async fn revoke_provisioned_variables(
    state: &AppState,
    client: &GitLabClient,
    project_id: i64,
    agent_id: &str,
) -> RevokeReport {
    use gitlab::converter::{resolve_gitlab_variables, VariablePurpose};
    let mut report = RevokeReport::default();

    let history = match deployment_history::list_by_project(&state.db, project_id, 500) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(project_id, error = %e, "undeploy: deployment history unreadable; provisioned variables not checked");
            report.unchecked = true;
            return report;
        }
    };
    let Some(persona_id) = history
        .iter()
        .find(|h| h.target == "gitlab" && h.agent_id.as_deref() == Some(agent_id))
        .map(|h| h.persona_id.clone())
    else {
        // No record that this app deployed this agent: nothing it provisioned.
        return report;
    };
    // Newest provisioning deploy of this persona into this project.
    let Some(recorded) = history
        .iter()
        .find(|h| {
            h.target == "gitlab" && h.persona_id == persona_id && h.credentials_provisioned > 0
        })
        .map(|h| h.credentials_provisioned)
    else {
        return report;
    };

    let own_tools = match tools::get_tools_for_persona(&state.db, &persona_id) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(persona_id = %persona_id, error = %e, "undeploy: persona tools unreadable");
            report.unidentified = recorded;
            return report;
        }
    };
    let own = resolve_gitlab_variables(&state.db, &own_tools, VariablePurpose::VerifyForRevoke);
    let candidates: Vec<(String, String)> = own
        .variables
        .iter()
        .map(|v| (v.key.clone(), v.value.clone()))
        .collect();
    report.unidentified = recorded.saturating_sub(candidates.len() as u32);

    // Keys some other live deployment in this project still needs.
    let live_agents = client.list_duo_agents(project_id).await.ok();
    let live = live_personas(&history, live_agents.as_deref(), agent_id);
    let mut needed_elsewhere = std::collections::HashSet::new();
    for other in &live {
        if *other == persona_id {
            // The same persona is still deployed here another way: every key
            // it provisions is still in use.
            needed_elsewhere.extend(candidates.iter().map(|(k, _)| k.clone()));
            continue;
        }
        let provisioned_here = history.iter().any(|h| {
            h.target == "gitlab" && h.persona_id == *other && h.credentials_provisioned > 0
        });
        if !provisioned_here {
            continue;
        }
        match tools::get_tools_for_persona(&state.db, other) {
            Ok(t) => needed_elsewhere.extend(
                resolve_gitlab_variables(&state.db, &t, VariablePurpose::VerifyForRevoke)
                    .variables
                    .into_iter()
                    .map(|v| v.key),
            ),
            // Unknown needs: keep every candidate rather than guess.
            Err(_) => needed_elsewhere.extend(candidates.iter().map(|(k, _)| k.clone())),
        }
    }

    let mut remote = std::collections::HashMap::new();
    for (key, _) in &candidates {
        let found = match client.get_variable_value(project_id, key).await {
            Ok(None) => RemoteVariable::Absent,
            Ok(Some(Some(v))) => RemoteVariable::Value(v),
            Ok(Some(None)) => RemoteVariable::Hidden,
            Err(e) => {
                tracing::warn!(project_id, key = %key, error = %e, "undeploy: variable lookup failed");
                RemoteVariable::LookupFailed
            }
        };
        remote.insert(key.clone(), found);
    }

    let plan = plan_revocation(&candidates, &remote, &needed_elsewhere);
    for key in &plan.shared {
        tracing::info!(project_id, key = %key, "undeploy: CI/CD variable kept, another live deployment uses it");
    }
    for key in plan.delete {
        match client.delete_variable(project_id, &key).await {
            Ok(()) => {
                tracing::info!(project_id, key = %key, "undeploy: revoked CI/CD variable");
                report.removed.push(key);
            }
            Err(e) => {
                tracing::warn!(project_id, key = %key, error = %e, "undeploy: failed to revoke CI/CD variable");
                report.failed.push(key);
            }
        }
    }
    report.unverified = plan.unverified;
    report
}

// ---------------------------------------------------------------------------
// GitOps Versioning Commands
// ---------------------------------------------------------------------------

/// Prefix used for persona version tags in GitLab.
const PERSONA_TAG_PREFIX: &str = "persona/";

/// Parse a persona version tag name into (persona_name, version).
/// Tag format: `persona/<persona-name>/v<N>` or `persona/<persona-name>/<env>/v<N>`
fn parse_persona_tag(tag_name: &str) -> Option<(String, String, Option<String>)> {
    let rest = tag_name.strip_prefix(PERSONA_TAG_PREFIX)?;
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.len() {
        // persona/<name>/v<N>
        2 => Some((parts[0].to_string(), parts[1].to_string(), None)),
        // persona/<name>/<env>/v<N>
        3 => Some((
            parts[0].to_string(),
            parts[2].to_string(),
            Some(parts[1].to_string()),
        )),
        _ => None,
    }
}

/// Slugify a persona name into the canonical tag segment: lowercase, spaces to
/// dashes, then strip everything that is not alphanumeric or a dash.
///
/// This MUST be the single source of truth for both *building* a persona tag
/// and *matching* one. The two sides previously diverged — the build side
/// filtered to alphanumeric-or-dash while the rollback match side only did
/// `to_lowercase().replace(' ', "-")` — so a name with punctuation (e.g.
/// `My Bot!`) tagged as `persona/my-bot/v1` on deploy but matched as `my-bot!`
/// on rollback, silently disabling rollback for an entire class of names. Route
/// every slug computation through this helper so the mismatch class cannot recur.
fn slugify_persona_name(name: &str) -> String {
    name.to_lowercase()
        .replace(' ', "-")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-')
        .collect()
}

/// Build a tag name for a persona version.
fn build_persona_tag(persona_name: &str, version: u32, environment: Option<&str>) -> String {
    let slug = slugify_persona_name(persona_name);
    match environment {
        Some(env) => format!("{PERSONA_TAG_PREFIX}{slug}/{env}/v{version}"),
        None => format!("{PERSONA_TAG_PREFIX}{slug}/v{version}"),
    }
}

/// Extract the system prompt from an AGENTS.md file.
///
/// Locates the `### System Prompt` heading, reads the next fenced code block,
/// and returns its body. The opening fence may be 3+ backticks (CommonMark);
/// the closing fence must be a backtick run of at least the same length on
/// its own line. This keeps round-trips lossless when the prompt itself
/// contains fenced code blocks — see `format_system_prompt_section` in
/// `gitlab/converter.rs`.
fn extract_prompt_from_agents_md(content: &str) -> Option<String> {
    let heading_marker = "### System Prompt";
    let heading_pos = content.find(heading_marker)?;
    let after_heading = &content[heading_pos + heading_marker.len()..];

    let mut open_fence_len: Option<usize> = None;
    let mut body = String::new();

    for line in after_heading.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let backticks = trimmed.chars().take_while(|&c| c == '`').count();

        match open_fence_len {
            None => {
                if backticks >= 3 {
                    open_fence_len = Some(backticks);
                }
                // Lines before the opening fence are skipped (info string,
                // blank lines, etc.).
            }
            Some(open_len) => {
                // A closing fence is a backtick run >= open_len followed only
                // by whitespace. Anything else is part of the body, including
                // shorter inner fences.
                if backticks >= open_len && trimmed[backticks..].trim().is_empty() {
                    let prompt = body.trim_end_matches('\n').trim().to_string();
                    return if prompt.is_empty() {
                        None
                    } else {
                        Some(prompt)
                    };
                }
                body.push_str(line);
            }
        }
    }
    None
}

/// List version history for a persona deployed to a GitLab project.
/// Returns tags matching the persona/<name>/* pattern, sorted newest first.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_list_persona_versions(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    persona_name: String,
) -> Result<Vec<GitLabPersonaVersion>, AppError> {
    let client = get_gitlab_client(&state).await?;

    let slug = slugify_persona_name(&persona_name);
    let search_prefix = format!("{PERSONA_TAG_PREFIX}{slug}/");

    // Fire both API calls concurrently — they are independent
    let (tags_result, agents_result) = tokio::join!(
        client.list_tags(project_id, Some(&search_prefix)),
        client.list_duo_agents(project_id),
    );
    let tags = tags_result?;
    let agents = agents_result.unwrap_or_default();
    let current_agent = agents
        .iter()
        .find(|a| slugify_persona_name(&a.name) == slug);

    let mut versions: Vec<GitLabPersonaVersion> = tags
        .into_iter()
        .filter_map(|tag| {
            let (name, version, environment) = parse_persona_tag(&tag.name)?;
            let commit = tag.commit.as_ref();
            Some(GitLabPersonaVersion {
                tag_name: tag.name.clone(),
                version,
                persona_name: name,
                commit_sha: commit.map(|c| c.id.clone()).unwrap_or_default(),
                commit_message: commit.and_then(|c| c.message.clone()),
                created_at: commit.and_then(|c| c.authored_date.clone()),
                created_by: commit.and_then(|c| c.author_name.clone()),
                is_current: false, // will be set below
                environment,
            })
        })
        .collect();

    // Mark the latest version as current (heuristic: matches current agent)
    if current_agent.is_some() {
        if let Some(latest) = versions.first_mut() {
            latest.is_current = true;
        }
    }

    Ok(versions)
}

/// Deploy a persona and tag it as a new version in the GitLab project.
/// This extends `gitlab_deploy_persona` with automatic version tagging.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_deploy_persona_versioned(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
    project_id: i64,
    provision_credentials: bool,
    environment: Option<String>,
) -> Result<GitLabDeployResult, AppError> {
    let client = get_gitlab_client(&state).await?;

    let persona = personas::get_by_id(&state.db, &persona_id)?;
    let persona_tools = tools::get_tools_for_persona(&state.db, &persona_id)?;

    // Resolve credentials if requested
    let mut credentials_provisioned: u32 = 0;
    let credential_hints: Option<Vec<String>>;

    if provision_credentials {
        let resolved = gitlab::converter::resolve_credentials_for_gitlab(
            &state.db,
            &persona_tools,
            &persona_id,
            &persona.name,
        );

        // Push all credentials as masked CI/CD variables concurrently
        futures_util::future::try_join_all(resolved.variables.iter().map(|variable| {
            let client = &client;
            async move {
                client
                    .upsert_variable(project_id, variable)
                    .await
                    .map_err(|e| {
                        AppError::GitLab(format!(
                            "Failed to provision credential '{}': {}",
                            variable.key, e
                        ))
                    })
            }
        }))
        .await?;

        credentials_provisioned = resolved.entries.len() as u32;
        credential_hints = Some(resolved.hints);
    } else {
        credential_hints = None;
    }

    let hint_refs: Vec<&str> = credential_hints
        .as_ref()
        .map(|h| h.iter().map(|s| s.as_str()).collect())
        .unwrap_or_default();
    let hint_slice: Option<&[&str]> = if hint_refs.is_empty() {
        None
    } else {
        Some(&hint_refs)
    };

    let definition = gitlab::converter::persona_to_agent(&persona, &persona_tools, hint_slice);

    // Fetch project metadata once — reused for both AGENTS.md fallback and version tagging
    let project = client.get_project(project_id).await?;

    // Compute the tag search prefix before spawning concurrent work
    let slug = slugify_persona_name(&persona.name);
    let search_prefix = format!("{PERSONA_TAG_PREFIX}{slug}/");

    // Deploy the agent and fetch existing tags concurrently — they are independent
    let (agent_result, existing_tags) =
        tokio::join!(client.create_duo_agent(project_id, &definition), async {
            client
                .list_tags(project_id, Some(&search_prefix))
                .await
                .unwrap_or_default()
        },);

    let mut deploy_result = match agent_result {
        Ok(agent) => {
            tracing::info!(
                persona_id = %persona_id,
                project_id = project_id,
                agent_id = %agent.id,
                "Deployed versioned persona as Duo Agent via API"
            );
            GitLabDeployResult {
                agent_id: Some(agent.id),
                web_url: agent.web_url,
                method: "api".to_string(),
                credentials_provisioned,
                tag_created: false,
                version: None,
            }
        }
        Err(_api_err) => {
            let branch = project.default_branch.as_deref().unwrap_or("main");
            let md_content =
                gitlab::converter::persona_to_agents_md(&persona, &persona_tools, hint_slice);

            client
                .upsert_agents_md(project_id, branch, &md_content)
                .await?;

            GitLabDeployResult {
                agent_id: None,
                web_url: Some(format!("{}/blob/{}/AGENTS.md", project.web_url, branch)),
                method: "agents_md".to_string(),
                credentials_provisioned,
                tag_created: false,
                version: None,
            }
        }
    };

    // Compute next version number with retry on tag conflict
    let max_version = existing_tags
        .iter()
        .filter_map(|t| parse_persona_tag(&t.name))
        .filter_map(|(_, v, _)| v.strip_prefix('v').and_then(|n| n.parse::<u32>().ok()))
        .max()
        .unwrap_or(0);
    let default_branch = project.default_branch.as_deref().unwrap_or("main");

    // Retry tag creation up to 3 times with incremented version on conflict
    let mut version = max_version + 1;
    let max_tag_attempts = 3u32;
    for attempt in 0..max_tag_attempts {
        let tag_name = build_persona_tag(&persona.name, version, environment.as_deref());
        let tag_message = format!(
            "Deploy {} v{} via Personas Desktop{}",
            persona.name,
            version,
            environment
                .as_ref()
                .map(|e| format!(" ({})", e))
                .unwrap_or_default()
        );

        match client
            .create_tag(project_id, &tag_name, default_branch, Some(&tag_message))
            .await
        {
            Ok(_tag) => {
                tracing::info!(
                    persona_id = %persona_id,
                    project_id = project_id,
                    tag = %tag_name,
                    "Created version tag for persona deployment"
                );
                deploy_result.tag_created = true;
                deploy_result.version = Some(version);
                break;
            }
            Err(e) => {
                if attempt + 1 < max_tag_attempts {
                    tracing::info!(
                        persona_id = %persona_id,
                        tag = %tag_name,
                        "Tag conflict, retrying with incremented version: {}",
                        e
                    );
                    version += 1;
                } else {
                    tracing::warn!(
                        persona_id = %persona_id,
                        project_id = project_id,
                        tag = %tag_name,
                        "Failed to create version tag after {} attempts (deploy succeeded): {}",
                        max_tag_attempts,
                        e
                    );
                }
            }
        }
    }

    // Record versioned deployment in history
    if let Err(e) = deployment_history::insert(
        &state.db,
        &persona_id,
        &persona.name,
        project_id,
        &deploy_result.method,
        deploy_result.credentials_provisioned,
        "success",
        deploy_result.agent_id.as_deref(),
        deploy_result.web_url.as_deref(),
        Some(&persona.system_prompt),
        None,
        "gitlab",
    ) {
        tracing::warn!(
            persona_id = %persona_id,
            project_id = project_id,
            "Failed to record versioned deployment in history: {e}"
        );
    }

    Ok(deploy_result)
}

/// Rollback a persona to a previous version by redeploying from a tagged commit.
///
/// This reads the AGENTS.md at the specified tag, then redeploys the agent definition
/// from that version. A new rollback tag is also created for audit trail.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_rollback_persona(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    persona_name: String,
    target_tag: String,
) -> Result<GitLabRollbackResult, AppError> {
    let client = get_gitlab_client(&state).await?;

    // Verify the tag exists
    let (parsed_name, parsed_version, parsed_env) = parse_persona_tag(&target_tag)
        .ok_or_else(|| AppError::GitLab(format!("Invalid persona version tag: {target_tag}")))?;

    if parsed_name.to_lowercase() != slugify_persona_name(&persona_name) {
        return Err(AppError::GitLab(format!(
            "Tag '{}' does not belong to persona '{}'",
            target_tag, persona_name
        )));
    }

    // Get persona from local DB for metadata (name, description, model, tools)
    let all_personas = personas::get_all(&state.db)?;
    let persona = all_personas
        .iter()
        .find(|p| slugify_persona_name(&p.name) == parsed_name.to_lowercase())
        .ok_or_else(|| {
            AppError::GitLab(format!(
                "Persona '{}' not found in local database",
                persona_name
            ))
        })?;

    let persona_tools = tools::get_tools_for_persona(&state.db, &persona.id)?;

    // Fetch the AGENTS.md at the target tag to get the historical snapshot.
    // This ensures we deploy the definition as it was at that version,
    // not the current (potentially modified) persona state.
    let historical_agents_md = client
        .get_file_at_ref(project_id, "AGENTS.md", &target_tag)
        .await
        .map_err(|e| {
            AppError::GitLab(format!(
                "Failed to fetch AGENTS.md at tag '{}': {}. Cannot rollback without the historical snapshot.",
                target_tag, e
            ))
        })?;

    // Extract the system prompt from the historical AGENTS.md. If it can't be
    // parsed (heading renamed, no fenced block, format drift), FAIL HARD rather
    // than falling back to the entire raw markdown document as the prompt — a
    // rollback that quietly deploys a corrupted prompt is worse than one that
    // refuses, because the operator believes the known-good version was restored.
    let snapshot_prompt = extract_prompt_from_agents_md(&historical_agents_md).ok_or_else(|| {
        tracing::error!(
            target_tag = %target_tag,
            "Could not parse system prompt from historical AGENTS.md at tag '{}'; refusing rollback",
            target_tag
        );
        AppError::GitLab(format!(
            "Could not parse the system prompt from the historical AGENTS.md at tag '{}'. The snapshot's format may have drifted (renamed heading or missing fenced block). Refusing to roll back rather than deploy a malformed prompt.",
            target_tag
        ))
    })?;

    // Build agent definition using the historical snapshot prompt
    let definition =
        gitlab::converter::persona_to_agent_with_prompt(persona, &persona_tools, snapshot_prompt);

    // Fetch project metadata once — reused for both AGENTS.md fallback and rollback tagging
    let project = client.get_project(project_id).await?;

    // Compute the tag search prefix before spawning concurrent work
    let slug = slugify_persona_name(&persona_name);
    let search_prefix = format!("{PERSONA_TAG_PREFIX}{slug}/");

    // Deploy the agent and fetch existing tags concurrently — they are independent
    let (agent_result, existing_tags) =
        tokio::join!(client.create_duo_agent(project_id, &definition), async {
            client
                .list_tags(project_id, Some(&search_prefix))
                .await
                .unwrap_or_default()
        },);

    let deploy_result = match agent_result {
        Ok(agent) => GitLabDeployResult {
            agent_id: Some(agent.id),
            web_url: agent.web_url,
            method: "api".to_string(),
            credentials_provisioned: 0,
            tag_created: false,
            version: None,
        },
        Err(_) => {
            // Fallback: push the historical AGENTS.md content directly
            let branch = project.default_branch.as_deref().unwrap_or("main");
            client
                .upsert_agents_md(project_id, branch, &historical_agents_md)
                .await?;

            GitLabDeployResult {
                agent_id: None,
                web_url: Some(format!("{}/blob/{}/AGENTS.md", project.web_url, branch)),
                method: "agents_md".to_string(),
                credentials_provisioned: 0,
                tag_created: false,
                version: None,
            }
        }
    };

    let max_version = existing_tags
        .iter()
        .filter_map(|t| parse_persona_tag(&t.name))
        .filter_map(|(_, v, _)| v.strip_prefix('v').and_then(|n| n.parse::<u32>().ok()))
        .max()
        .unwrap_or(0);
    let rollback_version = max_version + 1;

    let rollback_tag = build_persona_tag(&persona_name, rollback_version, parsed_env.as_deref());
    let default_branch = project.default_branch.as_deref().unwrap_or("main");

    let rollback_msg = format!(
        "Rollback {} to {} (v{}) via Personas Desktop",
        persona_name, parsed_version, rollback_version
    );

    let new_tag = match client
        .create_tag(
            project_id,
            &rollback_tag,
            default_branch,
            Some(&rollback_msg),
        )
        .await
    {
        Ok(_) => {
            tracing::info!(
                project_id = project_id,
                rollback_tag = %rollback_tag,
                target = %target_tag,
                "Created rollback version tag"
            );
            Some(rollback_tag)
        }
        Err(e) => {
            tracing::warn!("Failed to create rollback tag: {}", e);
            None
        }
    };

    // Record rollback in deployment history — store the historical snapshot,
    // not the current persona prompt
    if let Err(e) = deployment_history::insert(
        &state.db,
        &persona.id,
        &persona.name,
        project_id,
        &deploy_result.method,
        deploy_result.credentials_provisioned,
        "success",
        deploy_result.agent_id.as_deref(),
        deploy_result.web_url.as_deref(),
        Some(&definition.system_prompt),
        Some(&target_tag),
        "gitlab",
    ) {
        tracing::warn!(
            persona_id = %persona.id,
            project_id = project_id,
            target_tag = %target_tag,
            "Failed to record rollback in deployment history: {e}"
        );
    }

    Ok(GitLabRollbackResult {
        rolled_back_to: target_tag,
        new_tag,
        deploy_result,
    })
}

/// List environment branches for a persona in a GitLab project.
/// Looks for branches matching `persona/<name>/<env>` pattern.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_list_persona_branches(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    persona_name: String,
) -> Result<Vec<GitLabPersonaBranch>, AppError> {
    let client = get_gitlab_client(&state).await?;

    let slug = slugify_persona_name(&persona_name);
    let search_prefix = format!("{PERSONA_TAG_PREFIX}{slug}/");

    let branches = client
        .list_branches(project_id, Some(&search_prefix))
        .await
        .unwrap_or_default();

    let result: Vec<GitLabPersonaBranch> = branches
        .into_iter()
        .filter_map(|b| {
            let rest = b.name.strip_prefix(&search_prefix)?;
            let environment = rest.to_string();
            if environment.is_empty() {
                return None;
            }
            Some(GitLabPersonaBranch {
                name: b.name.clone(),
                commit_sha: b.commit.as_ref().map(|c| c.id.clone()).unwrap_or_default(),
                commit_message: b.commit.and_then(|c| c.message),
                is_protected: b.protected,
                environment,
            })
        })
        .collect();

    Ok(result)
}

/// Create environment branches (dev/staging/production) for a persona in a project.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_setup_persona_branches(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    persona_name: String,
) -> Result<Vec<GitLabPersonaBranch>, AppError> {
    let client = get_gitlab_client(&state).await?;

    let slug = slugify_persona_name(&persona_name);

    let project = client.get_project(project_id).await?;
    let default_branch = project.default_branch.as_deref().unwrap_or("main");

    let environments = ["dev", "staging", "production"];
    let mut created: Vec<GitLabPersonaBranch> = Vec::new();

    for env in &environments {
        let branch_name = format!("{PERSONA_TAG_PREFIX}{slug}/{env}");
        match client
            .create_branch(project_id, &branch_name, default_branch)
            .await
        {
            Ok(branch) => {
                created.push(GitLabPersonaBranch {
                    name: branch.name,
                    commit_sha: branch
                        .commit
                        .as_ref()
                        .map(|c| c.id.clone())
                        .unwrap_or_default(),
                    commit_message: branch.commit.and_then(|c| c.message),
                    is_protected: branch.protected,
                    environment: env.to_string(),
                });
            }
            Err(e) => {
                // Branch may already exist -- that's fine
                tracing::info!(
                    project_id = project_id,
                    branch = %branch_name,
                    "Branch creation skipped (may already exist): {}",
                    e
                );
            }
        }
    }

    Ok(created)
}

// ---------------------------------------------------------------------------
// Deployment History Commands
// ---------------------------------------------------------------------------

/// List deployment history for a specific project, optionally filtered by persona.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_list_deployment_history(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    persona_id: Option<String>,
    limit: Option<u32>,
) -> Result<Vec<GitLabDeploymentRecord>, AppError> {
    let max = limit.unwrap_or(50);
    match persona_id {
        Some(pid) => deployment_history::list_by_persona_project(&state.db, &pid, project_id, max),
        None => deployment_history::list_by_project(&state.db, project_id, max),
    }
}

/// List the UNIFIED deployment audit trail across ALL targets (GitLab + cloud),
/// newest first. Cloud rows carry `target = "cloud"` and a `project_id` of 0.
/// Backs the unified deployment history surface so cloud deploys/syncs show up
/// alongside GitLab deploys.
#[tauri::command]
#[requires(cloud)]
pub async fn list_deployment_history_all(
    state: State<'_, Arc<AppState>>,
    limit: Option<u32>,
) -> Result<Vec<GitLabDeploymentRecord>, AppError> {
    let max = limit.unwrap_or(100);
    deployment_history::list_all(&state.db, max)
}

const DEFAULT_JOB_LOG_TAIL: u64 = 64 * 1024;
const MAX_JOB_LOG_TAIL: u64 = 1024 * 1024;

/// Tail of a CI job trace. Default 64 KiB, hard-capped at 1 MiB — expanding a
/// job must not ship the full log over IPC for a 72-tall pane.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_get_job_log(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    job_id: i64,
    tail_bytes: Option<u64>,
) -> Result<String, AppError> {
    let client = get_gitlab_client(&state).await?;
    let tail = tail_bytes
        .unwrap_or(DEFAULT_JOB_LOG_TAIL)
        .clamp(1, MAX_JOB_LOG_TAIL);
    client.get_job_trace(project_id, job_id, tail).await
}

/// Rollback to a previous deployment from history.
///
/// Finds the specified deployment record, redeploys that persona snapshot,
/// and revokes CI/CD variables from the current deployment.
#[tauri::command]
#[requires(cloud)]
pub async fn gitlab_rollback_from_history(
    state: State<'_, Arc<AppState>>,
    project_id: i64,
    deployment_id: String,
) -> Result<GitLabDeployResult, AppError> {
    let client = get_gitlab_client(&state).await?;

    // Get the full history for this project to find the target and current deployments
    let history = deployment_history::list_by_project(&state.db, project_id, 100)?;
    let target = history
        .iter()
        .find(|d| d.id == deployment_id)
        .ok_or_else(|| AppError::GitLab("Deployment record not found".into()))?;

    let persona = personas::get_by_id(&state.db, &target.persona_id)?;
    let persona_tools = tools::get_tools_for_persona(&state.db, &persona.id)?;

    // Build agent definition using the stored snapshot prompt from the deployment
    // record, NOT the current persona state. This ensures we actually restore
    // the definition as it was when the target version was deployed.
    let definition = if let Some(ref snapshot) = target.snapshot_prompt {
        tracing::info!(
            deployment_id = %deployment_id,
            "Using stored snapshot prompt for rollback"
        );
        gitlab::converter::persona_to_agent_with_prompt(&persona, &persona_tools, snapshot.clone())
    } else {
        tracing::warn!(
            deployment_id = %deployment_id,
            "No snapshot prompt stored for target deployment, falling back to current persona state"
        );
        gitlab::converter::persona_to_agent(&persona, &persona_tools, None)
    };

    // Redeploy
    let deploy_result = match client.create_duo_agent(project_id, &definition).await {
        Ok(agent) => GitLabDeployResult {
            agent_id: Some(agent.id),
            web_url: agent.web_url,
            method: "api".to_string(),
            credentials_provisioned: 0,
            tag_created: false,
            version: None,
        },
        Err(_) => {
            let project = client.get_project(project_id).await?;
            let branch = project.default_branch.as_deref().unwrap_or("main");
            // For the AGENTS.md fallback, rebuild with the snapshot prompt
            let md = if let Some(ref snapshot) = target.snapshot_prompt {
                gitlab::converter::persona_to_agents_md_with_prompt(
                    &persona,
                    &persona_tools,
                    snapshot.clone(),
                )
            } else {
                gitlab::converter::persona_to_agents_md(&persona, &persona_tools, None)
            };
            client.upsert_agents_md(project_id, branch, &md).await?;

            GitLabDeployResult {
                agent_id: None,
                web_url: Some(format!("{}/blob/{}/AGENTS.md", project.web_url, branch)),
                method: "agents_md".to_string(),
                credentials_provisioned: 0,
                tag_created: false,
                version: None,
            }
        }
    };

    // Record the rollback in history — store the prompt that was actually deployed
    // (from the agent definition), not the current persona DB state.
    if let Err(e) = deployment_history::insert(
        &state.db,
        &persona.id,
        &persona.name,
        project_id,
        &deploy_result.method,
        0,
        "success",
        deploy_result.agent_id.as_deref(),
        deploy_result.web_url.as_deref(),
        Some(&definition.system_prompt),
        Some(&deployment_id),
        "gitlab",
    ) {
        tracing::warn!(
            persona_id = %persona.id,
            project_id = project_id,
            deployment_id = %deployment_id,
            "Failed to record rollback-from-history in deployment history: {e}"
        );
    }

    tracing::info!(
        project_id = project_id,
        target_deployment = %deployment_id,
        persona_id = %persona.id,
        "Rolled back to previous deployment from history"
    );

    Ok(deploy_result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitlab::converter::format_system_prompt_section;

    use std::collections::{HashMap, HashSet};

    fn cands(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn remote(pairs: &[(&str, RemoteVariable)]) -> HashMap<String, RemoteVariable> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    /// Undeploying an agent whose deploy provisioned N variables deletes N.
    #[test]
    fn undeploy_plans_one_delete_per_provisioned_variable() {
        let c = cands(&[
            ("GITHUB_TOKEN", "ghp_secret1"),
            ("SLACK_BOT_TOKEN", "xoxb-2222"),
        ]);
        let r = remote(&[
            ("GITHUB_TOKEN", RemoteVariable::Value("ghp_secret1".into())),
            ("SLACK_BOT_TOKEN", RemoteVariable::Value("xoxb-2222".into())),
        ]);
        let plan = plan_revocation(&c, &r, &HashSet::new());
        assert_eq!(plan.delete, vec!["GITHUB_TOKEN", "SLACK_BOT_TOKEN"]);
        assert!(plan.shared.is_empty() && plan.unverified.is_empty());
    }

    /// A key another live deployment in the project provisions is kept.
    #[test]
    fn undeploy_keeps_a_variable_another_live_deployment_needs() {
        let c = cands(&[
            ("GITHUB_TOKEN", "ghp_secret1"),
            ("SLACK_BOT_TOKEN", "xoxb-2222"),
        ]);
        let r = remote(&[
            ("GITHUB_TOKEN", RemoteVariable::Value("ghp_secret1".into())),
            ("SLACK_BOT_TOKEN", RemoteVariable::Value("xoxb-2222".into())),
        ]);
        let needed: HashSet<String> = ["GITHUB_TOKEN".to_string()].into();
        let plan = plan_revocation(&c, &r, &needed);
        assert_eq!(plan.delete, vec!["SLACK_BOT_TOKEN"]);
        assert_eq!(plan.shared, vec!["GITHUB_TOKEN"]);
    }

    /// Never delete what is not provably ours: a same-named variable with
    /// another value (a user's own), a hidden one, or one the lookup could
    /// not read is left and reported; an absent one is nothing to do.
    #[test]
    fn undeploy_never_deletes_a_variable_it_cannot_prove_it_provisioned() {
        let c = cands(&[
            ("A_KEY", "vault-a"),
            ("B_KEY", "vault-b"),
            ("C_KEY", "vault-c"),
            ("D_KEY", "vault-d"),
        ]);
        let r = remote(&[
            ("A_KEY", RemoteVariable::Value("users-own-value".into())),
            ("B_KEY", RemoteVariable::Hidden),
            ("C_KEY", RemoteVariable::LookupFailed),
            ("D_KEY", RemoteVariable::Absent),
        ]);
        let plan = plan_revocation(&c, &r, &HashSet::new());
        assert!(plan.delete.is_empty(), "{plan:?}");
        assert_eq!(plan.unverified, vec!["A_KEY", "B_KEY", "C_KEY"]);
    }

    #[test]
    fn a_failed_revoke_is_reported_with_its_key_names() {
        let report = RevokeReport {
            removed: vec!["OK_KEY".into()],
            failed: vec!["GITHUB_TOKEN".into()],
            unverified: vec!["SLACK_BOT_TOKEN".into()],
            unidentified: 1,
            unchecked: false,
        };
        let msg = report.left_behind_message().expect("not plain success");
        assert!(
            msg.contains("GITHUB_TOKEN") && msg.contains("SLACK_BOT_TOKEN"),
            "{msg}"
        );
        assert!(!msg.contains("OK_KEY"), "{msg}");
        assert!(
            msg.contains("1 provisioned variable(s) could not be identified"),
            "{msg}"
        );
        // `translateGitLabError` rewrites messages containing these substrings.
        let lower = msg.to_lowercase();
        for banned in [
            "resolve",
            "timeout",
            "timed out",
            "not connected",
            "dns",
            "keyring",
            "forbidden",
            "unauthorized",
        ] {
            assert!(!lower.contains(banned), "{banned} in {msg}");
        }
    }

    #[test]
    fn a_clean_revoke_is_plain_success() {
        let report = RevokeReport {
            removed: vec!["OK_KEY".into()],
            ..Default::default()
        };
        assert!(report.left_behind_message().is_none());
    }

    fn rec(persona: &str, method: &str, agent: Option<&str>) -> GitLabDeploymentRecord {
        GitLabDeploymentRecord {
            id: format!("{persona}-{method}"),
            persona_id: persona.into(),
            persona_name: persona.into(),
            project_id: 7,
            method: method.into(),
            credentials_provisioned: 1,
            deploy_result: "success".into(),
            agent_id: agent.map(String::from),
            web_url: None,
            snapshot_prompt: None,
            rolled_back_from: None,
            target: "gitlab".into(),
            created_at: "2026-12-08T00:00:00Z".into(),
        }
    }

    fn agent(id: &str) -> GitLabAgent {
        GitLabAgent {
            id: id.into(),
            name: id.into(),
            description: None,
            created_at: None,
            web_url: None,
        }
    }

    #[test]
    fn live_personas_counts_remaining_agents_and_file_based_deploys_only() {
        let history = vec![
            rec("p-undeployed", "api", Some("agent-1")),
            rec("p-live", "api", Some("agent-2")),
            rec("p-gone", "api", Some("agent-3")),
            rec("p-file", "agents_md", None),
        ];
        let agents = vec![agent("agent-2")];
        let live = live_personas(&history, Some(&agents), "agent-1");
        let expected: HashSet<String> = ["p-live".to_string(), "p-file".to_string()].into();
        assert_eq!(live, expected);
    }

    /// A failed live probe can only keep more, never delete more.
    #[test]
    fn live_personas_without_a_probe_keeps_every_other_persona() {
        let history = vec![
            rec("p-undeployed", "api", Some("agent-1")),
            rec("p-gone", "api", Some("agent-3")),
        ];
        let live = live_personas(&history, None, "agent-1");
        let expected: HashSet<String> = ["p-gone".to_string()].into();
        assert_eq!(live, expected);
    }

    fn wrap_section(section: &str) -> String {
        // Embed the System Prompt section in a realistic AGENTS.md skeleton so
        // we exercise the heading/look-ahead logic too.
        format!("# AGENTS.md\n\n## Agent: Test\n\n{section}### Tools\n\n- **t**: x\n")
    }

    #[test]
    fn extract_handles_simple_block() {
        let md = wrap_section(&format_system_prompt_section("You are helpful."));
        assert_eq!(
            extract_prompt_from_agents_md(&md).as_deref(),
            Some("You are helpful.")
        );
    }

    #[test]
    fn extract_returns_none_when_heading_missing() {
        assert!(extract_prompt_from_agents_md("no heading anywhere").is_none());
    }

    #[test]
    fn extract_returns_none_when_no_fence() {
        let md = "### System Prompt\n\nplain text\n";
        assert!(extract_prompt_from_agents_md(md).is_none());
    }

    #[test]
    fn extract_returns_none_when_block_empty() {
        let md = wrap_section(&format_system_prompt_section(""));
        assert!(extract_prompt_from_agents_md(&md).is_none());
    }

    #[test]
    fn round_trip_preserves_inner_fenced_code_block() {
        // Persona prompts often embed examples inside triple-backtick fences.
        // Pre-fix, the reader truncated at the first inner ``` — losing the
        // tail of the prompt and silently corrupting rollback snapshots.
        let prompt = "You answer with examples like:\n\n```python\nprint(\"hello\")\n```\n\nAlways close with a sign-off.";
        let md = wrap_section(&format_system_prompt_section(prompt));
        let extracted = extract_prompt_from_agents_md(&md).expect("extract");
        assert_eq!(extracted, prompt);
    }

    #[test]
    fn round_trip_preserves_nested_quad_fence() {
        // Pathological case: prompt itself documents a 4-backtick fence.
        let prompt = "Use ````md\n```inner```\n```` to wrap content with inner fences.";
        let md = wrap_section(&format_system_prompt_section(prompt));
        let extracted = extract_prompt_from_agents_md(&md).expect("extract");
        assert_eq!(extracted, prompt);
    }

    #[test]
    fn close_fence_with_info_string_is_treated_as_body() {
        // CommonMark: a closing fence may not carry an info string. So a line
        // like "```rust" inside a 4-backtick block is body, not the close.
        let prompt = "Open another block:\n```rust\nlet x = 1;\n```";
        let md = wrap_section(&format_system_prompt_section(prompt));
        assert_eq!(extract_prompt_from_agents_md(&md).as_deref(), Some(prompt));
    }

    #[test]
    fn slugify_strips_punctuation_and_lowercases() {
        assert_eq!(slugify_persona_name("My Bot!"), "my-bot");
        assert_eq!(slugify_persona_name("Order #2 Bot!"), "order-2-bot");
        assert_eq!(slugify_persona_name("already-clean"), "already-clean");
        assert_eq!(
            slugify_persona_name("Spaces  And   Tabs"),
            "spaces--and---tabs"
        );
    }

    /// The rollback bug regression: the tag a persona deploys under (build side)
    /// must equal the slug the rollback match computes from the same name. A
    /// punctuated name like `My Bot!` previously tagged as `my-bot` but matched
    /// as `my-bot!`, so rollback could never find it.
    #[test]
    fn build_tag_slug_matches_parsed_slug_for_punctuated_name() {
        let name = "My Bot!";
        let tag = build_persona_tag(name, 1, None);
        assert_eq!(tag, "persona/my-bot/v1");
        let (parsed_name, _v, _env) = parse_persona_tag(&tag).expect("parse");
        // This equality is exactly the rollback "tag belongs to persona" check.
        assert_eq!(parsed_name.to_lowercase(), slugify_persona_name(name));
    }
}
