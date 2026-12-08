//! Golden-standard scan (Pipeline Stage 3b) — an LLM scan instructed with the
//! shipped golden ruleset (`standards_ruleset.md`). It reads the project's local
//! repo, adapts each rule to the repo's character, and reports per-rule
//! compliance to the `dev_standards` table.
//!
//! Modeled on `idea_scanner.rs`: spawns a Claude CLI process in the repo with a
//! structured prompt and parses `{"standards_finding": {...}}` protocol lines.
//! Progress/completion is surfaced via a raw Tauri event (no event-bus registry
//! entry needed); findings + the `dev_scans` row are the durable record.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;
use tauri::{Emitter, State};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::background_job::spawn_guarded;
use crate::commands::design::analysis::extract_display_text;
use crate::db::models::DevStandard;
use crate::db::repos::dev_tools as repo;
use crate::error::AppError;
use crate::ipc_auth::require_auth;
use crate::AppState;

/// Tauri frontend event channel for standards-scan lifecycle updates.
const STANDARDS_SCAN_STATUS: &str =
    crate::engine::event_registry::event_name::STANDARDS_SCAN_STATUS;

// Keep in lockstep with the `## <category>` headings in `standards_ruleset.md`
// and with the category enum in `build_standards_prompt`. `norm()` silently
// coerces anything unlisted to `code_quality`, so a ruleset category missing
// here does not fail loudly — it just mis-files every finding under it.
const ALLOWED_CATEGORIES: &[&str] = &[
    "precommit",
    "docs",
    "code_quality",
    "performance",
    "branching",
    "testing",
];
const ALLOWED_STATUS: &[&str] = &["present", "partial", "missing"];
const ALLOWED_SEVERITY: &[&str] = &["info", "warn", "critical"];

// ----------------------------------------------------------------------------
// Protocol
// ----------------------------------------------------------------------------

#[derive(Deserialize)]
struct FindingWire {
    rule_key: String,
    category: String,
    title: String,
    status: String,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    evidence: Option<String>,
    #[serde(default)]
    recommendation: Option<String>,
}

#[derive(Deserialize)]
struct FindingEnvelope {
    standards_finding: FindingWire,
}

fn parse_finding(line: &str) -> Option<FindingWire> {
    if !line.starts_with('{') || !line.contains("standards_finding") {
        return None;
    }
    serde_json::from_str::<FindingEnvelope>(line)
        .ok()
        .map(|e| e.standards_finding)
}

/// Clamp an LLM-supplied token to the allowed set, falling back to `default`.
fn norm(value: &str, allowed: &[&str], default: &str) -> String {
    let v = value.trim().to_lowercase();
    if allowed.contains(&v.as_str()) {
        v
    } else {
        default.to_string()
    }
}

/// The shipped ruleset, the same text the prompt embeds.
const RULESET: &str = include_str!("standards_ruleset.md");

/// `(category, rule_key)` for every rule in the ruleset, in file order. A rule
/// is a `- **key** —` bullet under a `## <category> —` heading.
fn ruleset_rules(ruleset: &str) -> Vec<(String, String)> {
    let mut category = String::new();
    let mut rules = Vec::new();
    for line in ruleset.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            category = h.split_whitespace().next().unwrap_or("").to_string();
        } else if let Some(rest) = line.strip_prefix("- **") {
            if let Some((key, _)) = rest.split_once("**") {
                if !category.is_empty() {
                    rules.push((category.clone(), key.to_string()));
                }
            }
        }
    }
    rules
}

/// Whether a reported finding may be persisted. The prompt demands exactly one
/// finding per ruleset key, so an invented key or a repeat is dropped: both
/// would otherwise count in the compliance percentage. First report wins.
fn accept_rule_key(known: &[(String, String)], seen: &mut Vec<String>, key: &str) -> bool {
    if !known.iter().any(|(_, k)| k == key) || seen.iter().any(|k| k == key) {
        return false;
    }
    seen.push(key.to_string());
    true
}

/// Ruleset rules the run never reported, as `(category, rule_key)`.
fn unreported_rules(known: &[(String, String)], seen: &[String]) -> Vec<(String, String)> {
    known
        .iter()
        .filter(|(_, k)| !seen.contains(k))
        .cloned()
        .collect()
}

// ----------------------------------------------------------------------------
// Prompt
// ----------------------------------------------------------------------------

fn build_standards_prompt() -> String {
    let ruleset = RULESET;
    format!(
        r#"You are a senior engineering-standards auditor. Inspect THIS repository
(your working directory is the project root) and assess it against the golden
ruleset below. Adapt each rule to the repo's actual tech stack and conventions.

For EACH rule in the ruleset, after you have looked at the relevant files, emit
exactly one JSON object on its own line (NDJSON), in this shape:

{{"standards_finding": {{"rule_key": "<rule key from the ruleset>", "category": "<precommit|docs|code_quality|performance|branching|testing>", "title": "<short human title>", "status": "<present|partial|missing>", "severity": "<info|warn|critical>", "evidence": "<what you found / didn't find, with paths>", "recommendation": "<one concrete next step>"}}}}

Rules:
- Emit one finding per rule_key in the ruleset — no more, no less. Do not invent rule keys.
- Base every status on real evidence from the repo (read config files, CI, docs, tests). Do not guess.
- Keep evidence and recommendation to one sentence each.
- Output ONLY the NDJSON finding lines (plus any tool use needed to inspect files). No prose summary.

=== GOLDEN RULESET ===
{ruleset}
"#
    )
}

// ----------------------------------------------------------------------------
// Commands
// ----------------------------------------------------------------------------

#[tauri::command]
pub async fn dev_tools_run_standards_scan(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    project_id: String,
) -> Result<serde_json::Value, AppError> {
    require_auth(&state).await?;
    let project = repo::get_project_by_id(&state.db, &project_id)?;

    // The prior findings stay until this scan has finished with findings of
    // its own: see `repo::supersede_standards` in the Ok arm below.
    let scan = repo::create_scan(&state.db, Some(&project_id), "standards", Some("running"))?;
    let scan_id = scan.id.clone();

    let _ = app.emit(
        STANDARDS_SCAN_STATUS,
        json!({ "scan_id": scan_id, "project_id": project_id, "status": "running" }),
    );

    let prompt_text = build_standards_prompt();
    let app_handle = app.clone();
    let pool = state.db.clone();
    let scan_id_task = scan_id.clone();
    let project_id_task = project_id.clone();
    let root_path = project.root_path.clone();
    let project_name = project.name.clone();

    let app_handle_for_panic = app_handle.clone();
    let pool_for_panic = pool.clone();
    let scan_id_for_panic = scan_id_task.clone();
    let project_id_for_panic = project_id_task.clone();

    spawn_guarded(
        "standards scan",
        scan_id_for_panic.clone(),
        async move {
            let result = run_standards_scan(
                &pool,
                &scan_id_task,
                &project_id_task,
                &root_path,
                prompt_text,
            )
            .await;
            match result {
                Ok(count) => {
                    // Swap the verdict only now that a complete one exists.
                    if let Err(e) =
                        repo::supersede_standards(&pool, &project_id_task, &scan_id_task)
                    {
                        tracing::warn!(error = %e, "failed to retire superseded standards findings");
                    }
                    let _ = repo::update_scan(
                        &pool,
                        &scan_id_task,
                        Some("complete"),
                        Some(count),
                        None,
                        None,
                        None,
                        None,
                    );
                    let _ = app_handle.emit(
                    STANDARDS_SCAN_STATUS,
                    json!({ "scan_id": scan_id_task, "project_id": project_id_task, "status": "complete", "count": count }),
                );
                    crate::notifications::send(
                        &app_handle,
                        "Standards Scan Complete",
                        &format!("{project_name}: {count} rules assessed."),
                    );
                }
                Err(e) => {
                    let msg = format!("{e}");
                    // Keep the previous verdict as the only one listed.
                    let _ = repo::discard_scan_standards(&pool, &project_id_task, &scan_id_task);
                    let _ = repo::update_scan(
                        &pool,
                        &scan_id_task,
                        Some("error"),
                        None,
                        None,
                        None,
                        None,
                        Some(Some(&msg)),
                    );
                    let _ = app_handle.emit(
                    STANDARDS_SCAN_STATUS,
                    json!({ "scan_id": scan_id_task, "project_id": project_id_task, "status": "error", "error": msg }),
                );
                }
            }
        },
        move |msg| async move {
            let _ = repo::discard_scan_standards(
                &pool_for_panic,
                &project_id_for_panic,
                &scan_id_for_panic,
            );
            let _ = repo::update_scan(
                &pool_for_panic,
                &scan_id_for_panic,
                Some("error"),
                None,
                None,
                None,
                None,
                Some(Some(&msg)),
            );
            let _ = app_handle_for_panic.emit(
                STANDARDS_SCAN_STATUS,
                json!({ "scan_id": scan_id_for_panic, "project_id": project_id_for_panic, "status": "error", "error": msg }),
            );
        },
    );

    Ok(json!({ "scan_id": scan_id }))
}

#[tauri::command]
pub async fn dev_tools_list_standards(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<Vec<DevStandard>, AppError> {
    require_auth(&state).await?;
    repo::list_standards_by_project(&state.db, &project_id)
}

// ----------------------------------------------------------------------------
// Runner
// ----------------------------------------------------------------------------

/// Call class of the standards scan: synthesis of the repo's conventions into
/// standards. Model and effort come from the class table
/// (`personas_core::model_class`).
const STANDARDS_SCAN_CLASS: personas_core::model_class::CallClass =
    personas_core::model_class::CallClass::Synthesis;

/// How long a CLI whose stdout already closed gets to report its exit status
/// before the scan stops waiting and treats the status as unknown.
const EXIT_STATUS_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// The scan's Claude CLI command, rooted at the project. Its env goes through
/// `apply_cli_env`, which ends in `force_subscription_auth`: the scan runs on
/// the subscription even when the parent env exports an API key.
fn build_scan_command(cli_args: &crate::engine::types::CliArgs, root_path: &str) -> Command {
    let mut cmd = Command::new(&cli_args.command);
    cmd.args(&cli_args.args)
        .current_dir(std::path::PathBuf::from(root_path))
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    #[cfg(windows)]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    crate::engine::cli_process::apply_cli_env(&mut cmd, cli_args);
    cmd
}

async fn run_standards_scan(
    pool: &crate::db::DbPool,
    scan_id: &str,
    project_id: &str,
    root_path: &str,
    prompt_text: String,
) -> Result<i32, AppError> {
    let route = STANDARDS_SCAN_CLASS.route();
    let cli_args = crate::engine::cli_process::headless_claude_args(route.model, route.effort, &[]);

    let mut cmd = build_scan_command(&cli_args, root_path);

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::Internal(
                "Claude CLI not found. Install from https://docs.anthropic.com/en/docs/claude-code"
                    .into(),
            )
        } else {
            AppError::ProcessSpawn(format!("Failed to spawn Claude CLI: {e}"))
        }
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        let bytes = prompt_text.into_bytes();
        tokio::spawn(async move {
            let _ = stdin.write_all(&bytes).await;
            let _ = stdin.shutdown().await;
        });
    }

    // Drain stderr into a bounded buffer for error attribution.
    let stderr_buf: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let buf = stderr_buf.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Ok(mut s) = buf.lock() {
                    if s.len() < 16 * 1024 {
                        s.push_str(&line);
                        s.push('\n');
                    }
                }
            }
        });
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::Internal("Missing stdout pipe".into()))?;
    let mut reader = BufReader::new(stdout).lines();

    let mut count = 0i32;
    let known_rules = ruleset_rules(RULESET);
    let mut seen_rules: Vec<String> = Vec::new();
    let timeout = std::time::Duration::from_secs(1200);
    let spend_ctx = crate::db::repos::llm_spend::SpendCtx {
        source: "scanner",
        trigger_kind: "standards_scan",
        model: Some(route.model),
        project_id: Some(project_id),
        persona_id: None,
    };
    let streamed = tokio::time::timeout(timeout, async {
        while let Ok(Some(line)) = reader.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            // tiger #1: record the headless spend `result` line (no-op otherwise).
            crate::db::repos::llm_spend::observe_line(pool, &spend_ctx, &line);
            if let Some(text) = extract_display_text(&line) {
                for proto in text.lines() {
                    let proto = proto.trim();
                    if let Some(f) = parse_finding(proto) {
                        if !accept_rule_key(&known_rules, &mut seen_rules, f.rule_key.trim()) {
                            tracing::warn!(
                                rule_key = %f.rule_key,
                                "standards scan: dropped a finding with an unknown or repeated rule_key"
                            );
                            continue;
                        }
                        let category = norm(&f.category, ALLOWED_CATEGORIES, "code_quality");
                        let status = norm(&f.status, ALLOWED_STATUS, "missing");
                        let severity = norm(
                            f.severity.as_deref().unwrap_or("info"),
                            ALLOWED_SEVERITY,
                            "info",
                        );
                        match repo::create_standard(
                            pool,
                            project_id,
                            Some(scan_id),
                            f.rule_key.trim(),
                            &category,
                            f.title.trim(),
                            &status,
                            &severity,
                            f.evidence.as_deref(),
                            f.recommendation.as_deref(),
                        ) {
                            Ok(_) => count += 1,
                            Err(e) => {
                                tracing::warn!(error = %e, "failed to persist standards finding")
                            }
                        }
                    }
                }
            }
        }
    })
    .await;

    // A stream that ended on its own was the CLI exiting: read how it exited,
    // briefly, before the kill below reaps whatever is left.
    let exit = if streamed.is_ok() {
        tokio::time::timeout(EXIT_STATUS_GRACE, child.wait())
            .await
            .ok()
            .and_then(|r| r.ok())
    } else {
        None
    };
    let _ = child.kill().await;

    // Only a run that finished cleanly with findings may become the verdict
    // (the caller supersedes the previous one on Ok). A timed-out run, a CLI
    // that exited non-zero, or a stream that parsed to nothing is a failure,
    // and its partial rows are discarded rather than replacing a full verdict.
    let failure = if streamed.is_err() {
        Some(format!(
            "timed out after {}s with {count} finding(s)",
            timeout.as_secs()
        ))
    } else if exit.is_some_and(|s| !s.success()) {
        Some(format!(
            "Claude CLI exited with {} after {count} finding(s)",
            exit.map(|s| s.to_string()).unwrap_or_default()
        ))
    } else if count == 0 {
        Some("produced no findings".to_string())
    } else {
        None
    };
    if let Some(why) = failure {
        let tail = stderr_buf.lock().map(|s| s.clone()).unwrap_or_default();
        return Err(AppError::Internal(format!(
            "Standards scan {why}. {}",
            tail.chars().take(500).collect::<String>()
        )));
    }

    // A rule the run never reported is filed as `missing` rather than left out:
    // compliance is computed over the persisted set, so a run that reported 10
    // of 22 rules would otherwise read as a complete verdict.
    for (category, rule_key) in unreported_rules(&known_rules, &seen_rules) {
        match repo::create_standard(
            pool,
            project_id,
            Some(scan_id),
            &rule_key,
            &norm(&category, ALLOWED_CATEGORIES, "code_quality"),
            &rule_key,
            "missing",
            "info",
            Some("Not assessed: this scan run did not report the rule."),
            Some("Re-run the standards scan."),
        ) {
            Ok(_) => count += 1,
            Err(e) => tracing::warn!(error = %e, "failed to persist unassessed standard"),
        }
    }

    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scan's command removes the three API-account names even when the
    /// CLI args try to set them, so an exported key can never reach the child
    /// (an explicit removal also beats the inherited parent env).
    #[test]
    fn scan_command_strips_api_auth_even_over_overrides() {
        let cli_args = crate::engine::types::CliArgs {
            command: "claude".into(),
            args: vec![],
            env_overrides: vec![
                ("ANTHROPIC_API_KEY".into(), "sk-poisoned".into()),
                ("ANTHROPIC_AUTH_TOKEN".into(), "tok-poisoned".into()),
                (
                    "ANTHROPIC_BASE_URL".into(),
                    "https://api.example.com".into(),
                ),
                ("PERSONAS_TEST_CONTROL".into(), "1".into()),
            ],
            env_removals: vec![],
            cwd: None,
        };
        let cmd = build_scan_command(&cli_args, ".");
        let env: Vec<(String, Option<String>)> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for key in crate::engine::cli_process::CLI_SUBSCRIPTION_RESERVED_ENV {
            assert!(
                env.contains(&(key.to_string(), None)),
                "{key} must be explicitly removed: {env:?}"
            );
        }
        assert!(
            env.contains(&("PERSONAS_TEST_CONTROL".into(), Some("1".into()))),
            "other overrides still apply"
        );
    }

    #[test]
    fn ruleset_has_the_22_documented_keys() {
        let rules = ruleset_rules(RULESET);
        assert_eq!(rules.len(), 22);
        assert!(rules
            .iter()
            .all(|(c, _)| ALLOWED_CATEGORIES.contains(&c.as_str())));
        assert!(rules.contains(&("precommit".to_string(), "lint.config".to_string())));
    }

    #[test]
    fn invented_and_repeated_rule_keys_are_rejected() {
        let known = ruleset_rules(RULESET);
        let mut seen = Vec::new();
        assert!(accept_rule_key(&known, &mut seen, "docs.readme"));
        assert!(!accept_rule_key(&known, &mut seen, "docs.readme"), "repeat");
        assert!(!accept_rule_key(&known, &mut seen, "made.up"), "invented");
        assert_eq!(seen, vec!["docs.readme".to_string()]);
    }

    #[test]
    fn unreported_rules_are_the_ruleset_minus_the_reported() {
        let known = ruleset_rules(RULESET);
        let seen = vec!["docs.readme".to_string(), "lint.config".to_string()];
        let missing = unreported_rules(&known, &seen);
        assert_eq!(missing.len(), 20);
        assert!(!missing.iter().any(|(_, k)| k == "docs.readme"));
    }
}
