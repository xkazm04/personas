//! Headless (stream-json) Fleet sessions — Tier B of the fleet-scale plan.
//!
//! Spawns `claude -p --input-format stream-json --output-format stream-json`
//! with plain piped stdio instead of a PTY. Compared to the interactive lane:
//!
//! - **No ConPTY / conhost**, and **no TUI redraw loop** — an idle headless
//!   session costs ~zero CPU (the interactive CLI repaints its status line
//!   continuously even when idle).
//! - **Structured events instead of escape sequences.** The stdout reader
//!   parses one JSON event per line and drives the state machine directly:
//!   `system/init` → alive, `assistant` → Running, `result` → Idle. No vt100
//!   reconstruction, no keystroke-driving of TUI menus on this lane.
//! - **Same conversation semantics.** The session id is pinned via
//!   `--session-id`, the transcript persists under `<uuid>.jsonl`, lifecycle
//!   hooks still fire, the staleness ticker still applies (PTY-silence checks
//!   exempt it — `last_pty_output_ms` stays 0), and Hibernate/Wake work —
//!   waking a headless conversation resumes it interactively.
//!
//! The output ring is fed *cooked display lines* (plain text + `\r\n`) derived
//! from the events, so everything downstream that reads the ring — the grid
//! peek, `render_screen_for`, Athena's orchestration context — keeps working
//! with cleaner content than a scraped TUI.
//!
//! `write_input` on this lane wraps the payload into one stream-json user
//! message (see `registry::write_input`), so broadcast, quick-reply, and
//! Athena's `fleet_send_input` all just work. The process stays alive between
//! turns because we hold its stdin open; if Personas dies, the pipe closes and
//! `claude -p` exits on EOF after the in-flight turn — headless sessions never
//! outlive the app as invisible orphans.

use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use sysinfo::{Pid, ProcessesToUpdate, System};
use tauri::{AppHandle, Emitter};

use crate::engine::event_registry::event_name;

use super::pty::{build_mcp_spawn, emit_registry_changed, finalize_child_exit, CLAUDE_NESTING_ENV};
use super::registry::{
    headless_user_message, now_ms, registry, FleetSessionInner, OutputRing, OUTPUT_RING_CAP,
};
use super::types::{FleetSessionMode, FleetSessionState};

/// `fleet-session-output` payload (mirrors the PTY reader's shape).
#[derive(Serialize, Clone)]
struct OutputPayload<'a> {
    session_id: &'a str,
    chunk: String,
}

/// `fleet-session-state` payload (mirrors the ticker's shape).
#[derive(Serialize, Clone)]
/// PID-based kill handle so headless sessions ride the exact same
/// `session.killer` path close/hibernate already use for PTY children.
/// Targeted (never a blanket kill, never by process name).
///
/// Kills the session's root pid AND the descendants it spawned (a tool shell
/// mid-build, a test run, an MCP server that ignores stdin EOF), through the
/// existing tree-kill primitive `webbuild::devserver::kill_tree`: `taskkill /F
/// /T /PID <pid>` on Windows, `kill -9 -- -<pid> <pid>` on Unix, where the
/// spawn below makes the child lead its own process group so the group signal
/// reaches its descendants. A root-only kill left those running on Windows,
/// where a dead parent does not take its children with it. The tree is walked
/// from THIS pid only, so nothing outside the session's own tree is touched.
#[derive(Debug)]
struct PidKiller(u32);

impl portable_pty::ChildKiller for PidKiller {
    fn kill(&mut self) -> std::io::Result<()> {
        let target = Pid::from_u32(self.0);
        let mut sys = System::new();
        sys.refresh_processes(ProcessesToUpdate::Some(&[target]), true);
        if sys.process(target).is_none() {
            // Already gone — kill is idempotent (close/hibernate rely on it).
            return Ok(());
        }
        // Tree first, while the parent links are intact: once the root is
        // dead, `taskkill /T` can no longer find its children. `kill_tree`
        // itself treats "no such process" as success.
        crate::webbuild::devserver::kill_tree(self.0).map_err(std::io::Error::other)
    }

    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(PidKiller(self.0))
    }
}

/// The flags every headless spawn carries, before `extra_args` and before the
/// variadic `--mcp-config`. Pure, so the argv contract is unit-testable without
/// spawning anything.
///
/// `extra_args` are appended in order, with ONE rule applied: a flag from
/// [`super::naming::VALUE_FLAGS`] that the base argv already carries is dropped
/// along with its value. Only `--session-id` can collide today (the base pins
/// it), but the rule is written against the flag list rather than that one name
/// because the caller-supplied set grows — the decide lane started passing
/// `--model` on 2026-09-07 — and `claude` takes the LAST occurrence of a
/// repeated flag, so a silent duplicate would override a value this function
/// chose deliberately.
fn headless_argv(claude_session_id: &str, extra_args: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = [
        "--print",
        // stream-json output with --print requires --verbose (per CLI contract).
        "--verbose",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--dangerously-skip-permissions",
        "--session-id",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    argv.push(claude_session_id.to_string());

    let base_flags: Vec<String> = argv
        .iter()
        .filter(|a| a.starts_with("--"))
        .cloned()
        .collect();
    let mut i = 0;
    while i < extra_args.len() {
        let a = &extra_args[i];
        let takes_value = super::naming::VALUE_FLAGS.contains(&a.as_str());
        if base_flags.contains(a) {
            tracing::warn!(
                flag = %a,
                "fleet headless spawn: dropping a caller arg the base argv already sets"
            );
            i += if takes_value { 2 } else { 1 };
            continue;
        }
        argv.push(a.clone());
        if takes_value {
            if let Some(v) = extra_args.get(i + 1) {
                argv.push(v.clone());
            }
        }
        i += if takes_value { 2 } else { 1 };
    }
    argv
}

/// Spawn a headless stream-json Claude Code session rooted at `cwd`, seeded
/// with `task` as its first user message. Returns the internal session id.
///
/// `run_label` is the dispatcher's own label for a machine dispatch
/// ([`super::run::claim_run_for_labeled_spawn`]); `None` joins whatever run is
/// open, as an operator's spawn always has.
///
/// `identity` is the queued row's own ids on a dispatch-queue promotion (the
/// spawn lands ON that row; see [`super::pty::SpawnIdentity`]), `None` for a
/// fresh pair. Every caller goes through `queue::admit` — the fleet's one
/// admission door, and the reason this is `pub(super)`: a lane outside
/// `commands/fleet` asks the queue for a session, never this.
pub(super) fn spawn_headless_session_with_identity(
    app: AppHandle,
    cwd: PathBuf,
    task: String,
    extra_args: Vec<String>,
    run_label: Option<&str>,
    identity: Option<super::pty::SpawnIdentity>,
) -> Result<String, String> {
    // A fleet-door run (`super::door`): its markers never reach the CLI, and a
    // caller-pinned `--session-id` becomes THE claude id (the base argv pins
    // it; a duplicate would be dropped by `headless_argv`). A queued dispatch
    // already carries that id in its identity (`queue::claude_id_for`).
    let door = super::door::spec_of(&extra_args);
    let cli_extra = super::door::cli_args(&extra_args);
    let (id, claude_session_id) = match identity {
        Some(i) => (i.id, i.claude_session_id),
        None => (
            uuid::Uuid::new_v4().to_string(),
            pinned_session_id(&cli_extra).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        ),
    };
    if let Some(spec) = door.as_ref() {
        super::door::open_capture(&app, &id, spec.output)?;
    }
    // A contest seat competes on its brief alone: no fleet MCP wiring (with
    // `--strict-mcp-config` in its args that leaves it no MCP servers at all,
    // exactly as the /contest skill runs a claude participant).
    let contest_seat = super::contest_seat::is_contest_run_label(run_label);
    let mcp = if contest_seat {
        super::pty::McpSpawn { config_path: None }
    } else {
        build_mcp_spawn(&id)
    };

    #[cfg(windows)]
    let program: PathBuf = match crate::engine::cli_process::resolve_claude_exe_windows() {
        Some(p) => PathBuf::from(p),
        None => {
            let why = "fleet headless spawn: claude executable not found (checked the native \
                 installer %USERPROFILE%\\.local\\bin, the npm-global layout, and PATH)"
                .to_string();
            super::door::abandon_capture(&id, &why);
            return Err(why);
        }
    };
    #[cfg(not(windows))]
    let program: PathBuf = PathBuf::from("claude");

    let mut argv = headless_argv(&claude_session_id, &cli_extra);
    if let Some(p) = mcp.config_path.as_deref() {
        argv.push("--mcp-config".to_string());
        argv.push(p.display().to_string().replace('\\', "/"));
    }
    let seed = headless_user_message(&task);
    let is_door = door.is_some();
    let spawned = spawn_headless_launch(
        app,
        cwd,
        task,
        run_label,
        HeadlessLaunch {
            id: id.clone(),
            engine: "claude",
            program,
            argv,
            seed,
            // A door run is ONE `claude -p` turn, as its caller's own was:
            // stdin closes after the seed and the CLI exits with its own code.
            keep_stdin_open: !is_door,
            mcp_config_path: mcp.config_path,
            claude_session_id,
            title: None,
            row_args: extra_args,
            state_reason: "Headless session spawned",
            // A door run arrives named and titled; no extra naming call
            // outside the cap.
            name_from_task: !is_door,
            grok_isolated: false,
            door,
        },
    );
    if let Err(e) = &spawned {
        super::door::abandon_capture(&id, e);
    }
    spawned
}

/// The `--session-id <uuid>` a caller pinned in its extra args, when it is a
/// UUID (`claude` refuses anything else). Pure.
fn pinned_session_id(extra_args: &[String]) -> Option<String> {
    extra_args
        .iter()
        .position(|a| a == "--session-id")
        .and_then(|i| extra_args.get(i + 1))
        .filter(|v| uuid::Uuid::parse_str(v).is_ok())
        .cloned()
}

// ---------------------------------------------------------------------------
// The codex maintenance lane (G48, operator decision 2026-09-15).
//
// An App Master may hold ONE charter carried by the codex CLI on a coding
// model (`ResponsibilitySpec::worker_engine == "codex"`): mechanical
// maintenance — refactors that keep behaviour, structural rebalancing, a
// toolchain move — scoped by the App Master in its own words each wake. The
// worker never merges; the App Master runs the gates from the main checkout
// and merges under its own rung. Everything the fleet already knows about a
// headless worker (the registry row, the stale sweeper, the one-shot settle,
// the run label, the orphan sweep) applies unchanged, because both engines
// go through [`spawn_headless_launch`]: the only differences are the program,
// its argv, how the prompt is delivered (raw text on stdin, then EOF — `codex
// exec` reads the prompt from a non-TTY stdin) and the shape of its JSONL
// events, which [`normalize_codex_event`] maps onto the four claude
// stream-json types [`stdout_loop`] already understands.
// ---------------------------------------------------------------------------

/// The `worker_engine` token the adoption door stamps on the maintenance
/// charter, spelled once here for the fleet lane and once beside the recipe
/// slug in `app_master_adopt` — `the_codex_engine_token_matches_the_door`
/// pins the two.
pub const CODEX_ENGINE: &str = "codex";

/// Where the codex CLI lives on this machine. `PERSONAS_CODEX_EXE` wins when
/// set (an absolute path to an executable, run with no leading args). On
/// Windows the npm-global install is a `codex.cmd` shim next to `node.exe`,
/// and `Command::new` cannot run a `.cmd` directly, so the shim's own layout
/// is followed: `<dir>/node.exe <dir>/node_modules/@openai/codex/bin/codex.js`.
/// Anywhere else `codex` on PATH is enough.
pub fn resolve_codex_launch() -> Result<(PathBuf, Vec<String>), String> {
    if let Some(exe) = std::env::var_os("PERSONAS_CODEX_EXE") {
        let p = PathBuf::from(exe);
        if p.exists() {
            return Ok((p, Vec::new()));
        }
        return Err(format!(
            "PERSONAS_CODEX_EXE points at {}, which does not exist",
            p.display()
        ));
    }
    #[cfg(windows)]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            if !dir.join("codex.cmd").exists() {
                continue;
            }
            let script = dir
                .join("node_modules")
                .join("@openai")
                .join("codex")
                .join("bin")
                .join("codex.js");
            if !script.exists() {
                continue;
            }
            let node = dir.join("node.exe");
            let program = if node.exists() {
                node
            } else {
                PathBuf::from("node")
            };
            return Ok((program, vec![script.to_string_lossy().to_string()]));
        }
        Err(
            "codex CLI not found: no `codex.cmd` with its `@openai/codex` package on PATH \
             (set PERSONAS_CODEX_EXE to the executable)"
                .to_string(),
        )
    }
    #[cfg(not(windows))]
    {
        Ok((PathBuf::from("codex"), Vec::new()))
    }
}

/// `codex exec` argv for a one-shot maintenance worker: JSONL events on
/// stdout, no sandbox (the worker runs inside an authoring worktree the
/// dispatcher prepared, and the project's own gates are the guard), the
/// worktree as cwd, the lane's model, and the prompt read from stdin.
pub fn codex_exec_argv(cwd: &Path, model: &str) -> Vec<String> {
    vec![
        "exec".to_string(),
        "--json".to_string(),
        "--skip-git-repo-check".to_string(),
        "--dangerously-bypass-approvals-and-sandbox".to_string(),
        "-C".to_string(),
        cwd.to_string_lossy().to_string(),
        "-m".to_string(),
        model.to_string(),
    ]
}

/// Map one codex JSONL event onto the claude stream-json shape
/// [`stdout_loop`] reads, so the session's state machine, display lines and
/// the one-shot settle are shared rather than copied. Events that are neither
/// claude's nor codex's pass through untouched.
///
/// codex 0.154: `thread.started` · `turn.started` · `item.started` /
/// `item.updated` / `item.completed` (item.type `agent_message` carries
/// `text`; `command_execution` carries `command`) · `turn.completed` ·
/// `turn.failed` · `error`.
pub fn normalize_codex_event(event: serde_json::Value) -> serde_json::Value {
    let Some(kind) = event.get("type").and_then(|t| t.as_str()) else {
        return event;
    };
    match kind {
        "thread.started" => json!({"type": "system", "subtype": "init", "engine": CODEX_ENGINE}),
        "turn.started" => json!({"type": "user"}),
        "item.started" | "item.updated" | "item.completed" => {
            let item = event.get("item").cloned().unwrap_or(json!({}));
            let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match item_type {
                "agent_message" if kind == "item.completed" => {
                    let text = item.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
                }
                "command_execution" if kind == "item.started" => {
                    let command = item
                        .get("command")
                        .and_then(|c| c.as_str())
                        .unwrap_or("command");
                    json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": command}]}})
                }
                "reasoning" if kind == "item.completed" => {
                    let text = item.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
                }
                _ => json!({"type": "assistant", "message": {"content": []}}),
            }
        }
        "turn.completed" => json!({"type": "result", "subtype": "success"}),
        "turn.failed" => {
            let msg = event
                .pointer("/error/message")
                .and_then(|m| m.as_str())
                .unwrap_or("turn failed");
            json!({"type": "result", "subtype": "error", "result": msg})
        }
        _ => event,
    }
}

/// The flags that keep a codex run off the operator's own setup — the
/// /contest skill's `engineCommand` for codex, minus what the fleet argv
/// already carries (`exec --json --skip-git-repo-check -C -m` and the sandbox
/// bypass): no `config.toml` (auth still reads `CODEX_HOME`), no execpolicy
/// rules, and no session files left on disk.
pub fn codex_isolation_args() -> Vec<String> {
    ["--ephemeral", "--ignore-user-config", "--ignore-rules"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// The full codex argv for one worker: the base `exec` argv, the isolation
/// flags when asked for, and the reasoning effort as the config override
/// `codex exec` reads (`-c model_reasoning_effort="<e>"`, the value parsed as
/// TOML, hence the quotes). Pure.
pub fn codex_worker_argv(
    cwd: &Path,
    model: &str,
    effort: Option<&str>,
    isolated: bool,
) -> Vec<String> {
    let mut argv = codex_exec_argv(cwd, model);
    if isolated {
        argv.extend(codex_isolation_args());
    }
    if let Some(e) = effort {
        argv.push("-c".to_string());
        argv.push(format!("model_reasoning_effort=\"{e}\""));
    }
    argv
}

/// The row args a non-claude worker keeps: its engine marker, so the grid,
/// the dispatch ledger and a re-enqueue can tell it from a claude worker.
fn engine_row_args(marker: &super::queue::EngineMarker) -> Vec<String> {
    let mut args = vec![
        "--engine".to_string(),
        marker.engine.to_string(),
        "--model".to_string(),
        marker.model.clone(),
    ];
    if let Some(e) = marker.effort.as_deref() {
        args.push("--effort".to_string());
        args.push(e.to_string());
    }
    if marker.isolated {
        args.push("--isolated".to_string());
    }
    args
}

/// Spawn a one-shot codex worker in `cwd` with `task` as its whole prompt.
/// Returns the internal session id. The row it registers is a headless
/// session like any other; `args` carries the engine and the model so the
/// grid and the dispatch ledger can tell it from a claude worker.
/// `identity` as on [`spawn_headless_session_with_identity`] — and, like it,
/// reached only through `queue::admit`.
pub(super) fn spawn_codex_worker_with_identity(
    app: AppHandle,
    cwd: PathBuf,
    task: String,
    marker: super::queue::EngineMarker,
    run_label: Option<&str>,
    identity: Option<super::pty::SpawnIdentity>,
) -> Result<String, String> {
    let (program, leading) = resolve_codex_launch()?;
    let mut argv = leading;
    argv.extend(codex_worker_argv(
        &cwd,
        &marker.model,
        marker.effort.as_deref(),
        marker.isolated,
    ));
    let seed = task.clone();
    let row_args = engine_row_args(&marker);
    let title = if marker.isolated {
        None
    } else {
        Some(format!("codex maintenance worker ({})", marker.model))
    };
    let (id, claude_session_id) = match identity {
        Some(i) => (i.id, i.claude_session_id),
        None => (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        ),
    };
    spawn_headless_launch(
        app,
        cwd,
        task,
        run_label,
        HeadlessLaunch {
            id,
            engine: CODEX_ENGINE,
            program,
            argv,
            seed,
            // The whole prompt, then EOF: `codex exec` reads a non-TTY stdin as
            // its prompt and starts the turn when the pipe closes. Nothing is
            // held open for a second turn.
            keep_stdin_open: false,
            mcp_config_path: None,
            claude_session_id,
            title,
            row_args,
            state_reason: "Codex worker spawned",
            name_from_task: false,
            grok_isolated: false,
            door: None,
        },
    )
}

// ---------------------------------------------------------------------------
// The grok lane (contest seats, 2026-09-24).
//
// xAI's Grok Build CLI run single-turn: `grok -p <prompt> --output-format
// streaming-messages-json`. MEASURED on grok 1.0.40 (probe in a temp dir,
// model grok-4.5, effort low): the stream is NDJSON in the SAME shape as
// claude's stream-json — `system`/`init` (with `model`, `session_id`),
// `assistant` messages carrying `text` / `tool_use` blocks, `user` messages
// carrying `tool_result` blocks, and one closing `result` with `subtype`,
// `is_error`, `num_turns`, `result`, `total_cost_usd`, `usage`,
// `modelUsage`. A refused run (unknown model) exits 1 after printing ONE
// `result` with `is_error: true`, `subtype: "error_during_execution"`, no
// `result` field and an `errors` array. The process exits by itself after the
// turn, so — like codex — nothing is held open on stdin. Fixtures of all three
// runs are pinned in the tests below.
// ---------------------------------------------------------------------------

/// The engine token of the grok lane, as the dispatch marker spells it.
pub const GROK_ENGINE: &str = "grok";

/// The longest prompt passed as a `-p` argument. Windows caps a whole command
/// line at 32,767 UTF-16 units; the contest prompt is short by design (it
/// points at a brief file in the workspace), so a prompt past this is refused
/// at spawn with a clear error rather than truncated.
const GROK_PROMPT_MAX_CHARS: usize = 24_000;

/// `grok -p` argv for one headless worker. Pure. The effort is grok's own
/// `--effort` (alias of `--reasoning-effort`); approvals are bypassed exactly
/// as the /contest skill runs a grok participant, and `--cwd` pins the
/// workspace even though the process is also started in it.
pub fn grok_exec_argv(cwd: &Path, model: &str, effort: Option<&str>, prompt: &str) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        "-p".to_string(),
        prompt.to_string(),
        "-m".to_string(),
        model.to_string(),
    ];
    if let Some(e) = effort {
        argv.push("--effort".to_string());
        argv.push(e.to_string());
    }
    argv.extend(
        [
            "--output-format",
            "streaming-messages-json",
            "--always-approve",
            "--permission-mode",
            "bypassPermissions",
            "--cwd",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    argv.push(cwd.to_string_lossy().to_string());
    argv
}

/// The environment an isolated grok run gets: no cross-session memory, no
/// agent dashboard — the two switches the /contest skill's `engineCommand`
/// sets. Fixed literal pairs: the child is told exactly these two things on
/// top of the environment every headless lane already passes down.
pub const GROK_ISOLATION_ENV: [(&str, &str); 2] =
    [("GROK_MEMORY", "0"), ("GROK_AGENT_DASHBOARD", "0")];

/// Give an isolated grok run its [`GROK_ISOLATION_ENV`].
fn apply_grok_isolation(cmd: &mut Command) {
    cmd.envs(GROK_ISOLATION_ENV);
}

/// Map one grok `streaming-messages-json` event onto the claude stream-json
/// shape [`stdout_loop`] reads. The measured format already IS that shape, so
/// this is nearly the identity — two touches only: the `system`/`init` event
/// is tagged with the engine (as the codex lane tags its own), and a refused
/// `result` that carries its cause only in `errors` gets those joined into its
/// `result` field, so the settle and the tile's reason say WHY the turn ended
/// instead of "(no closing message)".
pub fn normalize_grok_event(mut event: serde_json::Value) -> serde_json::Value {
    let kind = event
        .get("type")
        .and_then(|t| t.as_str())
        .map(str::to_string);
    match kind.as_deref() {
        Some("system") => {
            if let Some(obj) = event.as_object_mut() {
                obj.insert("engine".to_string(), json!(GROK_ENGINE));
            }
        }
        Some("result") => {
            let has_result = event
                .get("result")
                .and_then(|r| r.as_str())
                .is_some_and(|r| !r.trim().is_empty());
            let errors: Vec<String> = event
                .get("errors")
                .and_then(|e| e.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if !has_result && !errors.is_empty() {
                if let Some(obj) = event.as_object_mut() {
                    obj.insert("result".to_string(), json!(errors.join("; ")));
                }
            }
        }
        _ => {}
    }
    event
}

/// Spawn a one-shot grok worker in `cwd` with `task` as its whole prompt.
/// Returns the internal session id. A missing CLI or an over-long prompt is a
/// spawn error (an errored admission / a failed promotion), never a session
/// that hangs. `identity` as on [`spawn_headless_session_with_identity`] —
/// reached only through `queue::admit`.
pub(super) fn spawn_grok_worker_with_identity(
    app: AppHandle,
    cwd: PathBuf,
    task: String,
    marker: super::queue::EngineMarker,
    run_label: Option<&str>,
    identity: Option<super::pty::SpawnIdentity>,
) -> Result<String, String> {
    let program = crate::engine::cli_process::resolve_grok_exe().ok_or_else(|| {
        "grok CLI not found (looked at PERSONAS_GROK_EXE, ~/.grok/bin, PATH)".to_string()
    })?;
    if task.chars().count() > GROK_PROMPT_MAX_CHARS {
        return Err(format!(
            "grok prompt is {} characters, over the {GROK_PROMPT_MAX_CHARS}-character \
             command-line limit this lane passes it through",
            task.chars().count()
        ));
    }
    let argv = grok_exec_argv(&cwd, &marker.model, marker.effort.as_deref(), &task);
    let row_args = engine_row_args(&marker);
    let (id, claude_session_id) = match identity {
        Some(i) => (i.id, i.claude_session_id),
        None => (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        ),
    };
    spawn_headless_launch(
        app,
        cwd,
        task,
        run_label,
        HeadlessLaunch {
            id,
            engine: GROK_ENGINE,
            program,
            argv,
            // The prompt rides `-p`; stdin is closed at once.
            seed: String::new(),
            keep_stdin_open: false,
            mcp_config_path: None,
            claude_session_id,
            title: None,
            row_args,
            state_reason: "Grok worker spawned",
            name_from_task: false,
            grok_isolated: marker.isolated,
            door: None,
        },
    )
}

/// One engine's event, mapped onto the claude stream-json shape. Claude's
/// own events pass through; codex's JSONL and grok's messages are normalised
/// by their lane's function.
fn normalize_event(engine: &str, event: serde_json::Value) -> serde_json::Value {
    match engine {
        CODEX_ENGINE => normalize_codex_event(event),
        GROK_ENGINE => normalize_grok_event(event),
        _ => event,
    }
}

/// What tells one engine's headless spawn from another's. Everything below
/// this struct — the process and its three pipes, the registry row, the stdout
/// and stderr pumps, the reaper — is ONE code path for every engine
/// ([`spawn_headless_launch`]); only these fields differ.
struct HeadlessLaunch {
    /// The registry id, minted by the caller because the claude lane derives
    /// its MCP config path from it before the process exists.
    id: String,
    /// `claude` | `codex` | `grok`, for the spawn's own log and error lines,
    /// and for which normaliser the stdout pump reads events through.
    engine: &'static str,
    program: PathBuf,
    argv: Vec<String>,
    /// Bytes written to stdin right after the spawn.
    seed: String,
    /// `true` keeps stdin open for follow-up turns (claude, whose `-p` exits
    /// on EOF); `false` closes it after the seed (codex, one turn).
    keep_stdin_open: bool,
    /// The per-session MCP config directory to remove after exit, when the
    /// engine was given one.
    mcp_config_path: Option<PathBuf>,
    claude_session_id: String,
    title: Option<String>,
    row_args: Vec<String>,
    state_reason: &'static str,
    /// Ask the naming lane for a display name from the task (claude workers)
    /// or keep the title given above (codex, whose name is its lane).
    name_from_task: bool,
    /// Set grok's isolation switches on the child ([`apply_grok_isolation`]);
    /// `false` for every other lane.
    grok_isolated: bool,
    /// A fleet-door run (`super::door`): its environment, and the capture
    /// its stdout is teed into. `None` for every other session.
    door: Option<super::door::DoorSpec>,
}

/// The one headless spawn: process, pipes, registry row, pumps, reaper.
fn spawn_headless_launch(
    app: AppHandle,
    cwd: PathBuf,
    task: String,
    run_label: Option<&str>,
    launch: HeadlessLaunch,
) -> Result<String, String> {
    if !cwd.exists() {
        return Err(format!("cwd does not exist: {}", cwd.display()));
    }
    if !cwd.is_dir() {
        return Err(format!("cwd is not a directory: {}", cwd.display()));
    }
    if task.trim().is_empty() {
        return Err("headless spawn requires a non-empty task".to_string());
    }
    let HeadlessLaunch {
        id,
        engine,
        program,
        argv,
        seed,
        keep_stdin_open,
        mcp_config_path,
        claude_session_id,
        title,
        row_args,
        state_reason,
        name_from_task,
        grok_isolated,
        door,
    } = launch;

    let mut cmd = Command::new(&program);
    for a in argv {
        cmd.arg(a);
    }
    cmd.current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
    // Subscription auth + top-level session semantics — same strips as the PTY lane.
    for &key in crate::engine::cli_process::CLI_SUBSCRIPTION_RESERVED_ENV {
        cmd.env_remove(key);
    }
    for &key in CLAUDE_NESTING_ENV {
        cmd.env_remove(key);
    }
    if grok_isolated {
        apply_grok_isolation(&mut cmd);
    }
    // A door run's environment is BUILT, not edited: cleared, then the
    // plumbing `door::base_env` names, then the caller's keys (allowlisted at
    // the door and again by `door::spec_of`). The app's own environment - its
    // bearer key `PERSONAS_API_KEY` included - never reaches a run any
    // token holder can start.
    if let Some(d) = door.as_ref() {
        cmd.env_clear().envs(super::door::child_env(d));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    // Unix: lead our own process group so `PidKiller`'s group signal reaches
    // the CLI's descendants on close/hibernate (same as the consolidator).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "spawn headless `{engine}` failed ({}): {e}",
            program.display()
        )
    })?;
    let child_pid = child.id();

    let mut stdin = child
        .stdin
        .take()
        .ok_or("headless spawn: no stdin handle")?;
    let stdout = child
        .stdout
        .take()
        .ok_or("headless spawn: no stdout handle")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("headless spawn: no stderr handle")?;

    // Seed the first turn BEFORE registry insertion so a write failure fails
    // the spawn cleanly instead of leaving a silent do-nothing session.
    stdin
        .write_all(seed.as_bytes())
        .and_then(|_| stdin.flush())
        .map_err(|e| format!("headless spawn: seeding the first task failed: {e}"))?;
    let writer: Option<Box<dyn Write + Send>> = if keep_stdin_open {
        Some(Box::new(stdin))
    } else {
        drop(stdin);
        None
    };

    let now = now_ms();
    let project_label = cwd
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();
    let output = Arc::new(Mutex::new(OutputRing::new(OUTPUT_RING_CAP)));

    // A contest seat's closing `result` (final text, turns, cost, usage) is
    // kept for the contest driver, which writes the seat's record from it.
    let capture = super::contest_seat::is_contest_run_label(run_label);
    let (run_id, run_label) = match run_label {
        Some(label) => super::run::claim_run_for_labeled_spawn(label),
        None => super::run::claim_run_for_spawn(),
    };
    let inner = FleetSessionInner {
        id: id.clone(),
        claude_session_id: Some(claude_session_id),
        cwd: cwd.clone(),
        project_label,
        name: None,
        title,
        athena_active_until_ms: 0,
        args: row_args.clone(),
        mode: FleetSessionMode::Headless,
        cols: 200,
        rows: 50,
        state: FleetSessionState::Spawning,
        last_activity_ms: now,
        last_pty_output_ms: 0,
        last_grew_ms: 0,
        created_at_ms: now,
        child_pid: Some(child_pid),
        exit_code: None,
        state_reason: Some(state_reason.to_string()),
        limit_reset_at_ms: 0,
        run_id,
        run_label,
        stale_kind: None,
        queue_rank: None,
        queued_at_ms: None,
        not_before_ms: None,
        origin: None,
        athena_flagged: false,
        lane: None,
        reserved_band: None,
        persona_id: None,
        goal_id: None,
        cycle_index: None,
        admission: Default::default(),
        master: Mutex::new(None),
        writer: Mutex::new(writer),
        hibernating: std::sync::atomic::AtomicBool::new(false),
        dozing: false,
        reaped: false,
        output: output.clone(),
        killer: Some(Mutex::new(Box::new(PidKiller(child_pid)))),
    };
    let promoted = registry().adopt_spawn(inner);
    emit_registry_changed(&app, if promoted { "updated" } else { "added" }, &id);

    if name_from_task && !super::naming::args_supply_name(&row_args) {
        super::naming::name_session_from_task(app.clone(), id.clone(), task);
    }

    // The stdout pump says when it has read to EOF, so the reaper can let it
    // drain before the exit is published: a process that prints its `result`
    // and exits in the same breath must not be seen `exited` by a waiter
    // before that `result` was read.
    let (pump_done_tx, pump_done_rx) = std::sync::mpsc::channel::<()>();

    let app_out = app.clone();
    let id_out = id.clone();
    let ring_out = output.clone();
    let door_id = door.is_some().then(|| id.clone());
    tokio::task::spawn_blocking(move || {
        stdout_loop(app_out, id_out, ring_out, stdout, engine, capture, door_id);
        let _ = pump_done_tx.send(());
    });

    let app_err = app.clone();
    let id_err = id.clone();
    let ring_err = output;
    tokio::task::spawn_blocking(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            if capture {
                super::contest_seat::observe_stderr(&id_err, &line);
            }
            push_display_line(&app_err, &id_err, &ring_err, &format!("! {line}"));
        }
    });

    let app_reaper = app;
    let id_reaper = id.clone();
    let child = Arc::new(Mutex::new(child));
    tokio::task::spawn_blocking(move || {
        let exit_code = reaper_poll(&child);
        // Bounded: a grandchild that inherited stdout (a dev server a worker
        // started) keeps the pipe open past the exit, and the exit must still
        // land.
        let _ = pump_done_rx.recv_timeout(STDOUT_DRAIN_GRACE);
        finalize_child_exit(&app_reaper, &id_reaper, exit_code);
        crate::companion::orchestration::mcp::release_session_tokens(&id_reaper);
        crate::companion::orchestration::mcp::pending::cancel_for_session(&id_reaper);
        if let Some(p) = mcp_config_path {
            if let Some(parent) = p.parent() {
                let _ = std::fs::remove_dir_all(parent);
            }
        }
    });

    Ok(id)
}

fn reaper_poll(child: &Arc<Mutex<std::process::Child>>) -> Option<i32> {
    loop {
        {
            let mut guard = child.lock().unwrap_or_else(|e| e.into_inner());
            match guard.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "fleet headless reaper: try_wait failed");
                    return None;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Append one display line to the ring (CRLF-terminated so vt100/preview
/// consumers keep line structure) and forward it over IPC while subscribed.
fn push_display_line(app: &AppHandle, session_id: &str, ring: &Arc<Mutex<OutputRing>>, line: &str) {
    let framed = format!("{line}\r\n");
    let subscribed = {
        let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
        r.push(framed.as_bytes());
        r.is_subscribed()
    };
    super::remote_exec::forward_output(session_id, framed.as_bytes());
    if subscribed {
        let _ = app.emit(
            event_name::FLEET_SESSION_OUTPUT,
            OutputPayload {
                session_id,
                chunk: framed,
            },
        );
    }
}

/// Apply a state transition + emit the same events the other lanes emit.
fn transition(
    app: &AppHandle,
    session_id: &str,
    state: FleetSessionState,
    tag: &str,
    reason: &str,
) {
    if registry().set_state_direct(session_id, state, reason) {
        super::pty::emit_session_state(app, session_id, None, tag, Some(reason.to_string()));
        emit_registry_changed(app, "updated", session_id);
    }
}

/// One cooked display line for a stream-json event, or `None` to stay silent.
/// Pure — unit-tested below.
fn render_event_line(event: &serde_json::Value) -> Option<String> {
    match event.get("type").and_then(|t| t.as_str()) {
        Some("system") => {
            let subtype = event.get("subtype").and_then(|s| s.as_str()).unwrap_or("");
            if subtype == "init" {
                let model = event.get("model").and_then(|m| m.as_str()).unwrap_or("?");
                Some(format!("· session started ({model})"))
            } else {
                None
            }
        }
        Some("assistant") => {
            let blocks = event
                .pointer("/message/content")
                .and_then(|c| c.as_array())?;
            let mut parts: Vec<String> = Vec::new();
            for b in blocks {
                match b.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(text) = b.get("text").and_then(|t| t.as_str()) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                parts.push(trimmed.to_string());
                            }
                        }
                    }
                    Some("tool_use") => {
                        let name = b.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                        parts.push(format!("● {name}"));
                    }
                    _ => {}
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\r\n"))
            }
        }
        Some("result") => {
            let subtype = event
                .get("subtype")
                .and_then(|s| s.as_str())
                .unwrap_or("done");
            let turns = event.get("num_turns").and_then(|n| n.as_i64());
            match turns {
                Some(n) => Some(format!("— turn complete ({subtype}, {n} turns)")),
                None => Some(format!("— turn complete ({subtype})")),
            }
        }
        // Tool results are voluminous and already visible via the transcript;
        // keep the glance log terse.
        Some("user") => None,
        _ => None,
    }
}

/// The plain assistant text of an event, tool calls excluded — the closing
/// prose of a turn, which is where the fleet protocol's completion line lives.
/// Pure.
fn assistant_text(event: &serde_json::Value) -> Option<String> {
    let blocks = event
        .pointer("/message/content")
        .and_then(|c| c.as_array())?;
    let mut text = String::new();
    for b in blocks {
        if b.get("type").and_then(|t| t.as_str()) == Some("text") {
            if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
        }
    }
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The final assistant text of a completed turn. The `result` event carries the
/// closing message in its own `result` field, which is the authoritative copy;
/// `last_assistant` is the loop's running capture, used when the event does not
/// carry one (the error subtypes do not). Pure.
fn turn_final_text(event: &serde_json::Value, last_assistant: Option<&str>) -> Option<String> {
    event
        .get("result")
        .and_then(|r| r.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| last_assistant.map(str::to_string))
}

/// How long a one-shot worker's process is left alive after its work is over,
/// so the transcript finishes flushing and any trailing Stop hook completes
/// before the child is terminated. Short on purpose: the whole point is that an
/// idle `claude` costs ~300 MB and the resource governor is counting.
const ONE_SHOT_REAP_GRACE: Duration = Duration::from_secs(5);

/// How long the reaper lets the stdout pump drain after the child exited
/// before publishing the exit. The pump normally hits EOF at once; the bound
/// exists for a grandchild that inherited the pipe.
const STDOUT_DRAIN_GRACE: Duration = Duration::from_secs(3);

/// Settle a ONE-SHOT WORKER's completed turn (**G21 + G25**).
///
/// Interactive sessions and every session without the one-shot run label are
/// left exactly as they were — those are conversations, they keep their
/// process, and a `result` event on them means only "your turn, operator".
pub(super) fn settle_one_shot_turn(app: &AppHandle, session_id: &str, final_text: Option<&str>) {
    use super::classify::WorkerTurnEnd;
    // A headless session a paired device dispatched here is one prompt, one
    // turn, exactly like a one-shot worker: its turn ending IS its job ending.
    // It is settled through the same arms. The reap below is a no-op for it
    // (`claim_reap` keys on the one-shot run labels); the remote executor ends
    // the process itself once the receipt is sent.
    if !registry().is_one_shot_worker(session_id) && !super::remote_exec::is_remote(session_id) {
        return;
    }
    let verdict = super::classify::worker_turn_end(final_text);
    // A CONTEST SEAT has exactly one turn, and nothing may keep it alive past
    // it: no operator answers a blocked seat, and a limit is an outcome of the
    // run (`seat-limit`), not a reason to retry it. Both finish the seat with
    // the text verbatim as its reason (so `classify::worker_end_kind` still
    // reads a limit as `Limit`), and the process is reaped like any other end.
    let verdict = if super::contest_seat::is_contest_run_label(
        registry().run_label_of(session_id).as_deref(),
    ) {
        match verdict {
            WorkerTurnEnd::Limit { banner: reason } | WorkerTurnEnd::Blocked { reason } => {
                WorkerTurnEnd::Unmarked { reason }
            }
            other => other,
        }
    } else {
        verdict
    };
    match verdict {
        WorkerTurnEnd::Declared { summary } => {
            if let Some(prev) = registry().mark_finished(session_id, &summary) {
                super::pty::emit_session_state(
                    app,
                    session_id,
                    Some(prev),
                    "finished",
                    Some(format!("Task complete: {summary}")),
                );
                emit_registry_changed(app, "updated", session_id);
                super::debug_log::lifecycle(session_id, "finished (declared)", &summary);
            }
            reap_after_completion(app, session_id, "declared complete");
        }
        WorkerTurnEnd::Blocked { reason } => {
            // Unchanged lane: the worker asked for a human, so it parks
            // `awaiting_input` with its declaration and `stale::unattended_awaiting_pass`
            // finishes it once its 15-minute cutoff proves nobody came. No reap
            // here — that pass writes the verdict, and killing the process first
            // would race it into an `exited` row.
            if let Some(prev) = registry().escalate_to_awaiting(session_id, &reason) {
                super::pty::emit_session_state(
                    app,
                    session_id,
                    Some(prev),
                    "awaiting_input",
                    Some(reason.clone()),
                );
                emit_registry_changed(app, "updated", session_id);
                super::debug_log::lifecycle(session_id, "blocked (declared)", &reason);
            }
        }
        WorkerTurnEnd::Unmarked { reason } => {
            if let Some(prev) = registry().finish_unmarked(session_id, &reason) {
                super::pty::emit_session_state(
                    app,
                    session_id,
                    Some(prev),
                    "finished",
                    Some(reason.clone()),
                );
                emit_registry_changed(app, "updated", session_id);
                super::debug_log::lifecycle(session_id, "finished (unmarked)", &reason);
            }
            reap_after_completion(app, session_id, "turn ended without a completion line");
        }
        WorkerTurnEnd::Limit { banner } => {
            // The lifecycle stays where the `result` event put it (`Idle`) —
            // `stale::limit_retry_pass` owns this lane and needs the process
            // alive to retry — but the row now says WHY it is sitting there
            // instead of "ready for the next instruction".
            if registry().set_state_reason(session_id, &banner) {
                emit_registry_changed(app, "updated", session_id);
            }
            super::debug_log::lifecycle(session_id, "limit at turn end", &banner);
        }
    }
}

/// Claim the session's process and end it after [`ONE_SHOT_REAP_GRACE`].
/// The claim happens NOW so the ticker's backstop and the child reaper both
/// already know this exit is planned; only the kill waits.
fn reap_after_completion(app: &AppHandle, session_id: &str, why: &str) {
    if !registry().claim_reap(session_id) {
        return;
    }
    let app = app.clone();
    let session_id = session_id.to_string();
    let why = why.to_string();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(ONE_SHOT_REAP_GRACE).await;
        // The claim is already recorded, so a panic in here would leave a
        // worker flagged reaped with its process still resident and nothing
        // ever coming back for it — the precise failure this reaper exists to
        // remove. The boundary is inside the task and its Err arm is durable:
        // the fleet debug log is the same sink the successful reap writes to.
        let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            kill_claimed_worker(&app, &session_id, &why);
        }));
        if killed.is_err() {
            tracing::error!(
                session_id = %session_id,
                "fleet one-shot reap panicked — the worker's process may still be resident"
            );
            super::debug_log::lifecycle(
                &session_id,
                "reap panicked",
                "the claimed process was not confirmed freed",
            );
        }
    });
}

/// Reap a one-shot worker with no grace — the ticker's backstop, where the
/// session has already sat parked for its whole window. Returns `true` when it
/// actually claimed and killed something.
pub(super) fn reap_now(app: &AppHandle, session_id: &str, why: &str) -> bool {
    if !registry().claim_reap(session_id) {
        return false;
    }
    kill_claimed_worker(app, session_id, why);
    true
}

/// End an already-claimed worker's process through the same door
/// `fleet_kill_session` uses — the session's OWN kill handle, never a blanket
/// kill. The child reaper picks the exit up and, seeing the claim, keeps the
/// row's finished state.
fn kill_claimed_worker(app: &AppHandle, session_id: &str, why: &str) {
    let outcome = registry().close_pty_handles_reporting(session_id);
    super::debug_log::lifecycle(
        session_id,
        "reaped after completion",
        &match outcome.failure() {
            Some(e) => format!("{why} — kill refused: {e}"),
            None => format!("{why} — process freed"),
        },
    );
    emit_registry_changed(app, "updated", session_id);
}

/// The Dev runner's cost rows (`source = scanner`, `trigger_kind = task_exec`)
/// used to be written by the runner from its own child's raw `result` line.
/// That child is an admitted fleet session now and the raw line passes
/// through here, so the row is written here — for `dev_runner` rows only.
/// Every other origin's spend is accounted exactly where it was before (this
/// lane never recorded it), so nothing else changes.
fn observe_dev_runner_spend(
    app: &AppHandle,
    session_id: &str,
    model: Option<&str>,
    raw_line: &str,
) {
    use tauri::Manager;
    let dev_runner = super::queue::DispatchOrigin::DevRunner.token();
    if registry().origin_of(session_id).as_deref() != Some(dev_runner) {
        return;
    }
    let Some(state) = app.try_state::<Arc<crate::AppState>>() else {
        return;
    };
    let ctx = crate::db::repos::llm_spend::SpendCtx {
        source: "scanner",
        trigger_kind: "task_exec",
        model,
        project_id: None,
        persona_id: None,
    };
    crate::db::repos::llm_spend::observe_line(&state.db, &ctx, raw_line);
}

/// stdout loop — one stream-json event per line. Drives the state machine
/// (init → alive, assistant → Running, result → Idle) and feeds the ring.
fn stdout_loop(
    app: AppHandle,
    session_id: String,
    ring: Arc<Mutex<OutputRing>>,
    stdout: std::process::ChildStdout,
    engine: &'static str,
    capture: bool,
    door_id: Option<String>,
) {
    // The turn's closing prose, kept so the `result` event can be read for the
    // fleet protocol's completion line even when it carries no `result` field.
    let mut last_assistant: Option<String> = None;
    // The model the `system/init` event announced — the spend row's model.
    let mut model: Option<String> = None;
    // A door session's bytes are teed BELOW the line reader, so its capture is
    // the child's stdout byte for byte (`door::Tee`); every other session
    // reads straight through.
    let mut reader = BufReader::new(super::door::Tee::new(stdout, door_id.clone()));
    for line in (&mut reader).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            // Not JSON (unexpected) — keep it visible rather than dropping it.
            push_display_line(&app, &session_id, &ring, trimmed);
            continue;
        };
        // A contest seat's record is read from the RAW event: codex's usage
        // lives on `turn.completed`, which the normaliser does not carry over.
        // Observed before the state machine moves, so a waiter woken by the
        // settle below already finds the capture complete.
        if capture {
            super::contest_seat::observe_event(&session_id, engine, &event);
        }
        // A codex worker's JSONL (G48) and a grok worker's messages are read
        // through the same state machine.
        let event = normalize_event(engine, event);
        if let Some(display) = render_event_line(&event) {
            push_display_line(&app, &session_id, &ring, &display);
        }
        match event.get("type").and_then(|t| t.as_str()) {
            Some("system") => {
                if let Some(m) = event.get("model").and_then(|m| m.as_str()) {
                    model = Some(m.to_string());
                }
                if registry().mark_alive(&session_id) {
                    emit_registry_changed(&app, "updated", &session_id);
                }
            }
            Some("assistant") => {
                if let Some(text) = assistant_text(&event) {
                    last_assistant = Some(text);
                }
                transition(
                    &app,
                    &session_id,
                    FleetSessionState::Running,
                    "running",
                    "Streaming turn (headless)",
                );
            }
            Some("user") => {
                transition(
                    &app,
                    &session_id,
                    FleetSessionState::Running,
                    "running",
                    "Streaming turn (headless)",
                );
            }
            Some("result") => {
                observe_dev_runner_spend(&app, &session_id, model.as_deref(), trimmed);
                if door_id.is_some() {
                    super::door::on_result(&session_id, &event);
                }
                transition(
                    &app,
                    &session_id,
                    FleetSessionState::Idle,
                    "idle",
                    "Turn completed — ready for the next instruction",
                );
                // …and for a one-shot worker the turn ending IS the job
                // ending: read how it ended and park it accordingly, instead
                // of leaving it `idle` for the stale sweeper to misread as a
                // stall (G25) with its process still resident (G21).
                let final_text = turn_final_text(&event, last_assistant.take().as_deref());
                settle_one_shot_turn(&app, &session_id, final_text.as_deref());
            }
            _ => {}
        }
    }
    // Drain whatever the line reader stopped short of (a non-UTF-8 line ends
    // `lines()`), so a door capture still holds every byte, then close it.
    if let Some(id) = door_id.as_deref() {
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
        super::door::close_capture(id);
    }
    tracing::debug!(session_id = %session_id, "fleet headless stdout: EOF");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Pids whose parent is `root`, as sysinfo sees them right now.
    #[cfg(windows)]
    fn children_of(root: u32) -> Vec<Pid> {
        let mut sys = System::new();
        sys.refresh_processes(ProcessesToUpdate::All, true);
        sys.processes()
            .iter()
            .filter(|(_, p)| p.parent() == Some(Pid::from_u32(root)))
            .map(|(pid, _)| *pid)
            .collect()
    }

    #[cfg(windows)]
    fn alive(pid: Pid) -> bool {
        let mut sys = System::new();
        sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        sys.process(pid).is_some()
    }

    /// Closing a headless session must end the tree its root spawned, not just
    /// the root. The test kills only the tree IT spawned: a `cmd` root whose
    /// child is a long `ping`. A root-only kill leaves the `ping` running.
    #[cfg(windows)]
    #[tokio::test]
    async fn pid_killer_ends_the_descendants_of_its_own_root() {
        use crate::engine::cli_process::CliProcessDriver;
        use crate::engine::types::CliArgs;
        use portable_pty::ChildKiller;

        let args = CliArgs {
            command: "cmd".to_string(),
            args: vec!["/C".to_string(), "ping 127.0.0.1 -n 60 > nul".to_string()],
            env_overrides: vec![],
            env_removals: vec![],
            cwd: None,
        };
        let mut driver =
            CliProcessDriver::spawn(&args, std::env::temp_dir()).expect("spawn the test tree");
        driver.close_stdin().await;
        let root = driver.pid().expect("root pid");

        let mut kids = Vec::new();
        for _ in 0..50 {
            kids = children_of(root);
            if !kids.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!kids.is_empty(), "the test root never spawned its child");

        let mut killer = PidKiller(root);
        killer.kill().expect("tree kill");

        let mut survivors = kids.clone();
        for _ in 0..50 {
            survivors.retain(|p| alive(*p));
            if survivors.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            survivors.is_empty(),
            "descendants survived the session kill: {survivors:?}"
        );
        // Idempotent: killing an already-dead session is still Ok.
        killer.kill().expect("second kill of a dead pid is Ok");
    }

    #[test]
    fn pid_killer_on_a_pid_that_does_not_exist_is_ok() {
        use portable_pty::ChildKiller;
        // Windows and Linux pids are multiples of 4 / below pid_max; this
        // value is neither, so no live process carries it.
        let mut killer = PidKiller(u32::MAX - 1);
        assert!(killer.kill().is_ok());
    }

    #[test]
    fn renders_init_assistant_and_result_lines() {
        let init = json!({"type":"system","subtype":"init","model":"claude-sonnet-5"});
        assert_eq!(
            render_event_line(&init).unwrap(),
            "· session started (claude-sonnet-5)"
        );

        let assistant = json!({"type":"assistant","message":{"content":[
            {"type":"text","text":"Working on it."},
            {"type":"tool_use","name":"Bash","input":{}}
        ]}});
        let line = render_event_line(&assistant).unwrap();
        assert!(line.contains("Working on it."));
        assert!(line.contains("● Bash"));

        let result = json!({"type":"result","subtype":"success","num_turns":3});
        assert_eq!(
            render_event_line(&result).unwrap(),
            "— turn complete (success, 3 turns)"
        );
    }

    #[test]
    fn stays_silent_on_tool_results_and_unknown_events() {
        assert!(render_event_line(&json!({"type":"user","message":{}})).is_none());
        assert!(render_event_line(&json!({"type":"stream_event"})).is_none());
        assert!(render_event_line(&json!({"type":"system","subtype":"compact"})).is_none());
    }

    fn argv(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| s.to_string()).collect()
    }

    /// Index of `flag`'s value in `args`, or None.
    fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    }

    #[test]
    fn the_base_argv_pins_the_session_and_carries_the_stream_json_contract() {
        let a = headless_argv("sess-1", &[]);
        assert_eq!(value_of(&a, "--session-id"), Some("sess-1"));
        for flag in [
            "--print",
            "--verbose",
            "--dangerously-skip-permissions",
            "--input-format",
            "--output-format",
        ] {
            assert!(a.iter().any(|x| x == flag), "{flag} missing from {a:?}");
        }
        // Nothing invents a model: with no caller args the session rides the
        // account default, exactly as before.
        assert!(!a.iter().any(|x| x == "--model"));
    }

    #[test]
    fn a_caller_supplied_model_reaches_the_argv_exactly_once() {
        // What `dispatch_into_worktree` passes for an App Master code charter.
        // The id comes from `personas_core::model_ids` — the one door — rather
        // than a dated literal that would rot on the vendor's schedule.
        let opus = personas_core::model_ids::OPUS_CURRENT;
        let a = headless_argv("sess-2", &argv(&["--model", opus]));
        assert_eq!(
            a.iter().filter(|x| *x == "--model").count(),
            1,
            "exactly one --model in {a:?}"
        );
        assert_eq!(value_of(&a, "--model"), Some(opus));
        // …and it lands after the base flags, so the base contract is intact.
        assert_eq!(value_of(&a, "--session-id"), Some("sess-2"));
    }

    #[test]
    fn a_caller_cannot_duplicate_a_flag_the_base_argv_already_set() {
        // `claude` takes the LAST occurrence, so an un-dropped duplicate would
        // silently unpin the session id the registry keyed everything on.
        let opus = personas_core::model_ids::OPUS_CURRENT;
        let a = headless_argv(
            "sess-3",
            &argv(&["--session-id", "hijacked", "--model", opus]),
        );
        assert_eq!(a.iter().filter(|x| *x == "--session-id").count(), 1);
        assert_eq!(value_of(&a, "--session-id"), Some("sess-3"));
        assert!(!a.iter().any(|x| x == "hijacked"));
        assert_eq!(value_of(&a, "--model"), Some(opus));
    }

    #[test]
    fn extra_args_keep_their_order_and_their_positionals() {
        let a = headless_argv(
            "sess-4",
            &argv(&["--model", "m", "--add-dir", "/repo", "--flagless"]),
        );
        let tail: Vec<&str> = a
            .iter()
            .skip_while(|x| *x != "--model")
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            vec!["--model", "m", "--add-dir", "/repo", "--flagless"]
        );
    }

    #[test]
    fn the_turns_final_text_prefers_the_result_events_own_copy() {
        let assistant = json!({"type":"assistant","message":{"content":[
            {"type":"text","text":"Working on it."},
            {"type":"tool_use","name":"Bash","input":{}}
        ]}});
        // Tool calls are not prose — only the text blocks are the closing line.
        assert_eq!(
            assistant_text(&assistant).as_deref(),
            Some("Working on it.")
        );
        assert!(
            assistant_text(&json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","name":"Bash","input":{}}
            ]}}))
            .is_none()
        );

        let result = json!({"type":"result","subtype":"success","result":"FLEET:DONE — shipped"});
        assert_eq!(
            turn_final_text(&result, Some("Working on it.")).as_deref(),
            Some("FLEET:DONE — shipped")
        );
        // The error subtypes carry no `result` field — fall back to the prose
        // the loop captured, or say nothing at all.
        let bare = json!({"type":"result","subtype":"error_during_execution"});
        assert_eq!(
            turn_final_text(&bare, Some("Working on it.")).as_deref(),
            Some("Working on it.")
        );
        assert!(turn_final_text(&bare, None).is_none());
        // An empty `result` is not a final text either.
        let empty = json!({"type":"result","result":"   "});
        assert_eq!(
            turn_final_text(&empty, Some("prose")).as_deref(),
            Some("prose")
        );
    }

    // -- The codex maintenance lane (G48) --------------------------------

    #[test]
    fn the_codex_engine_token_matches_the_door() {
        assert_eq!(
            CODEX_ENGINE,
            crate::commands::infrastructure::app_master_adopt::WORKER_ENGINE_CODEX
        );
    }

    #[test]
    fn codex_events_normalize_onto_the_claude_stream_shape() {
        let started = normalize_codex_event(json!({"type":"thread.started","thread_id":"t1"}));
        assert_eq!(started["type"], "system");
        assert_eq!(started["engine"], CODEX_ENGINE);

        let message = normalize_codex_event(json!({
            "type":"item.completed",
            "item":{"id":"item_0","type":"agent_message","text":"FLEET:DONE — split landed"}
        }));
        assert_eq!(message["type"], "assistant");
        assert_eq!(
            assistant_text(&message).as_deref(),
            Some("FLEET:DONE — split landed")
        );

        let tool = normalize_codex_event(json!({
            "type":"item.started",
            "item":{"id":"item_1","type":"command_execution","command":"cargo test"}
        }));
        assert_eq!(render_event_line(&tool).as_deref(), Some("● cargo test"));

        let done =
            normalize_codex_event(json!({"type":"turn.completed","usage":{"input_tokens":1}}));
        assert_eq!(done["type"], "result");
        assert_eq!(done["subtype"], "success");
        // The result carries no copy of the text, so the settle reads the
        // last agent message — the same path a claude worker's `result` takes.
        assert_eq!(
            turn_final_text(&done, Some("FLEET:DONE — split landed")).as_deref(),
            Some("FLEET:DONE — split landed")
        );

        let failed =
            normalize_codex_event(json!({"type":"turn.failed","error":{"message":"quota"}}));
        assert_eq!(failed["subtype"], "error");

        // A claude event is left exactly as it was.
        let claude =
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}});
        assert_eq!(normalize_codex_event(claude.clone()), claude);
    }

    #[test]
    fn codex_argv_reads_the_prompt_from_stdin_and_names_the_model() {
        let argv = codex_worker_argv(
            Path::new("C:/wt/x"),
            personas_core::model_ids::CODEX_MAINTENANCE,
            Some(personas_core::model_ids::CODEX_DEFAULT_EFFORT),
            false,
        );
        assert_eq!(argv[0], "exec");
        assert!(argv.contains(&"--json".to_string()));
        assert!(argv.contains(&"--skip-git-repo-check".to_string()));
        let m = argv.iter().position(|a| a == "-m").unwrap();
        assert_eq!(argv[m + 1], personas_core::model_ids::CODEX_MAINTENANCE);
        let c = argv.iter().position(|a| a == "-c").unwrap();
        assert_eq!(argv[c + 1], "model_reasoning_effort=\"high\"");
        assert!(
            !codex_worker_argv(Path::new("C:/wt/x"), "gpt-6-sol", None, false)
                .iter()
                .any(|arg| arg == "-c")
        );
        // No positional prompt: the task travels on stdin and closes it.
        assert!(argv.iter().all(|a| !a.contains("Deliver")));
    }

    #[test]
    fn a_codex_override_that_does_not_exist_is_refused_by_name() {
        let missing = std::env::temp_dir().join("personas-no-such-codex-exe");
        std::env::set_var("PERSONAS_CODEX_EXE", &missing);
        let err = resolve_codex_launch().unwrap_err();
        std::env::remove_var("PERSONAS_CODEX_EXE");
        assert!(err.contains("PERSONAS_CODEX_EXE"), "{err}");
    }

    #[test]
    fn headless_user_message_is_line_delimited_json() {
        let line = headless_user_message("do the thing");
        assert!(line.ends_with('\n'));
        let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(v["type"], "user");
        assert_eq!(v["message"]["content"][0]["text"], "do the thing");
    }
}
