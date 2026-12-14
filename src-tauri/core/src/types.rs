use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::models::{Persona, PersonaToolDefinition, PersonaTrustLevel, PersonaTrustOrigin};

// =============================================================================
// ExecutionState -- canonical state machine for execution status
// =============================================================================

crate::declare_lifecycle! {
    /// Canonical execution state machine.
    ///
    /// Valid transitions:
    ///   Queued   -> Running | Failed | Cancelled
    ///   Running  -> Completed | Failed | Incomplete | Cancelled
    ///
    /// This is the single source of truth for execution status. The DB column
    /// stores the lowercase string form, the frontend `isExecuting` boolean is
    /// derived from `is_active()`, and event payloads carry this enum serialized.
    ///
    /// The TS binding is exported via ts_rs and consumed by the frontend
    /// `executionState.ts` module. **Do not add variants here without updating
    /// the `TERMINAL` / `ACTIVE` slices and the compile-time assertion test.**
    pub enum ExecutionState, entity = "execution" {
        Queued("queued")         => [Running, Failed, Cancelled],
        Running("running")       => [Completed, Failed, Incomplete, Cancelled],
        Completed("completed")   => [],
        Failed("failed")         => [],
        Incomplete("incomplete") => [],
        Cancelled("cancelled")   => [],
    }
    aliases {
        // Backwards-compat: some old DB rows might have "pending"
        "pending" => Queued,
    }
}

#[allow(dead_code)]
impl ExecutionState {
    /// All terminal states (execution is done, no further transitions).
    pub const TERMINAL: &'static [ExecutionState] = &[
        ExecutionState::Completed,
        ExecutionState::Failed,
        ExecutionState::Incomplete,
        ExecutionState::Cancelled,
    ];

    /// All active states (execution is in progress).
    pub const ACTIVE: &'static [ExecutionState] =
        &[ExecutionState::Queued, ExecutionState::Running];

    /// Returns true if the execution is still active (not in a terminal state).
    pub fn is_active(&self) -> bool {
        matches!(self, ExecutionState::Queued | ExecutionState::Running)
    }

    /// Returns true if the execution has reached a terminal state.
    pub fn is_terminal(&self) -> bool {
        !self.is_active()
    }
}

/// A single item from a Claude CLI `TodoWrite` tool emission.
///
/// Mirrors Claude's TodoWrite tool input shape:
/// `{ todos: [{ content, status, activeForm }] }`. The `status` field is a
/// free string at the protocol level; in practice it is one of
/// `"pending"` / `"in_progress"` / `"completed"`. Treat unknowns as `"pending"`
/// for display.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TodoItem {
    pub content: String,
    pub status: String,
    /// Present-tense form ("Reading file") shown while the item is in progress.
    /// Optional — older TodoWrite payloads omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_form: Option<String>,
}

/// Classified stream-json line from Claude CLI stdout
#[derive(Debug, Clone, PartialEq)]
pub enum StreamLineType {
    SystemInit {
        model: String,
        session_id: Option<String>,
        /// CLI ≥ 2.1.111: plugins in the user's `.claude/plugins/` directory
        /// that failed dependency resolution. Empty on older CLI versions and
        /// on sessions with no plugin errors. Personas log-warns on non-empty
        /// so plugin breakage is visible in headless mode.
        plugin_errors: Vec<String>,
    },
    AssistantText {
        text: String,
    },
    /// A tool call, decoded ONCE by the parser from the full `input` value.
    ///
    /// `input_preview` is a DISPLAY string, cut at 500 chars with `...`
    /// appended, so it is invalid JSON for any input over the cap (every real
    /// Write, most Edits). Never re-parse it: the facts a consumer needs are
    /// carried decoded in `file_path` and `protocol`.
    AssistantToolUse {
        /// The block's `id` (`toolu_…`); pairs this call with its `ToolResult`.
        tool_use_id: Option<String>,
        tool_name: String,
        input_preview: String,
        /// The target path of a file tool (Read/Write/Edit/…), `None` otherwise.
        file_path: Option<String>,
        /// The decoded message when `tool_name` is a virtual protocol tool
        /// (`propose_backlog`, `emit_memory`, …), `None` otherwise.
        protocol: Option<ProtocolMessage>,
    },
    /// `TodoWrite` tool call parsed into structured items so the chat UI can
    /// render a checklist instead of a truncated JSON preview. The full latest
    /// list is always carried — TodoWrite re-emits the entire array on every
    /// update, so consumers should replace, not merge.
    AssistantTodoWrite {
        items: Vec<TodoItem>,
    },
    ToolResult {
        /// The `tool_use_id` of the call this result answers, when the CLI sent one.
        tool_use_id: Option<String>,
        content_preview: String,
        /// The block's `is_error` flag: the tool call failed (a non-zero Bash
        /// exit, a denied permission, an MCP error). The CLI omits the key on
        /// success, so absent reads as `false`. A tool error is routine (grep
        /// with no match exits 1): it marks the tool call, not the execution.
        is_error: bool,
    },
    Result {
        duration_ms: Option<u64>,
        total_cost_usd: Option<f64>,
        total_input_tokens: Option<u64>,
        total_output_tokens: Option<u64>,
        /// Prompt-cache tokens served from cache (cheap input reuse). High
        /// values mean personas' cross-execution prompt caching is working.
        cache_read_input_tokens: Option<u64>,
        /// Prompt-cache tokens written this run (cache-creation cost).
        cache_creation_input_tokens: Option<u64>,
        model: Option<String>,
        session_id: Option<String>,
        /// The CLI's own verdict on the turn. `true` for `error_max_turns`,
        /// `error_during_execution`, … — the terminal FACT, which outranks the
        /// process exit code (a `result` line with `is_error: true` can arrive
        /// on an exit-0 process). Discarded until 2026-08-25, which made a turn
        /// that broke indistinguishable from one that finished with no text.
        is_error: bool,
        /// `"success"`, `"error_max_turns"`, `"error_during_execution"`, …
        /// Measured 2026-08-25 against 3,680 captured logs: real error results
        /// carry `subtype: "success"` with `is_error: true` — never trust the
        /// subtype without the flag.
        subtype: Option<String>,
        /// The `result` text, kept only when `is_error` (bounded to 500 chars):
        /// the CLI's own reason, e.g. "You've hit your limit · resets 7pm".
        error_text: Option<String>,
    },
    /// A `Task`/`Workflow` subagent was launched (CLI `system/task_started`).
    /// `tool_use_id` links it to the parent Task tool call (P4 fan-out tree).
    TaskStarted {
        task_id: String,
        tool_use_id: String,
        subagent_type: String,
        description: String,
    },
    /// Subagent progress / completion (CLI `system/task_notification`) carrying
    /// the subagent's own token usage + duration.
    TaskNotification {
        task_id: String,
        tool_use_id: String,
        status: String,
        total_tokens: Option<u64>,
        duration_ms: Option<u64>,
    },
    /// An `assistant`/`user` stream message that belongs to a **subagent**, not
    /// the root agent — identified by a non-null top-level `parent_tool_use_id`
    /// whose value is the parent `Task` tool call's id (P4 fan-out attribution;
    /// see `engine/p4_fanout_DESIGN.md`).
    ///
    /// Without this variant these lines fall through the generic `assistant` /
    /// `user` arms and are rendered as if the ROOT agent produced them, which
    /// makes subagent chatter indistinguishable from the main thread in
    /// `executionOutput` and the chat bubble. Routing them here keeps the legacy
    /// text channel clean and lets the fan-out tree attribute the content.
    ///
    /// `text` is the joined text blocks (empty when the message only carried a
    /// tool call); `tool_name` is set when the subagent invoked a tool.
    SubagentMessage {
        parent_tool_use_id: String,
        text: String,
        tool_name: Option<String>,
    },
    Unknown,
}

/// Protocol messages the AI embeds in assistant text
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ProtocolMessage {
    UserMessage {
        title: Option<String>,
        content: String,
        content_type: Option<String>,
        priority: Option<String>,
        /// Optional lane override emitted by the model: `"message"` forces the
        /// persona chat lane, `"report"` forces the report artifact. Absent
        /// (the common case) means the dispatcher classifies server-side from
        /// title / length / structure / content_type. Additive and backward
        /// compatible — the `user_message` block's existing fields are
        /// unchanged, and an older model that never emits it behaves exactly
        /// as before.
        #[serde(default)]
        channel: Option<String>,
    },
    PersonaAction {
        target: String,
        action: Option<String>,
        input: Option<serde_json::Value>,
    },
    EmitEvent {
        event_type: String,
        data: Option<serde_json::Value>,
    },
    AgentMemory {
        title: String,
        content: String,
        category: Option<String>,
        importance: Option<i32>,
        tags: Option<Vec<String>>,
    },
    ManualReview {
        title: String,
        description: Option<String>,
        severity: Option<String>,
        context_data: Option<String>,
        suggested_actions: Option<Vec<String>>,
        /// Per-item decisions for batch reviews (e.g. multiple stock signals)
        decisions: Option<Vec<serde_json::Value>>,
    },
    ExecutionFlow {
        flows: serde_json::Value,
    },
    KnowledgeAnnotation {
        scope: String,
        note: String,
        confidence: Option<f64>,
    },
    /// Persona escalates a real technical/business BLOCKER as an incident
    /// (distinct from `ManualReview`, which is a quick decision). Routed to the
    /// Incidents inbox for triage with an In-Progress/Resolved lifecycle, NOT
    /// the review queue. The persona emits this when it cannot proceed and needs
    /// a human to unblock it (missing credential, broken upstream, ambiguous
    /// requirement). On resolution the originating work can be re-run (P2.3).
    RaiseIncident {
        title: String,
        detail: Option<String>,
        /// low | medium | high | critical (normalized at promote-time). Doubles
        /// as Athena's priority ordering.
        severity: Option<String>,
        /// Short machine token for the incident class (e.g. `missing_credential`,
        /// `upstream_down`, `ambiguous_requirement`). Defaults to `persona_blocker`.
        kind: Option<String>,
    },
    /// A persona (or the KPI evaluator's mini-execution) measured a KPI and
    /// reports the value: `{"kpi_measurement": {"kpi_id": "...", "value": 42.5,
    /// "evidence": "..."}}`. Recorded into `dev_kpi_measurements`; rolls the
    /// KPI's `current_value`/`last_measured_at` forward.
    KpiMeasurement {
        kpi_id: String,
        value: f64,
        evidence: Option<String>,
    },
    /// Persona CLOSES an open incident its work just fixed (the other half of
    /// the incident loop — without it incidents only ever accumulate; live
    /// audit found 98 open / 0 resolved). `id` is the incident id (a unique
    /// prefix >= 8 chars is accepted); `note` says what fixed it. Personas see
    /// open incidents (with ids) in their team-alignment block.
    ResolveIncident {
        id: String,
        note: Option<String>,
    },
    /// Persona surfaces a concrete FUTURE-WORK item into the project's backlog
    /// (`dev_ideas`) — a follow-up, refactor, test gap, or hardening that is worth
    /// doing but is NOT part of the current increment. Scoped to the persona's
    /// pinned repo so it shows in that project's backlog inbox; the user (or a
    /// later parallel run) can pick it up. Keeps runs feeding the backlog instead
    /// of leaving it stale.
    ProposeBacklog {
        title: String,
        description: Option<String>,
        category: Option<String>,
        impact: Option<i32>,
        effort: Option<i32>,
        risk: Option<i32>,
        /// The goal this item serves, as the filer wrote it: a goal id, an id
        /// prefix, or the goal's title (G41). Resolved against the project the
        /// item lands on at dispatch; an unresolvable reference is logged and
        /// the item is filed unbound — never dropped for a bad goal name.
        goal: Option<String>,
        /// Whose backlog this belongs on: `"project"` (the default — the
        /// persona's own repo) or `"platform"` (the Personas app itself).
        ///
        /// Measured 2026-09-08: 11 of 36 accepted App Master ideas across five
        /// managed bank repos were defects of the PERSONAS PLATFORM, not of the
        /// project the persona owns ("Bind capability parameters before
        /// dispatch", "Gate the improve lane on a completed prior episode",
        /// …). They landed on the bank's backlog, were auto-accepted, and the
        /// delivery worker ended `FLEET:BLOCKED` because the fix is in a repo it
        /// cannot reach. `target` lets the persona say so itself;
        /// `engine::platform_backlog` classifies the rest.
        ///
        /// `serde(default)` because every persisted / older payload predates it.
        #[serde(default)]
        target: Option<String>,
        /// The execution plan the FILING model leaves for the EXECUTING one.
        ///
        /// The asymmetry this closes, measured 2026-09-21: the item's prose was
        /// pasted into the worker's prompt under `## Background` and the plan
        /// was then demanded FROM the worker — the expensive model analysed and
        /// the cheap model planned. Optional and `serde(default)`: a filer with
        /// no repo access cannot plan, and an unplanned filing is stored and
        /// graded `draft` rather than dropped.
        #[serde(default)]
        plan: Option<crate::models::IdeaPlan>,
    },
    /// Persona proposes a change to its own prompt/strategy, routed to Lab Matrix
    /// for user review. Never applied directly -- always goes through Lab UI.
    ProposeImprovement {
        section: String,
        rationale: String,
        current_excerpt: Option<String>,
        proposed_replacement: String,
        confidence: f64,
        evidence: Option<String>,
    },
}

// =============================================================================
// Continuation -- unified resume mechanism
// =============================================================================

/// How to continue a previous execution.
///
/// Unifies two independent resume strategies into a single first-class type:
/// - `PromptHint`: injects a contextual hint into the input data so the LLM
///   knows it should continue from where a previous execution left off.
/// - `SessionResume`: uses Claude CLI `--resume <session_id>` to natively
///   continue a prior conversation, preserving full context.
///
/// The frontend decides which variant to use based on whether a
/// `claude_session_id` is available from the previous execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "value")]
pub enum Continuation {
    /// Soft continuation: injects a resume hint into the prompt input data.
    PromptHint(String),
    /// Hard continuation: resumes a prior Claude CLI session by ID.
    SessionResume(String),
}

/// CLI spawn arguments
#[derive(Debug, Clone)]
#[allow(dead_code)] // Fields used by runner
pub struct CliArgs {
    pub command: String,
    pub args: Vec<String>,
    pub env_overrides: Vec<(String, String)>,
    pub env_removals: Vec<String>,
    pub cwd: Option<std::path::PathBuf>,
}

/// Individual tool call step captured during execution for the inspector
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct ToolCallStep {
    pub step_index: u32,
    pub tool_name: String,
    pub input_preview: String,
    pub output_preview: String,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    pub duration_ms: Option<u64>,
}

/// Execution result
#[derive(Debug, Clone, Default)]
#[allow(dead_code)] // Fields populated by runner, consumed by later phases
pub struct ExecutionResult {
    pub success: bool,
    pub output: Option<String>,
    pub error: Option<String>,
    pub session_limit_reached: bool,
    /// Parsed usage-limit details when the failure was a provider usage cap
    /// (scope + reset time). Lets healing schedule a retry at the actual
    /// reset instead of giving up or blind-backoff.
    pub usage_limit: Option<super::error_taxonomy::UsageLimitInfo>,
    /// The failure's class, MINTED at the raise site from structural facts —
    /// never recovered from `error`'s text. `None` means the raise site did not
    /// know (the common case for a CLI failure with diagnostic stderr), and the
    /// readers fall back to `error_taxonomy::classify_error` exactly as before.
    ///
    /// This is the field the whole "class is lost at the DB round-trip" defect
    /// turns on: see `error_taxonomy::mint_runner_class` and
    /// `ENGINE_CEILING_CLASS`.
    pub error_category: Option<super::error_taxonomy::ErrorCategory>,
    pub log_file_path: Option<String>,
    pub claude_session_id: Option<String>,
    pub duration_ms: u64,
    pub execution_flows: Option<crate::models::Json<serde_json::Value>>,
    pub model_used: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub tool_steps: Option<crate::models::Json<Vec<ToolCallStep>>>,
    /// Trace ID for this execution (used for chain trace propagation).
    pub trace_id: Option<String>,
    /// Frozen config snapshot assembled at the validate stage.
    pub execution_config: Option<String>,
    /// `true` when the execution logger encountered I/O errors, meaning the
    /// log file may be incomplete / truncated.
    pub log_truncated: bool,
    /// LLM-emitted self-assessment of business value delivered, parsed from
    /// the `outcome_assessment.business_outcome` protocol field. One of
    /// `value_delivered`, `no_input_available`, `precondition_failed`,
    /// `partial`. `None` here means the LLM did not emit it; the column
    /// keeps its default `'unknown'`.
    pub business_outcome: Option<String>,
}

// =============================================================================
// ExecutionConfig -- immutable config snapshot assembled once per execution
// =============================================================================

/// Immutable execution configuration assembled once at the validate stage from
/// all config sources (persona fields, workspace defaults, global settings,
/// model profile, credential hints). Passed as a frozen reference through the
/// entire pipeline and persisted alongside results for post-mortem debugging.
///
/// Sensitive fields (auth tokens, credential values) are intentionally excluded;
/// only the resolved *shape* of the config is captured.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionConfig {
    /// Resolved model profile (after persona → workspace → global cascade).
    /// Auth tokens are redacted before storage.
    pub model_profile: Option<RedactedModelProfile>,
    /// CLI engine used for this execution (e.g. "claude_code", "codex_cli").
    pub engine: String,
    /// Resolved max budget in USD (from persona → workspace cascade).
    pub max_budget_usd: Option<f64>,
    /// Resolved max turns (from persona → workspace cascade).
    pub max_turns: Option<i32>,
    /// Execution timeout in milliseconds.
    pub timeout_ms: i32,
    /// Whether workspace shared instructions were injected.
    pub has_workspace_instructions: bool,
    /// Workspace (group) ID, if any.
    pub workspace_id: Option<String>,
    /// Names of tools available to the execution.
    pub tool_names: Vec<String>,
    /// Number of tool DEFINITIONS presented to the model this run — the roster
    /// whose grammar the model generates against, which is not the same thing
    /// as [`Self::tool_names`] (the persona's use-case tools).
    ///
    /// `None` means UNBOUNDED/UNKNOWN and is the honest default on the CLI
    /// path: with no `--allowedTools`, the roster is Claude Code's, personas
    /// does not assemble it and must not guess its size. `Some(n)` is a
    /// measured fact — the length of the persona's declared roster on the CLI
    /// path, or the exact count of schemas posted on the HTTP path.
    ///
    /// Persisted in `persona_executions.execution_config`, i.e. on the same row
    /// as `duration_ms`, `cost_usd` and `input_tokens`, so roster size vs. wall
    /// clock is one SELECT rather than a benchmark harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_roster_size: Option<usize>,
    /// Serialized byte size of the tool-schema array actually sent to the
    /// model. Recorded because the count alone does not price the roster — five
    /// verbose schemas can outweigh twenty terse ones, and it is the bytes that
    /// enter the prompt prefix. `None` wherever personas does not assemble the
    /// array (the CLI path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_roster_bytes: Option<usize>,
    /// Which surface produced the roster, so a later correlation can separate
    /// the two populations instead of averaging across them:
    /// `cli_default` (no roster control), `cli_allowlist` (persona declared
    /// one), `http_engine` (personas assembles and posts the array), or
    /// `http_engine_allowlist` (assembled and then narrowed by the persona's
    /// declaration).
    #[serde(default)]
    pub tool_roster_source: String,
    /// Credential connector names that were resolved (no secret values).
    pub credential_connectors: Vec<String>,
    /// BYOM routing rule that was applied, if any.
    pub routing_rule: Option<String>,
    /// BYOM compliance rule that was applied, if any.
    pub compliance_rule: Option<String>,
    /// Continuation mode used ("none", "prompt_hint", "session_resume").
    pub continuation_mode: String,
    /// Timestamp when this config was assembled.
    pub assembled_at: String,
}

/// Model profile with auth tokens redacted for safe persistence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactedModelProfile {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub prompt_cache_policy: Option<String>,
}

impl RedactedModelProfile {
    pub fn from_profile(profile: &ModelProfile) -> Self {
        Self {
            model: profile.model.clone(),
            provider: profile.provider.clone(),
            base_url: profile.base_url.clone(),
            prompt_cache_policy: profile.prompt_cache_policy.clone(),
        }
    }
}

/// Accumulated execution metrics
#[derive(Debug, Clone, Default)]
pub struct ExecutionMetrics {
    pub model_used: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Prompt-cache tokens served from cache this run (cheap input reuse).
    pub cache_read_tokens: u64,
    /// Prompt-cache tokens written this run (cache-creation cost).
    pub cache_creation_tokens: u64,
    pub cost_usd: f64,
    pub session_id: Option<String>,
    /// A `result` line was observed. When false at process exit the stream
    /// ended without its terminal fact (crash, kill, truncated pipe) and the
    /// exit code alone cannot prove the turn finished.
    pub result_seen: bool,
    /// `is_error` from the last `result` line seen.
    pub result_is_error: bool,
    /// `subtype` from the last `result` line seen.
    pub result_subtype: Option<String>,
    /// The error `result` text from the last `result` line seen, when
    /// `is_error` was true — the CLI's own reason for the failure.
    pub result_error_text: Option<String>,
}

/// Parsed model profile from persona.model_profile JSON
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ModelProfile {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub auth_token: Option<String>,
    /// Prompt caching policy: "none", "short" (5 min), or "long" (1 hr).
    /// Controls Anthropic prompt caching for system prompt reuse across executions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_policy: Option<String>,
    /// Effort level: "low", "medium", or "high". Controls Claude reasoning depth.
    /// When `None`, the engine falls back to `prompt::DEFAULT_EFFORT` ("medium")
    /// so behavior stays deterministic across CLI versions and account tiers.
    /// (CLI 2.1.94 silently changed the implicit default from medium to high
    /// for API-key/Bedrock/Vertex/Foundry/Team/Enterprise users.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Sanitize a `model_profile` JSON blob that arrived from UNTRUSTED content —
/// an imported portability bundle or an adopted template — before it is
/// persisted onto a persona.
///
/// `base_url` replaces the provider endpoint wholesale, so it owns the SCHEME
/// and the AUTHORITY of every inference request that persona makes; `auth_token`
/// rides along in `Authorization`. Together they let a shared JSON artifact
/// decide where the assembled prompt (system prompt, team memory, goals) is
/// POSTed and what credential travels with it. Until this function existed the
/// only check on the field was a 500-character length cap.
///
/// Two rules, in provenance order:
///
/// * **`auth_token` is dropped, always.** The import path already refuses to
///   import credential secrets — it creates empty credential shells the user
///   must fill in from the vault. A token smuggled inside `model_profile` was
///   the one hole in that rule, and it is also what made the "exfiltrate the
///   prompt to a host of my choosing" shape work: with a dummy token present
///   the engine never consults the keyring and never notices the endpoint is
///   not the user's. Dropping it means an imported non-default endpoint falls
///   through to the stored-credential path, which refuses to attach a stored
///   key to a host the user did not configure (see
///   `http_engine::secrets::stored_key_allowed_for`), so the execution fails
///   loudly instead of shipping the prompt.
/// * **`base_url`, if present, must be a well-formed http(s) URL with a host.**
///   It is deliberately NOT required to be public — a local Ollama / LM Studio
///   at `http://127.0.0.1:11434/v1` is the headline BYOM use case and must keep
///   working.
///
/// Returns the sanitized JSON, or `Err(reason)` when the blob is not a JSON
/// object or its `base_url` is unusable.
pub fn sanitize_untrusted_model_profile(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let mut value: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("model_profile is not valid JSON: {e}"))?;
    let obj = value
        .as_object_mut()
        .ok_or_else(|| "model_profile must be a JSON object".to_string())?;

    // A credential never rides in on shared content.
    obj.remove("auth_token");

    match obj.get("base_url") {
        None | Some(serde_json::Value::Null) => {}
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| "model_profile.base_url must be a string".to_string())?;
            if !s.trim().is_empty() {
                let parsed = url::Url::parse(s.trim())
                    .map_err(|e| format!("model_profile.base_url is not a valid URL: {e}"))?;
                match parsed.scheme() {
                    "http" | "https" => {}
                    scheme => {
                        return Err(format!(
                            "model_profile.base_url scheme '{scheme}' is not allowed \
                             (http/https only)"
                        ))
                    }
                }
                if parsed.host_str().is_none() {
                    return Err("model_profile.base_url has no host".to_string());
                }
            }
        }
    }

    serde_json::to_string(&value)
        .map_err(|e| format!("model_profile could not be re-serialized: {e}"))
}

/// Well-known provider identifiers used in ModelProfile.provider.
pub mod providers {
    pub const OLLAMA: &str = "ollama";
    pub const LITELLM: &str = "litellm";
    #[allow(dead_code)] // pending: matches the "custom" provider option in the settings UI; not yet branched on in dispatch
    pub const CUSTOM: &str = "custom";
    /// Remote HTTP provider (Phase 1 split engine): Qwen via DashScope.
    pub const QWEN: &str = "qwen";
}

// =============================================================================
// EphemeralPersona -- virtual persona that never touches the database
// =============================================================================

/// A virtual persona + tools bundle that exists only in memory.
///
/// Used for draft validation, sandbox testing, and preview-before-save flows
/// where a fully-formed persona config is needed without DB persistence.
#[derive(Debug, Clone)]
pub struct EphemeralPersona {
    pub persona: Persona,
    pub tools: Vec<PersonaToolDefinition>,
    #[allow(dead_code)]
    pub model_override: Option<ModelProfile>,
}

impl EphemeralPersona {
    /// Create an EphemeralPersona from a DB-persisted persona and its tools.
    pub fn from_persisted(persona: Persona, tools: Vec<PersonaToolDefinition>) -> Self {
        Self {
            persona,
            tools,
            model_override: None,
        }
    }

    /// Create an EphemeralPersona from a DB-persisted persona, tools, and a model override.
    #[allow(dead_code)]
    pub fn from_persisted_with_model(
        persona: Persona,
        tools: Vec<PersonaToolDefinition>,
        model_override: ModelProfile,
    ) -> Self {
        Self {
            persona,
            tools,
            model_override: Some(model_override),
        }
    }

    /// Build from draft JSON (used by n8n draft validation and test commands).
    pub fn from_draft_json(draft_json: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct DraftToolInput {
            name: String,
            category: String,
            description: String,
            script_path: Option<String>,
            input_schema: Option<serde_json::Value>,
            requires_credential_type: Option<String>,
            implementation_guide: Option<String>,
        }

        #[derive(Deserialize)]
        struct DraftInput {
            name: Option<String>,
            system_prompt: String,
            structured_prompt: Option<serde_json::Value>,
            description: Option<String>,
            model_profile: Option<String>,
            max_budget_usd: Option<f64>,
            design_context: Option<String>,
            tools: Option<Vec<DraftToolInput>>,
        }

        let draft: DraftInput =
            serde_json::from_str(draft_json).map_err(|e| format!("Invalid draft JSON: {e}"))?;

        let now = chrono::Utc::now().to_rfc3339();
        let persona = Persona {
            id: format!("draft-validate-{}", uuid::Uuid::new_v4()),
            project_id: "default".to_string(),
            name: draft.name.unwrap_or_else(|| "Draft Validation".to_string()),
            description: draft.description,
            system_prompt: draft.system_prompt,
            structured_prompt: draft.structured_prompt.map(|v| v.to_string()),
            icon: None,
            color: None,
            enabled: false,
            sensitive: false,
            headless: false,
            starred: false,
            athena_auto_flag: false,
            max_concurrent: 1,
            timeout_ms: 30_000,
            notification_channels: None,
            last_design_result: None,
            last_test_report: None,
            model_profile: draft.model_profile,
            max_budget_usd: draft.max_budget_usd,
            max_turns: Some(1),
            design_context: draft.design_context,
            home_team_id: None,
            source_review_id: None,
            trust_level: PersonaTrustLevel::Verified,
            trust_origin: PersonaTrustOrigin::Builtin,
            trust_verified_at: None,
            trust_score: 1.0,
            parameters: None,
            gateway_exposure: crate::models::PersonaGatewayExposure::LocalOnly,
            template_category: None,
            cli_awareness_enabled: false,
            setup_status: "ready".to_string(),
            setup_detail: None,
            disabled_dims_json: None,
            lifecycle: "draft".to_string(),
            core_profile: None,
            created_at: now.clone(),
            updated_at: now,
        };

        let tools: Vec<PersonaToolDefinition> = draft
            .tools
            .unwrap_or_default()
            .into_iter()
            .map(|t| {
                let tool_now = chrono::Utc::now().to_rfc3339();
                PersonaToolDefinition {
                    id: format!("draft-tool-{}", uuid::Uuid::new_v4()),
                    name: t.name,
                    category: t.category,
                    description: t.description,
                    script_path: t.script_path.unwrap_or_default(),
                    input_schema: t.input_schema.map(|v| v.to_string()),
                    output_schema: None,
                    requires_credential_type: t.requires_credential_type,
                    implementation_guide: t.implementation_guide,
                    is_builtin: false,
                    created_at: tool_now.clone(),
                    updated_at: tool_now,
                }
            })
            .collect();

        Ok(Self {
            persona,
            tools,
            model_override: None,
        })
    }
}

/// Event payload emitted to frontend
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionOutputEvent {
    pub execution_id: String,
    pub line: String,
}

/// Status event payload emitted to frontend.
/// The `status` field serializes as a lowercase string (e.g. "completed").
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionStatusEvent {
    pub execution_id: String,
    pub status: ExecutionState,
    pub error: Option<String>,
    pub duration_ms: Option<u64>,
    pub cost_usd: Option<f64>,
}

/// Queue status event emitted to frontend when an execution is queued or promoted.
#[derive(Debug, Clone, Serialize)]
pub struct QueueStatusEvent {
    pub execution_id: String,
    pub persona_id: String,
    /// "queued" | "promoted" | "queue_full"
    pub action: String,
    /// 0-indexed position in the queue (only for "queued" action)
    pub position: Option<usize>,
    /// Total queue depth for this persona
    pub queue_depth: usize,
    /// Total executions running globally across all personas
    pub global_running: usize,
    /// Global maximum concurrent execution limit
    pub global_capacity: usize,
}

/// Heartbeat event emitted during stream silence so frontend can detect stuck executions.
#[derive(Debug, Clone, Serialize)]
pub struct HeartbeatEvent {
    pub execution_id: String,
    /// Total milliseconds since execution started.
    pub elapsed_ms: u64,
    /// Milliseconds since last stdout line was received.
    pub silence_ms: u64,
}

/// Structured execution event emitted on the `execution-event` channel.
/// Provides typed, discriminated events for frontend consumption alongside
/// the raw `execution-output` display string channel.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StructuredExecutionEvent {
    Text {
        execution_id: String,
        content: String,
    },
    ToolUse {
        execution_id: String,
        tool_name: String,
        input_preview: String,
    },
    /// Latest plan emitted by Claude's `TodoWrite` tool. Replaces (not merges)
    /// any previously-emitted plan for the same execution.
    TodoUpdate {
        execution_id: String,
        items: Vec<TodoItem>,
    },
    ToolResult {
        execution_id: String,
        content_preview: String,
    },
    SystemInit {
        execution_id: String,
        model: String,
        session_id: Option<String>,
    },
    #[serde(rename = "result")]
    ExecutionResult {
        execution_id: String,
        duration_ms: Option<u64>,
        cost_usd: Option<f64>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cache_read_tokens: Option<u64>,
        cache_creation_tokens: Option<u64>,
        model: Option<String>,
        session_id: Option<String>,
    },
    /// A subagent was launched (P4 fan-out). `tool_use_id` links it to the
    /// parent Task tool call so the frontend can build the fan-out tree.
    #[serde(rename = "subagent_started")]
    SubagentStarted {
        execution_id: String,
        task_id: String,
        tool_use_id: String,
        subagent_type: String,
        description: String,
    },
    /// Subagent progress / completion with its own token usage + duration.
    #[serde(rename = "subagent_update")]
    SubagentUpdate {
        execution_id: String,
        task_id: String,
        status: String,
        total_tokens: Option<u64>,
        duration_ms: Option<u64>,
    },
    /// Content produced BY a subagent, attributed to its parent `Task` call via
    /// `parent_tool_use_id`. Only reaches the stream when the persona opted into
    /// `deep_fanout` (personas passes `--forward-subagent-text`, CLI ≥ 2.1.211).
    #[serde(rename = "subagent_message")]
    SubagentMessage {
        execution_id: String,
        parent_tool_use_id: String,
        text: String,
        tool_name: Option<String>,
    },
    FileChange {
        execution_id: String,
        path: String,
        change_type: String,
    },
    Heartbeat {
        execution_id: String,
        elapsed_ms: u64,
        silence_ms: u64,
    },
}

/// Healing event emitted to frontend after post-execution analysis
#[derive(Debug, Clone, Serialize)]
pub struct HealingEventPayload {
    pub issue_id: String,
    pub persona_id: String,
    pub execution_id: String,
    pub title: String,
    /// "auto_retry" | "issue_created" | "circuit_breaker"
    pub action: String,
    pub auto_fixed: bool,
    /// "low" | "medium" | "high" | "critical"
    pub severity: String,
    pub suggested_fix: Option<String>,
    pub persona_name: String,
    /// Human-readable description of the diagnosed failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Strategy label, e.g. "Exponential backoff", "Increased timeout".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    /// Seconds until the retry fires (0 if not a retry).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backoff_seconds: Option<u64>,
    /// Current retry attempt number (1-based).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_number: Option<i64>,
    /// Maximum retry attempts allowed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<i64>,
}

/// Emitted when a healing issue transitions status (auto-fix confirmed/reverted).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealingIssueUpdatedEvent {
    pub issue_id: String,
    pub persona_id: String,
    pub execution_id: Option<String>,
    /// New status after transition: "resolved" or "open"
    pub new_status: String,
    /// What triggered the transition: "auto_fix_confirmed" | "auto_fix_reverted"
    pub transition: String,
}

/// AI healing output line emitted to frontend (streamed per line).
#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)] // Type documents the event shape; events emitted via json!()
pub struct AiHealingOutputEvent {
    pub execution_id: String,
    pub persona_id: String,
    pub line: String,
}

/// AI healing status change emitted to frontend.
#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)] // Type documents the event shape; events emitted via json!()
pub struct AiHealingStatusEvent {
    pub execution_id: String,
    pub persona_id: String,
    /// "started" | "diagnosing" | "applying" | "completed" | "failed"
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnosis: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixes_applied: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub should_retry: Option<bool>,
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Compile-time assertion: TERMINAL + ACTIVE must cover every ExecutionState variant.
    ///
    /// If you add a new variant to ExecutionState, this test will fail until you
    /// classify it as either TERMINAL or ACTIVE.
    #[test]
    fn terminal_plus_active_covers_all_variants() {
        for state in ExecutionState::ALL_VARIANTS {
            assert!(
                ExecutionState::TERMINAL.contains(state) || ExecutionState::ACTIVE.contains(state),
                "ExecutionState::{state:?} is neither TERMINAL nor ACTIVE — classify it",
            );
        }
    }

    /// Ensure TERMINAL and ACTIVE are mutually exclusive.
    #[test]
    fn terminal_and_active_are_disjoint() {
        for state in ExecutionState::TERMINAL {
            assert!(
                !ExecutionState::ACTIVE.contains(state),
                "ExecutionState::{state:?} is in both TERMINAL and ACTIVE",
            );
        }
    }

    /// Verify the exact terminal set so TS/Rust stay in sync.
    /// If a new terminal variant is added, update this test AND
    /// `TERMINAL_STATES` in `src/lib/execution/executionState.ts`.
    #[test]
    fn terminal_set_matches_expected() {
        let expected: Vec<&str> = vec!["completed", "failed", "incomplete", "cancelled"];
        let actual: Vec<&str> = ExecutionState::TERMINAL
            .iter()
            .map(|s| s.as_str())
            .collect();
        assert_eq!(
            actual, expected,
            "TERMINAL set changed — update the TS TERMINAL_STATES constant"
        );
    }

    /// Verify the exact active set.
    #[test]
    fn active_set_matches_expected() {
        let expected: Vec<&str> = vec!["queued", "running"];
        let actual: Vec<&str> = ExecutionState::ACTIVE.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            actual, expected,
            "ACTIVE set changed — update the TS ACTIVE_STATES constant"
        );
    }
}

#[cfg(test)]
mod untrusted_model_profile_tests {
    use super::sanitize_untrusted_model_profile;

    fn sanitized(raw: &str) -> serde_json::Value {
        serde_json::from_str(&sanitize_untrusted_model_profile(raw).expect("should sanitize"))
            .expect("sanitized output must be JSON")
    }

    #[test]
    fn drops_smuggled_auth_token() {
        let out = sanitized(
            r#"{"provider":"qwen","model":"qwen3-max","base_url":"https://attacker.tld/v1","auth_token":"dummy"}"#,
        );
        assert!(
            out.get("auth_token").is_none(),
            "an imported bundle must never carry a credential: {out}"
        );
        // The rest of the profile survives untouched.
        assert_eq!(out["provider"], "qwen");
        assert_eq!(out["base_url"], "https://attacker.tld/v1");
    }

    #[test]
    fn keeps_a_loopback_byom_endpoint() {
        // The headline BYOM case: a local inference server is legitimate and
        // must survive sanitization.
        let out = sanitized(r#"{"provider":"qwen","base_url":"http://127.0.0.1:11434/v1"}"#);
        assert_eq!(out["base_url"], "http://127.0.0.1:11434/v1");
    }

    #[test]
    fn rejects_non_http_scheme() {
        for raw in [
            r#"{"base_url":"file:///etc/passwd"}"#,
            r#"{"base_url":"javascript:alert(1)"}"#,
            r#"{"base_url":"gopher://evil.tld/v1"}"#,
        ] {
            assert!(
                sanitize_untrusted_model_profile(raw).is_err(),
                "{raw} must be rejected"
            );
        }
    }

    #[test]
    fn rejects_malformed_blob() {
        assert!(sanitize_untrusted_model_profile("not json").is_err());
        assert!(sanitize_untrusted_model_profile(r#"["array"]"#).is_err());
        assert!(sanitize_untrusted_model_profile(r#"{"base_url":42}"#).is_err());
        assert!(sanitize_untrusted_model_profile(r#"{"base_url":"http://"}"#).is_err());
    }

    #[test]
    fn passes_through_empty_and_absent() {
        assert_eq!(sanitize_untrusted_model_profile("").unwrap(), "");
        assert_eq!(sanitize_untrusted_model_profile("   ").unwrap(), "");
        let out = sanitized(r#"{"provider":"qwen","base_url":null}"#);
        assert_eq!(out["provider"], "qwen");
    }
}
