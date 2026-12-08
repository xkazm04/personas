//! Build CLI invocation argv + env for the Claude Code subprocess.

use personas_db::models::Persona;

use personas_core::types::{CliArgs, ModelProfile};

/// Platform-specific command and initial args for invoking the Claude CLI.
/// Delegates to the shared resolver so the spawn can't be shadowed by a broken
/// `claude.cmd` earlier on PATH (see `cli_process::claude_cli_invocation`).
pub(super) fn base_cli_setup() -> (String, Vec<String>) {
    crate::cli_process::claude_cli_invocation()
}

/// Apply provider-specific environment overrides and removals to a CliArgs.
/// Reused by build_cli_args and test_runner.
///
/// Note: Ollama, LiteLLM, and Custom provider paths were removed — Claude Code
/// CLI only supports Anthropic models. See harness-learnings Run #4 for details.
pub fn apply_provider_env(cli_args: &mut CliArgs, profile: &ModelProfile) {
    match profile.provider.as_deref() {
        _ => {
            // Default provider (anthropic) -- no special env needed.
            // Claude Code CLI validates model names against Anthropic's list
            // and does not support OLLAMA_BASE_URL, OPENAI_BASE_URL, etc.
            let _ = (cli_args, profile);
        }
    }
}

/// Default Claude CLI effort level passed by `build_cli_args` when neither
/// the persona nor the model profile specifies one.
///
/// CLI 2.1.94 silently changed the implicit default from `medium` to `high`
/// for API-key, Bedrock, Vertex, Foundry, Team, and Enterprise users —
/// silently increasing cost and latency for personas executions on those
/// tiers. We pin "medium" everywhere so behavior stays deterministic across
/// CLI versions and account tiers; callers (lab, persona settings) can
/// override per-execution via `ModelProfile.effort`.
pub const DEFAULT_EFFORT: &str = "medium";

/// Resolve the effort level for a given model profile, falling back to
/// `DEFAULT_EFFORT` when unset or empty.
pub(super) fn resolve_effort(model_profile: Option<&ModelProfile>) -> String {
    model_profile
        .and_then(|p| p.effort.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_EFFORT)
        .to_string()
}

/// The persona's spawn guardrails: per-run budget cap, turn cap and positive
/// tool roster, resolved to the values that are actually emitted as flags.
///
/// This is the ONE door both spawn shapes pass. Before it existed the fresh
/// builder inlined the three flags and the resume builder emitted none of them,
/// so a resumed run (chat follow-up, healing retry, "continue") ran on Claude
/// Code's full default roster with no turn or spend cap while the run record
/// still said `tool_roster_source = cli_allowlist`. The runner records these
/// SAME fields on `ExecutionConfig`, so the record and the argv cannot disagree.
///
/// A budget on a resumed run is the budget of THIS continuation (operator
/// decision 2026-12-08): the CLI flag is per spawn, and the monthly gate already
/// sums cost per execution row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PersonaGuardrails {
    /// `--max-budget-usd`, only when the persona sets a positive value.
    pub max_budget_usd: Option<f64>,
    /// `--max-turns`, only when the persona sets a positive value.
    pub max_turns: Option<i32>,
    /// `--allowedTools`, only when the persona declares a valid roster
    /// (`resolve_allowed_tools`). `None` = Claude Code's default roster.
    pub allowed_tools: Option<Vec<String>>,
}

impl PersonaGuardrails {
    pub fn resolve(persona: &Persona) -> Self {
        Self {
            max_budget_usd: persona.max_budget_usd.filter(|b| *b > 0.0),
            max_turns: persona.max_turns.filter(|t| *t > 0),
            // Positive tool roster. Undeclared personas are untouched:
            // `resolve_allowed_tools` returns `None` and no flag is emitted, so
            // this is behaviour-preserving by default. The roster's SIZE is
            // recorded on the run (`ExecutionConfig::tool_roster_size`).
            allowed_tools: super::resolve_allowed_tools(persona),
        }
    }

    /// The argv fragment these guardrails put on a spawn.
    pub fn to_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(budget) = self.max_budget_usd {
            args.push("--max-budget-usd".to_string());
            args.push(format!("{budget}"));
        }
        if let Some(turns) = self.max_turns {
            args.push("--max-turns".to_string());
            args.push(format!("{turns}"));
        }
        if let Some(roster) = self.allowed_tools.as_ref() {
            // ONE argv element, so a roster entry cannot split into a flag.
            args.push("--allowedTools".to_string());
            args.push(roster.join(","));
        }
        args
    }

    /// What the run record states about the roster: `cli_allowlist` exactly
    /// when `to_args` emits `--allowedTools`, `cli_default` otherwise.
    pub fn tool_roster_source(&self) -> &'static str {
        if self.allowed_tools.is_some() {
            "cli_allowlist"
        } else {
            "cli_default"
        }
    }
}

/// Build CLI arguments for spawning the Claude CLI process.
///
/// When called without a persona or model profile (both `None`), produces the
/// same result as the former `build_default_cli_args()`.
///
/// This signature is preserved for the 30+ existing call sites. For new
/// call sites that want to inject a W3C `TRACEPARENT` header into the child
/// CLI's env (so personas' trace and the CLI's internal spans can be
/// correlated), use [`build_cli_args_with_trace`] instead.
pub fn build_cli_args(persona: Option<&Persona>, model_profile: Option<&ModelProfile>) -> CliArgs {
    build_cli_args_with_trace(persona, model_profile, None)
}

/// Like [`build_cli_args`], but also injects the W3C `TRACEPARENT` (and
/// optional `TRACESTATE`) env var on the resulting `CliArgs` so the spawned
/// Claude CLI 2.1.110+ participates in the same distributed trace as personas'
/// own span tree. Returns unchanged args when `trace` is `None`.
pub fn build_cli_args_with_trace(
    persona: Option<&Persona>,
    model_profile: Option<&ModelProfile>,
    trace: Option<&personas_core::trace::W3cTraceContext>,
) -> CliArgs {
    let mut cli_args = build_cli_args_inner(persona, model_profile);
    if let Some(t) = trace {
        cli_args
            .env_overrides
            .push(("TRACEPARENT".to_string(), t.traceparent_header()));
        if let Some(state) = t.tracestate_header() {
            cli_args
                .env_overrides
                .push(("TRACESTATE".to_string(), state));
        }
    }
    cli_args
}

/// Internal implementation — body of the former `build_cli_args`. Extracted
/// so [`build_cli_args`] and [`build_cli_args_with_trace`] share the same core
/// without either recursing through the other.
pub(super) fn build_cli_args_inner(
    persona: Option<&Persona>,
    model_profile: Option<&ModelProfile>,
) -> CliArgs {
    let (command, mut args) = base_cli_setup();

    // Base flags: read prompt from stdin, stream-json output, verbose (required by
    // --print + stream-json), skip permissions.
    // NOTE: --verbose causes Claude CLI to emit both JSON events AND plain-text lines.
    // The parser filters out non-JSON lines to prevent duplicate output display.
    args.extend([
        "-p".to_string(),
        "-".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--dangerously-skip-permissions".to_string(),
        // Strip CLI's own dynamic system-prompt sections (git status, cwd, etc.)
        // that are irrelevant to persona executions. Enables cross-user prompt
        // caching on the API side for lower cost. Requires CLI ≥ 2.1.98.
        "--exclude-dynamic-system-prompt-sections".to_string(),
    ]);

    // Effort level — explicit so personas behavior is deterministic across
    // CLI versions and account tiers (see DEFAULT_EFFORT docstring).
    args.push("--effort".to_string());
    args.push(resolve_effort(model_profile));

    // Model override
    if let Some(profile) = model_profile {
        if let Some(ref model) = profile.model {
            if !model.is_empty() {
                args.push("--model".to_string());
                // A superseded id stored anywhere upstream resolves to its
                // successor here, the door every CLI spawn passes.
                args.push(personas_core::model_ids::canonical(model).to_string());
            }
        }
    }

    // Persona-specific flags
    if let Some(persona) = persona {
        // Guardrails: budget cap, turn cap and the positive tool roster. One
        // resolver for the fresh AND the resumed spawn, so the two cannot drift
        // (see `PersonaGuardrails`).
        args.extend(PersonaGuardrails::resolve(persona).to_args());

        // P4 fan-out observability. Without this flag a subagent's own text and
        // thinking never reach stream-json, so the fan-out tree can show THAT a
        // subagent ran and its token usage but not WHAT it did. Scoped to
        // `deep_fanout` personas — a non-fan-out execution spawns no subagents,
        // so the flag would be dead weight, and on a fan-out it meaningfully
        // increases stream volume. The parser attributes the extra lines via
        // `parent_tool_use_id` (`engine/parser.rs::subagent_message`) so they
        // never masquerade as root-agent output. Flag introduced in CLI 2.1.211
        // (`CLAUDE_CODE_FORWARD_SUBAGENT_TEXT` is the env-var equivalent);
        // personas' floor is ≥ 2.1.218, so it is always recognized.
        if super::deep_fanout_enabled(persona) {
            args.push("--forward-subagent-text".to_string());
        }
    }

    let mut cli_args = CliArgs {
        command,
        args,
        env_overrides: Vec::new(),
        env_removals: Vec::new(),
        cwd: None,
    };

    // Provider env
    if let Some(profile) = model_profile {
        apply_provider_env(&mut cli_args, profile);

        // Prompt cache policy: pass as env var for the execution runtime
        if let Some(ref policy) = profile.prompt_cache_policy {
            if policy != "none" && !policy.is_empty() {
                cli_args
                    .env_overrides
                    .push(("PROMPT_CACHE_POLICY".to_string(), policy.clone()));
            }
        }
    }

    cli_args.env_removals.push("CLAUDECODE".to_string());
    cli_args.env_removals.push("CLAUDE_CODE".to_string());
    // Strip DISABLE_PROMPT_CACHING* inherited from the parent shell so personas
    // executions always get prompt caching regardless of user env state. CLI
    // 2.1.108 started warning at startup when these are set; the warning lands
    // on stderr and can confuse log consumers. Keep enumerated — env_remove is
    // exact-match, not prefix.
    cli_args
        .env_removals
        .push("DISABLE_PROMPT_CACHING".to_string());
    cli_args
        .env_removals
        .push("DISABLE_PROMPT_CACHING_1H".to_string());
    cli_args
        .env_removals
        .push("DISABLE_PROMPT_CACHING_5M".to_string());

    // Suppress the CLI's nonessential traffic — no value in headless mode:
    // - Auto-title: the CLI otherwise makes an extra Haiku call to name the
    //   session; personas uses its own session naming.
    // - Terminal title: the CLI emits terminal escape codes that we do not
    //   surface; setting the suppression env removes the extra work.
    // Both are env-gated. Introduced in CLI 2.1.111.
    cli_args.env_overrides.push((
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_string(),
        "1".to_string(),
    ));
    cli_args.env_overrides.push((
        "CLAUDE_CODE_DISABLE_TERMINAL_TITLE".to_string(),
        "1".to_string(),
    ));
    // Block every CLI auto-update path during headless spawns. Personas runs
    // `claude -p` dozens of times per session; a mid-spawn updater adds startup
    // latency and stderr noise. CLI updates are managed out-of-band by the user.
    // Env var introduced in CLI 2.1.118; no-op on older CLIs.
    cli_args
        .env_overrides
        .push(("DISABLE_UPDATES".to_string(), "1".to_string()));
    // Conceal cwd from the CLI's startup banner and internal telemetry. Personas
    // runs each execution in a per-execution directory that may embed GUIDs or
    // temp paths; there is no reason for those to leak into CLI-side logs.
    // Env var introduced in CLI 2.1.119; no-op on older CLIs.
    cli_args
        .env_overrides
        .push(("CLAUDE_CODE_HIDE_CWD".to_string(), "1".to_string()));
    // Hide Claude Code's bundled skills, workflows, and built-in slash commands
    // from the model. Personas injects its own prompt and never relies on CC's
    // bundled skill surface; suppressing it shrinks the per-execution tool/skill
    // surface (lower token cost, more deterministic across CLI versions) and cuts
    // the bundled slash-command/skill scan that made `claude -p` slow on Windows
    // (the 2.1.161→2.1.169 regression). Env var introduced in CLI 2.1.169; no-op
    // on older CLIs. Scoped to the headless `-p` path — Fleet's interactive PTY
    // spawn is unaffected.
    cli_args.env_overrides.push((
        "CLAUDE_CODE_DISABLE_BUNDLED_SKILLS".to_string(),
        "1".to_string(),
    ));

    // Forward persona timeout as API_TIMEOUT_MS so the CLI's inner API request
    // timeout aligns with the persona's outer process-kill deadline. Subtract 5s
    // to give the CLI time to surface the timeout error cleanly before the
    // process is killed. Floor at 10s to avoid misconfigured tiny values.
    // Requires CLI ≥ 2.1.101 (which first honored API_TIMEOUT_MS).
    if let Some(p) = persona {
        if p.timeout_ms > 0 {
            let api_ms = (p.timeout_ms as u64).saturating_sub(5_000).max(10_000);
            cli_args
                .env_overrides
                .push(("API_TIMEOUT_MS".to_string(), api_ms.to_string()));
        }
    }

    cli_args
}

/// Build CLI arguments to resume an existing Claude session.
/// Uses `--resume <id>` instead of `-p -` to continue a prior conversation.
///
/// `model_profile` is the SAME profile the fresh path receives — including a
/// failover candidate's model substitution. Pass `None` only where the caller
/// genuinely has no model decision to carry (the chat/debug resume paths).
pub fn build_resume_cli_args(
    claude_session_id: &str,
    model_profile: Option<&ModelProfile>,
) -> CliArgs {
    build_resume_cli_args_with_trace(claude_session_id, model_profile, None)
}

/// Like [`build_resume_cli_args`], but also injects a W3C `TRACEPARENT` env
/// var so the resumed session stays linked to the originating trace.
pub fn build_resume_cli_args_with_trace(
    claude_session_id: &str,
    model_profile: Option<&ModelProfile>,
    trace: Option<&personas_core::trace::W3cTraceContext>,
) -> CliArgs {
    let mut cli_args = build_resume_cli_args_inner(claude_session_id, model_profile);
    if let Some(t) = trace {
        cli_args
            .env_overrides
            .push(("TRACEPARENT".to_string(), t.traceparent_header()));
        if let Some(state) = t.tracestate_header() {
            cli_args
                .env_overrides
                .push(("TRACESTATE".to_string(), state));
        }
    }
    cli_args
}

pub(super) fn build_resume_cli_args_inner(
    claude_session_id: &str,
    model_profile: Option<&ModelProfile>,
) -> CliArgs {
    let (command, mut args) = base_cli_setup();

    args.extend([
        "--resume".to_string(),
        claude_session_id.to_string(),
        "-p".to_string(),
        "-".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--dangerously-skip-permissions".to_string(),
        "--exclude-dynamic-system-prompt-sections".to_string(),
    ]);

    // Pin effort on resume too — keeps continued sessions on the same effort
    // policy as their initial run regardless of CLI version drift.
    //
    // This comment used to sit above `args.push(DEFAULT_EFFORT.to_string())`,
    // which is the opposite of what it claims: a persona or lab run whose
    // profile asked for `high` was silently downgraded to `medium` the moment
    // it was resumed, and the comment told every reader the pin was working.
    // `resolve_effort` is the same resolver the fresh path uses, so the two
    // paths now cannot disagree.
    args.push("--effort".to_string());
    args.push(resolve_effort(model_profile));

    // Model — the decision the resume path used to discard. The runner computes
    // a candidate profile per failover rung (`runner/mod.rs`, the failover
    // loop) and, before this, handed the resume builder nothing, so a resumed
    // run reverted to the CLI's account default no matter what personas had
    // decided — and personas only learned what served afterwards, from
    // `system/init`. Same shape as the fresh path's model block, deliberately:
    // an empty string is not a model and emits no flag.
    //
    // `--max-budget-usd`, `--max-turns` and `--allowedTools` come off the
    // PERSONA, not the profile, so this profile-only builder cannot emit them:
    // a persona run's resume adds `PersonaGuardrails::to_args()` on top, in
    // the runner's resume branch (`runner/mod.rs::persona_resume_cli_args`),
    // the one production caller of the provider's resume builder.
    if let Some(profile) = model_profile {
        if let Some(ref model) = profile.model {
            if !model.is_empty() {
                args.push("--model".to_string());
                // A superseded id stored anywhere upstream resolves to its
                // successor here, the door every CLI spawn passes.
                args.push(personas_core::model_ids::canonical(model).to_string());
            }
        }
    }

    CliArgs {
        command,
        args,
        env_overrides: vec![
            // Suppress nonessential CLI traffic on resume too — see the matching
            // block in `build_cli_args`. Keeps resumed sessions on the same
            // privacy-positive defaults as fresh runs.
            (
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_string(),
                "1".to_string(),
            ),
            (
                "CLAUDE_CODE_DISABLE_TERMINAL_TITLE".to_string(),
                "1".to_string(),
            ),
            // Parity with fresh runs — see the matching block in `build_cli_args`.
            ("DISABLE_UPDATES".to_string(), "1".to_string()),
            ("CLAUDE_CODE_HIDE_CWD".to_string(), "1".to_string()),
            // Parity with build_cli_args — hide CC's bundled skill/workflow/
            // slash-command surface from resumed sessions too.
            (
                "CLAUDE_CODE_DISABLE_BUNDLED_SKILLS".to_string(),
                "1".to_string(),
            ),
        ],
        env_removals: vec![
            "CLAUDECODE".to_string(),
            "CLAUDE_CODE".to_string(),
            "DISABLE_PROMPT_CACHING".to_string(),
            "DISABLE_PROMPT_CACHING_1H".to_string(),
            "DISABLE_PROMPT_CACHING_5M".to_string(),
        ],
        cwd: None,
    }
}
