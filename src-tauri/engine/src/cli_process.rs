//! Unified CLI process lifecycle driver.
//!
//! Extracts the shared subprocess spawning, line-by-line streaming,
//! PID registration, and cancellation patterns that were previously
//! duplicated across `runner.rs` and `test_runner.rs`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;

use personas_core::types::CliArgs;

// =============================================================================
// Constants
// =============================================================================

/// Maximum bytes read for a single stdout line before truncation.
/// Prevents OOM from CLI processes that emit huge single-line output
/// (binary data, base64 blobs, minified JSON, infinite loops without newlines).
pub(crate) const MAX_LINE_BYTES: usize = 64 * 1024; // 64 KB

/// Env vars that authenticate the Claude Code CLI against an **API account**
/// (credits) instead of the monthly **subscription** OAuth. The CLI is the LLM
/// for every persona execution and evaluation, and the whole app is built to run
/// it on the subscription — so these are stripped from EVERY spawned CLI's
/// environment (whether inherited from the OS or injected by credential
/// resolution). Leaving any of them set silently bills the API account and
/// surfaces as "Credit balance is too low". (User directive 2026-06-11.)
///
/// Also consulted by `runner::credentials` so a vault credential is never
/// injected under one of these names in the first place.
pub const CLI_SUBSCRIPTION_RESERVED_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
];

/// Strip the API-account auth env vars (see [`CLI_SUBSCRIPTION_RESERVED_ENV`])
/// from a `Command` so the spawned Claude CLI falls back to the subscription.
/// Call AFTER applying any env overrides so nothing can re-introduce them.
pub fn force_subscription_auth(cmd: &mut Command) {
    for key in CLI_SUBSCRIPTION_RESERVED_ENV {
        cmd.env_remove(key);
    }
}

/// Apply a [`CliArgs`]' environment to a Claude CLI `Command` in the one safe
/// order: its `env_removals`, then its `env_overrides`, then
/// [`force_subscription_auth`] LAST, so neither the parent env nor an override
/// can put API-account auth back. Every hand-built `Command::new(&cli_args.command)`
/// goes through this instead of repeating the three steps (and forgetting the
/// third, which is how two commands came to bill a metered API key).
pub fn apply_cli_env(cmd: &mut Command, cli_args: &CliArgs) {
    for key in &cli_args.env_removals {
        cmd.env_remove(key);
    }
    for (key, val) in &cli_args.env_overrides {
        cmd.env(key, val);
    }
    force_subscription_auth(cmd);
}

/// Resolve the Claude CLI invocation as `(program, leading_args)`.
///
/// On Windows the legacy path was `cmd /C claude.cmd`, resolved by `cmd` against
/// PATH — fragile in two ways seen on real machines: (1) a *broken* `claude.cmd`
/// earlier on PATH (e.g. a stale nvm-for-Windows global) shadows the working
/// one, and (2) the `claude.cmd` shim itself can vanish from `%APPDATA%\npm`
/// while the actual binary remains (npm/nvm global churn). Either way
/// `cmd /C claude.cmd` fails with "is not recognized" and every execution dies
/// with exit 1.
///
/// To be immune to both, we resolve the **actual `claude.exe`** the shim would
/// invoke (`node_modules\@anthropic-ai\claude-code\bin\claude.exe`) and run it
/// **directly** — no `cmd`, no shim, no PATH lookup. We check the canonical
/// npm-global (`%APPDATA%\npm`) first, then each PATH entry. Only if no real
/// `claude.exe` is found do we fall back to the legacy `cmd /C claude.cmd`.
///
/// This is THE single source of the Claude invocation — execution, evaluation,
/// companion/brain, and memory passes all route through it.
pub fn claude_cli_invocation() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        if let Some(exe) = resolve_claude_exe_windows() {
            return (exe, Vec::new());
        }
        // Legacy fallback — let `cmd` resolve the shim via PATH.
        (
            "cmd".to_string(),
            vec!["/C".to_string(), "claude.cmd".to_string()],
        )
    }
    #[cfg(not(windows))]
    {
        ("claude".to_string(), Vec::new())
    }
}

/// Absolute path to the real `claude.exe`, searching install layouts in
/// preference order. `None` if not found.
///
/// 1. **Native installer** — `%USERPROFILE%\.local\bin\claude.exe`. The
///    user migrated to this install (2026-06-11) and removed the npm global,
///    so it is checked FIRST: when both exist the native one is the one the
///    user maintains.
/// 2. **npm-global layout** — `%APPDATA%\npm\node_modules\@anthropic-ai\
///    claude-code\bin\claude.exe` (the binary the `claude.cmd` shim forwards
///    to).
/// 3. **PATH scan** — each PATH entry, as plain `<dir>\claude.exe` first,
///    then the npm layout under `<dir>`.
/// Canonical Windows resolver for the real `claude.exe`. `pub(crate)` so Fleet's
/// PTY spawn (`commands::fleet::pty`) shares this ONE source of truth instead of
/// keeping its own lookup — see that module for why a separate npm-only search
/// stranded native-installer users.
#[cfg(windows)]
pub fn resolve_claude_exe_windows() -> Option<String> {
    fn ok(p: std::path::PathBuf) -> Option<String> {
        if p.exists() {
            p.to_str().map(str::to_string)
        } else {
            None
        }
    }

    // 1) Native installer.
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let native = std::path::PathBuf::from(home)
            .join(".local")
            .join("bin")
            .join("claude.exe");
        if let Some(s) = ok(native) {
            return Some(s);
        }
    }

    let rel = std::path::Path::new("node_modules")
        .join("@anthropic-ai")
        .join("claude-code")
        .join("bin")
        .join("claude.exe");

    // 2) Canonical npm-global dir.
    if let Some(appdata) = std::env::var_os("APPDATA") {
        if let Some(s) = ok(std::path::PathBuf::from(appdata).join("npm").join(&rel)) {
            return Some(s);
        }
    }

    // 3) PATH entries — plain exe (covers any custom install dir on PATH),
    //    then the npm layout.
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if let Some(s) = ok(dir.join("claude.exe")) {
                return Some(s);
            }
            if let Some(s) = ok(dir.join(&rel)) {
                return Some(s);
            }
        }
    }
    None
}

/// Absolute path to xAI's Grok Build CLI (`grok`), the second engine of
/// Athena's hybrid-LLM lane. `None` when no binary is found — a designed
/// product state the caller reports as "not installed", never an error.
///
/// Resolution order, first hit wins:
/// 1. `PERSONAS_GROK_EXE` — when set it is the whole answer: a path that does
///    not exist yields `None` rather than falling through, so an operator (or
///    a test) can point at a bogus path to exercise the fallback ladder.
/// 2. The CLI's own installer location, `~/.grok/bin/grok(.exe)`.
/// 3. `PATH`.
///
/// Sibling of [`resolve_claude_exe_windows`], kept beside it so the two
/// engines' binary lookups cannot drift into different files.
pub fn resolve_grok_exe() -> Option<PathBuf> {
    resolve_grok_exe_from(
        std::env::var_os("PERSONAS_GROK_EXE"),
        dirs::home_dir(),
        std::env::var_os("PATH"),
    )
}

/// The pure core of [`resolve_grok_exe`]: same ladder, inputs injected so a
/// test never has to mutate the process environment.
pub fn resolve_grok_exe_from(
    env_override: Option<std::ffi::OsString>,
    home: Option<PathBuf>,
    path: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { "grok.exe" } else { "grok" };
    if let Some(p) = env_override {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    if let Some(home) = home {
        let p = home.join(".grok").join("bin").join(exe_name);
        if p.is_file() {
            return Some(p);
        }
    }
    let path = path?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(exe_name))
        .find(|p| p.is_file())
}

/// Watchdog timeout: if no newline arrives within this duration, the line
/// read is aborted and whatever has been buffered so far is returned.
/// Prevents indefinite hangs from processes that produce output without newlines.
/// Set generously to accommodate initial API latency + model reasoning time.
pub(crate) const LINE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

// =============================================================================
// read_line_limited -- robust per-line reader with size + time guards
// =============================================================================

/// Outcome of one bounded line read.
///
/// The distinction between [`Eof`](LineRead::Eof) and
/// [`Silence`](LineRead::Silence) is the whole point of this type. Both used to
/// collapse into `Ok(None)`, so a read loop could not tell "the child closed
/// its stdout, it is finishing" from "the child has said nothing for minutes
/// and its pipe is still open" — and every caller treated the second case as
/// the first, breaking out of the loop and then blocking forever on a `wait()`
/// that would never return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineRead {
    /// A complete line (or a size/time-capped prefix carrying its marker
    /// suffix). Data arrived, so the child is alive and talking.
    Line(String),
    /// The stream closed. The child has exited or is about to.
    Eof,
    /// Nothing arrived for the whole silence window AND the stream never
    /// closed. The child is still holding its pipe open with nothing to say:
    /// wedged, not finishing.
    Silence,
}

/// Read the next line from a buffered reader with per-line size and time limits.
///
/// Returns `Ok(Some(line))` for each line, `Ok(None)` at EOF **or** on a
/// silence timeout. Kept for the callers that genuinely cannot act on the
/// difference (they drain a short-lived one-shot CLI and then `finish()` it);
/// anything that must not block forever should use [`read_line_within`], which
/// reports [`LineRead::Silence`] separately.
pub async fn read_line_limited<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<String>> {
    match read_line_within(reader, LINE_READ_TIMEOUT).await? {
        LineRead::Line(line) => Ok(Some(line)),
        LineRead::Eof | LineRead::Silence => Ok(None),
    }
}

/// Why a bounded read stopped short of the line the child was writing.
///
/// The reason travels BESIDE the bytes, never inside them. A reader that says
/// "this is only a prefix" by appending text to the prefix has written its own
/// metadata into somebody else's record — which is correct for a sink that can
/// only ever append and display, and destructive for a sink that parses. The
/// two cannot be served by one in-band decision, so the decision is not made
/// here: it is reported here and made per sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clip {
    /// `MAX_LINE_BYTES` was reached before the newline.
    SizeCap { at_bytes: usize },
    /// The silence window expired with a partial line buffered.
    SilenceWindow { at_bytes: usize },
}

impl Clip {
    /// How many bytes of the child's line this prefix actually carries.
    pub fn at_bytes(self) -> usize {
        match self {
            Clip::SizeCap { at_bytes } | Clip::SilenceWindow { at_bytes } => at_bytes,
        }
    }

    /// The in-band suffix an append-only display sink wants, and the only sink
    /// that may have it. Applied by [`read_line_within`] for the callers that
    /// are display sinks and nothing else.
    pub fn in_band_marker(self) -> &'static str {
        match self {
            Clip::SizeCap { .. } => "...[truncated]",
            Clip::SilenceWindow { .. } => "...[timeout]",
        }
    }
}

/// Read the next line, reporting any clip OUT OF BAND.
///
/// The window applies to each `fill_buf`, not to the whole line: a line that
/// dribbles in resets it on every chunk. So `Silence` means "not one byte for
/// the full window", never "this line is taking a while". A partial line held
/// when the window expires is still returned as a `Line` — data *did* arrive,
/// and the caller's next read opens a fresh window that will report `Silence`
/// if the child is truly wedged.
///
/// The returned text is **exactly the bytes received**: a line that hit
/// `MAX_LINE_BYTES` or the silence window comes back as its untouched prefix,
/// with the reason in the second element. Each sink then applies its own
/// policy — a display sink appends a marker (see [`Clip::in_band_marker`]), a
/// parsing sink refuses the record rather than being handed a mutant it will
/// silently drop.
pub async fn read_line_within_oob<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    silence_timeout: std::time::Duration,
) -> std::io::Result<(LineRead, Option<Clip>)> {
    read_line_within_capped_oob(reader, silence_timeout, MAX_LINE_BYTES).await
}

/// [`read_line_within_oob`] with a caller-chosen byte cap instead of
/// [`MAX_LINE_BYTES`].
///
/// For a PARSING sink whose protocol legitimately carries one very long line:
/// the build session's stream-json `assistant` / `result` envelopes hold the
/// model's whole reply on a single line, and a one-shot design pass routinely
/// writes 60-90 KB of events in one reply. At the 64 KB default that line came
/// back as a clipped prefix, failed to parse, and the turn's every event was
/// lost — the build then "made no progress" and stalled (2026-09-25, kp
/// requirement-driven hires). The cap is still a cap: pick the largest line
/// the protocol can honestly produce, not "unbounded".
pub async fn read_line_within_capped_oob<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    silence_timeout: std::time::Duration,
    max_line_bytes: usize,
) -> std::io::Result<(LineRead, Option<Clip>)> {
    let mut line_buf = Vec::with_capacity(4096);
    let mut truncated = false;

    loop {
        // Apply watchdog timeout to each fill_buf call
        let fill_result = tokio::time::timeout(silence_timeout, reader.fill_buf()).await;

        let available = match fill_result {
            Ok(Ok(buf)) => buf,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                // Watchdog timeout -- no newline within the time limit
                if line_buf.is_empty() {
                    // Nothing buffered and nothing arrived: the stream is
                    // OPEN and silent. Not EOF -- the child never closed it.
                    return Ok((LineRead::Silence, None));
                }
                let at_bytes = line_buf.len();
                let s = String::from_utf8_lossy(&line_buf).into_owned();
                return Ok((LineRead::Line(s), Some(Clip::SilenceWindow { at_bytes })));
            }
        };

        if available.is_empty() {
            // EOF
            if line_buf.is_empty() {
                return Ok((LineRead::Eof, None));
            }
            return Ok((
                LineRead::Line(String::from_utf8_lossy(&line_buf).into_owned()),
                None,
            ));
        }

        // Search for newline in the available buffer
        let (consumed, found_newline) =
            if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
                // Copy up to newline (excluding the newline itself)
                let take = nl_pos;
                if !truncated && line_buf.len() + take <= max_line_bytes {
                    line_buf.extend_from_slice(&available[..take]);
                } else if !truncated {
                    // Partial fit -- fill up to the limit
                    let remaining = max_line_bytes - line_buf.len();
                    line_buf.extend_from_slice(&available[..remaining]);
                    truncated = true;
                }
                (nl_pos + 1, true) // +1 to consume the newline
            } else {
                // No newline found -- take the whole buffer
                let take = available.len();
                if !truncated && line_buf.len() + take <= max_line_bytes {
                    line_buf.extend_from_slice(available);
                } else if !truncated {
                    let remaining = max_line_bytes.saturating_sub(line_buf.len());
                    if remaining > 0 {
                        line_buf.extend_from_slice(&available[..remaining]);
                    }
                    truncated = true;
                }
                (take, false)
            };

        reader.consume(consumed);

        if found_newline {
            let at_bytes = line_buf.len();
            let s = String::from_utf8_lossy(&line_buf).into_owned();
            let clip = truncated.then_some(Clip::SizeCap { at_bytes });
            return Ok((LineRead::Line(s), clip));
        }
    }
}

/// The in-band form, for display-only callers.
///
/// Identical to [`read_line_within_oob`] except that a clipped prefix comes
/// back with its marker already appended. Every caller that only ever writes
/// the string to an append-only surface wants this; a caller that parses the
/// string, or forwards it to something that does, wants the `_oob` form,
/// because this one mutates the record to carry the reader's metadata.
pub async fn read_line_within<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    silence_timeout: std::time::Duration,
) -> std::io::Result<LineRead> {
    match read_line_within_oob(reader, silence_timeout).await? {
        (LineRead::Line(mut s), Some(clip)) => {
            s.push_str(clip.in_band_marker());
            Ok(LineRead::Line(s))
        }
        (other, _) => Ok(other),
    }
}

// =============================================================================
// spawn_headless_claude -- shared envelope for one-shot headless LLM calls
// =============================================================================

/// Spawn a one-shot headless Claude CLI process for the "scan/compose/generate"
/// family of commands (idea scans, task execution, twin bio/wiki generation,
/// context/KPI/use-case scans). Owns the entire spawn envelope that used to be
/// hand-rolled at each call site: `build_cli_args` + `--model` override,
/// Windows `CREATE_NO_WINDOW`, the env_removals/env_overrides loops, the spawn
/// error mapping, and a detached stdin-writer task that streams `prompt_text`
/// to the child off the calling task (avoids the classic pipe deadlock where a
/// full stdout buffer blocks the child while the caller is still writing
/// stdin).
///
/// `force_subscription_auth` is baked in unconditionally. Before this helper,
/// some call sites called it explicitly ("parity with every other headless
/// spawn") and some forgot to — meaning idea scans, task executions, and twin
/// generations could silently fall back to pay-as-you-go API billing instead
/// of the user's Claude subscription. Folding it into the shared spawn path
/// closes that gap for every caller, with no opt-out.
///
/// `exec_dir` sets the child's working directory (`None` inherits the
/// caller's cwd — used by twin's one-shot bio/wiki helpers, which don't need
/// a project root). `capture_stderr` pipes stderr for the caller to consume
/// (e.g. into a ring buffer + live-log tee); pass `false` to discard it via
/// `Stdio::null()`. `extra_args` appends any caller-specific CLI flags after
/// `--model` (e.g. task_executor's `--worktree <name>`); pass `&[]` when none.
pub fn spawn_headless_claude(
    prompt_text: String,
    model: &str,
    extra_args: &[String],
    exec_dir: Option<&std::path::Path>,
    capture_stderr: bool,
) -> Result<tokio::process::Child, personas_core::error::AppError> {
    spawn_headless_claude_tier(
        prompt_text,
        model,
        super::prompt::DEFAULT_EFFORT,
        extra_args,
        exec_dir,
        capture_stderr,
    )
}

/// The argv + env a headless one-shot spawn uses: `build_cli_args` with a
/// [`ModelProfile`](personas_core::types::ModelProfile) carrying `model` and
/// `effort`, so the builder emits exactly ONE `--effort` and ONE `--model`
/// (appending either through `extra_args` would duplicate the flag), then
/// `extra_args`. Pure, so the flag count is testable without a process.
pub fn headless_claude_args(model: &str, effort: &str, extra_args: &[String]) -> CliArgs {
    let profile = personas_core::types::ModelProfile {
        model: Some(model.to_string()),
        effort: Some(effort.to_string()),
        ..Default::default()
    };
    let mut cli_args = super::prompt::build_cli_args(None, Some(&profile));
    cli_args.args.extend(extra_args.iter().cloned());
    cli_args
}

/// [`spawn_headless_claude`] with the reasoning effort chosen by the caller
/// (`low` | `medium` | `high`) instead of [`DEFAULT_EFFORT`]. The one spawn
/// path: `spawn_headless_claude` delegates here with the default effort.
///
/// [`DEFAULT_EFFORT`]: super::prompt::DEFAULT_EFFORT
pub fn spawn_headless_claude_tier(
    prompt_text: String,
    model: &str,
    effort: &str,
    extra_args: &[String],
    exec_dir: Option<&std::path::Path>,
    capture_stderr: bool,
) -> Result<tokio::process::Child, personas_core::error::AppError> {
    let cli_args = headless_claude_args(model, effort, extra_args);

    let mut cmd = Command::new(&cli_args.command);
    cmd.args(&cli_args.args)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(if capture_stderr {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        });

    if let Some(dir) = exec_dir {
        cmd.current_dir(dir);
    }

    #[cfg(windows)]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    for key in &cli_args.env_removals {
        cmd.env_remove(key);
    }
    for (key, val) in &cli_args.env_overrides {
        cmd.env(key, val);
    }
    // Mandatory — see doc comment above. No caller may opt out.
    force_subscription_auth(&mut cmd);

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            personas_core::error::AppError::Internal(
                "Claude CLI not found. Install from https://docs.anthropic.com/en/docs/claude-code"
                    .into(),
            )
        } else {
            personas_core::error::AppError::Internal(format!("Failed to spawn Claude CLI: {e}"))
        }
    })?;

    // Write prompt to stdin in a detached task to prevent pipe deadlock.
    if let Some(mut stdin) = child.stdin.take() {
        let prompt_bytes = prompt_text.into_bytes();
        tokio::spawn(async move {
            let _ = stdin.write_all(&prompt_bytes).await;
            let _ = stdin.shutdown().await;
        });
    }

    Ok(child)
}

/// [`spawn_headless_claude_tier`] with the model and effort taken from the
/// call class's row in [`personas_core::model_class`] — the call site names a
/// class, never a model. For the escalating form wrap the attempt in
/// [`with_escalation`] and spawn with [`spawn_headless_claude_route`].
pub fn spawn_headless_claude_class(
    prompt_text: String,
    class: personas_core::model_class::CallClass,
    extra_args: &[String],
    exec_dir: Option<&std::path::Path>,
    capture_stderr: bool,
) -> Result<tokio::process::Child, personas_core::error::AppError> {
    spawn_headless_claude_route(
        prompt_text,
        class.route(),
        extra_args,
        exec_dir,
        capture_stderr,
    )
}

/// Spawn on an already-resolved route (what [`with_escalation`] hands each attempt).
pub fn spawn_headless_claude_route(
    prompt_text: String,
    route: personas_core::model_class::ClassRoute,
    extra_args: &[String],
    exec_dir: Option<&std::path::Path>,
    capture_stderr: bool,
) -> Result<tokio::process::Child, personas_core::error::AppError> {
    spawn_headless_claude_tier(
        prompt_text,
        route.model,
        route.effort,
        extra_args,
        exec_dir,
        capture_stderr,
    )
}

/// How one routed attempt ended, from the caller's point of view.
#[derive(Debug)]
pub enum AttemptError {
    /// The model answered, but the call site's own parser/validator rejected
    /// the output. The ONLY outcome that escalates.
    BadOutput(String),
    /// Spawn failure, timeout, IO — never escalated here; failover owns these.
    Fatal(personas_core::error::AppError),
}

/// How one [`with_escalation`] call ended: the closed set behind the `outcome`
/// field of its `model_routing` event.
#[derive(Debug, Clone, Copy)]
enum RouteOutcome {
    /// The first route's output was accepted.
    Held,
    EscalatedAccepted,
    /// Rejected on a row that names no `escalate_to`.
    Rejected,
    RejectedTwice,
    FatalFirst,
    FatalEscalated,
}

impl RouteOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::EscalatedAccepted => "escalated_accepted",
            Self::Rejected => "rejected",
            Self::RejectedTwice => "rejected_twice",
            Self::FatalFirst => "fatal_first",
            Self::FatalEscalated => "fatal_escalated",
        }
    }
}

/// Run `attempt` on the class's route; if it returns
/// [`AttemptError::BadOutput`] and the row names an `escalate_to`, run it ONCE
/// more on that route. A second `BadOutput`, or any `Fatal`, becomes the
/// error. Callers that book `dev_llm_spend` book the escalated leg with
/// `trigger_kind = "escalation"` themselves — the attempt closure receives the
/// route it is running on.
///
/// Every call that returns records one [`RouteOutcome`] under the
/// `model_routing` target, held calls included, so the table can be re-tuned
/// from each class's hold rate. INFO, because release builds filter there. A
/// future dropped mid-call records no outcome (at most the escalation warning).
pub async fn with_escalation<T, F, Fut>(
    class: personas_core::model_class::CallClass,
    mut attempt: F,
) -> Result<T, personas_core::error::AppError>
where
    F: FnMut(personas_core::model_class::ClassRoute) -> Fut,
    Fut: std::future::Future<Output = Result<T, AttemptError>>,
{
    let first = class.route();
    let mut escalated_to = None;
    let (outcome, result) = match (attempt(first).await, first.escalate_to) {
        (Ok(v), _) => (RouteOutcome::Held, Ok(v)),
        (Err(AttemptError::Fatal(e)), _) => (RouteOutcome::FatalFirst, Err(e)),
        (Err(AttemptError::BadOutput(reason)), None) => (
            RouteOutcome::Rejected,
            Err(personas_core::error::AppError::Validation(format!(
                "{} output rejected on {}: {reason}",
                class.as_str(),
                first.model
            ))),
        ),
        (Err(AttemptError::BadOutput(reason)), Some((model, effort))) => {
            escalated_to = Some(model);
            tracing::warn!(
                target: "model_routing",
                class = class.as_str(),
                from = first.model,
                to = model,
                reason = %reason,
                "escalating one-shot after rejected output"
            );
            let second = personas_core::model_class::ClassRoute {
                model,
                effort,
                escalate_to: None,
            };
            match attempt(second).await {
                Ok(v) => (RouteOutcome::EscalatedAccepted, Ok(v)),
                Err(AttemptError::Fatal(e)) => (RouteOutcome::FatalEscalated, Err(e)),
                Err(AttemptError::BadOutput(reason)) => (
                    RouteOutcome::RejectedTwice,
                    Err(personas_core::error::AppError::Validation(format!(
                        "{} output rejected on {} after escalation: {reason}",
                        class.as_str(),
                        model
                    ))),
                ),
            }
        }
    };
    tracing::info!(
        target: "model_routing",
        class = class.as_str(),
        outcome = outcome.as_str(),
        from = first.model,
        to = escalated_to,
        "routed call finished"
    );
    result
}

/// True when `route` is an escalation leg (its row had no further escalation
/// and it is not the class's first route). Lets a caller tag its spend row.
pub fn is_escalation_leg(
    class: personas_core::model_class::CallClass,
    route: personas_core::model_class::ClassRoute,
) -> bool {
    route != class.route()
}

/// Why [`collect_within`] gave up.
#[derive(Debug)]
pub enum CollectError {
    /// The deadline passed; the child was killed and reaped.
    TimedOut,
    Io(std::io::Error),
}

/// Read the child's stdout to EOF and reap it, within `timeout`. On timeout
/// the child is killed and reaped before returning, so no CLI outlives its
/// budget.
pub async fn collect_within(
    child: &mut tokio::process::Child,
    timeout: std::time::Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>), CollectError> {
    use tokio::io::AsyncReadExt;

    let mut stdout = child.stdout.take();
    let outcome = tokio::time::timeout(timeout, async {
        let mut buf = Vec::new();
        if let Some(out) = stdout.as_mut() {
            out.read_to_end(&mut buf).await?;
        }
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, buf))
    })
    .await;

    match outcome {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(e)) => Err(CollectError::Io(e)),
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(CollectError::TimedOut)
        }
    }
}

// =============================================================================
// run_claude_cli -- shared one-shot "prompt in, text out" envelope
// =============================================================================

/// Run a single-turn, non-interactive Claude CLI call and return the raw
/// stdout text.
///
/// Shared by the memory-review (`commands::core::memories`) and
/// memory-compile (`commands::core::memory_compile`) pipelines, which were
/// previously hand-rolling an identical spawn/timeout/env-strip block each
/// (near-mirror, byte-for-byte equivalent). Deliberately distinct from
/// [`spawn_headless_claude`]: those call sites need `--output-format
/// stream-json` event parsing, while this one wants plain `-p -` text output
/// that the caller regex/JSON-extracts directly, plus a single bounded
/// `--max-turns 1` review/compile pass with the whole response read into one
/// `String` (not streamed to the caller).
///
/// Owns: CLI arg resolution (`claude_cli_invocation`), Windows
/// `CREATE_NO_WINDOW`, the `CLAUDECODE`/`CLAUDE_CODE`/
/// `CLI_SUBSCRIPTION_RESERVED_ENV` strip (subscription-only billing --
/// must not drift between copies), piping the prompt to stdin, reading
/// stdout to EOF under `timeout`, and the kill-on-timeout dance.
///
/// Returns `Err` with `timeout_message` if `timeout` elapses before the CLI
/// exits, or if stdout is empty once it does.
pub async fn run_claude_cli(
    prompt: &str,
    timeout: std::time::Duration,
    timeout_message: &str,
) -> Result<String, personas_core::error::AppError> {
    use personas_core::error::AppError;

    let (command, mut args) = claude_cli_invocation();
    args.extend(
        [
            "-p",
            "-",
            "--max-turns",
            "1",
            "--dangerously-skip-permissions",
        ]
        .iter()
        .map(|s| s.to_string()),
    );

    let mut cmd = Command::new(&command);
    cmd.args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    #[cfg(windows)]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    cmd.env_remove("CLAUDECODE");
    cmd.env_remove("CLAUDE_CODE");
    // Subscription-only billing safety invariant -- never bill the API account.
    force_subscription_auth(&mut cmd);

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::Internal(
                "Claude CLI not found. Install from https://docs.anthropic.com/en/docs/claude-code"
                    .into(),
            )
        } else {
            AppError::Internal(format!("Failed to spawn CLI: {e}"))
        }
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(prompt.as_bytes())
            .await
            .map_err(|e| AppError::Internal(format!("Failed to write prompt to CLI stdin: {e}")))?;
        stdin
            .shutdown()
            .await
            .map_err(|e| AppError::Internal(format!("Failed to close CLI stdin: {e}")))?;
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::Internal("No stdout".into()))?;
    let mut reader = BufReader::new(stdout);
    let mut full_output = String::new();

    let read_result = tokio::time::timeout(timeout, async {
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            full_output.push_str(&line);
            line.clear();
        }
    })
    .await;

    if read_result.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(AppError::Internal(timeout_message.to_string()));
    }
    let _ = child.wait().await;

    if full_output.trim().is_empty() {
        return Err(AppError::Internal("CLI produced no output".into()));
    }

    Ok(full_output)
}

// =============================================================================
// capture_output -- shared one-shot "run it, read both pipes, read the exit"
// =============================================================================

/// What a short one-shot process left behind: both pipes read to EOF and the
/// exit status, so a caller can tell "exited 1 with this stderr" from "printed
/// nothing" without re-deriving either from the other.
#[derive(Debug)]
pub struct CapturedOutput {
    pub stdout: String,
    pub stderr: String,
    pub status: std::process::ExitStatus,
}

/// Run a short one-shot process to completion and capture everything it
/// produced. The probe shape (`<bin> --version`, `grok models`, …): stdin
/// closed, both pipes drained CONCURRENTLY with the wait (an undrained pipe
/// stalls the child at tens of kilobytes), the whole thing bounded by
/// `timeout`, and an explicit kill + reap when it fires rather than trusting
/// drop order.
///
/// Owns the same guarantees as [`CliProcessDriver::spawn`]: argv as an array,
/// `current_dir` from `cli_args.cwd`, `CREATE_NO_WINDOW`, `env_removals` →
/// `env_overrides` → [`force_subscription_auth`], and `kill_on_drop` so a
/// dropped future never leaves the probe running. Deliberately distinct from
/// [`run_claude_cli`], which is Claude-only, writes a prompt to stdin and
/// keeps only stdout.
///
/// `Err` carries a human-readable reason (spawn failure, timeout, pipe read
/// failure); a non-zero exit is NOT an error here — it is a captured outcome
/// the caller reads from `status`, because for a probe "installed but not
/// logged in" and "not installed" are different answers.
/// The parent variables a probed CLI is allowed to see (see [`capture_output`]):
/// binary and shell resolution, the home and config dirs its login lives in,
/// temp, and locale. Deliberately no `PERSONAS_*`, `ANTHROPIC_*` or `XAI_*`.
const PROBE_INHERITED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "SystemRoot",
    "SystemDrive",
    "ComSpec",
    "PATHEXT",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
];

pub async fn capture_output(
    cli_args: &CliArgs,
    timeout: std::time::Duration,
) -> Result<CapturedOutput, String> {
    use tokio::io::AsyncReadExt;

    let program = &cli_args.command;
    let mut cmd = Command::new(program);
    cmd.args(&cli_args.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // A probe dropped mid-wait (caller timeout, cancelled command) must
        // not keep running: the binary being probed is a CLI that may start
        // a login flow or a network fetch on its own.
        .kill_on_drop(true);
    // The child's environment is a set this process chooses, not the parent's
    // environment plus a delta: a probe asks a CLI what it is, and must not
    // hand it the bearer tokens this process carries (`PERSONAS_API_KEY` is
    // set on the parent at startup). Only what a CLI needs to locate itself,
    // its config dir and its login survives.
    cmd.env_clear();
    for key in PROBE_INHERITED_ENV {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    if let Some(dir) = &cli_args.cwd {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    apply_cli_env(&mut cmd, cli_args);

    let mut child = cmd.spawn().map_err(|e| format!("{program}: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{program}: no stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("{program}: no stderr"))?;
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();

    let waited = tokio::time::timeout(timeout, async {
        let (status, out, err) = tokio::join!(
            child.wait(),
            stdout.read_to_end(&mut out_buf),
            stderr.read_to_end(&mut err_buf),
        );
        out.map_err(|e| format!("{program}: read stdout: {e}"))?;
        err.map_err(|e| format!("{program}: read stderr: {e}"))?;
        status.map_err(|e| format!("{program}: wait: {e}"))
    })
    .await;

    let status = match waited {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            // Deterministic reap: kill now and wait for the exit so no zombie
            // is left to the drop.
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(format!(
                "{program} did not answer within {}s",
                timeout.as_secs()
            ));
        }
    };
    Ok(CapturedOutput {
        stdout: String::from_utf8_lossy(&out_buf).into_owned(),
        stderr: String::from_utf8_lossy(&err_buf).into_owned(),
        status,
    })
}

/// The scrubbed child environment for [`CliProcessDriver::spawn_scrubbed`]:
/// nothing inherited, then only what a CLI needs to locate itself and its
/// login ([`PROBE_INHERITED_ENV`], the set [`capture_output`] uses). `scrub` is
/// opt-in per call: every other `CliProcessDriver` spawn still inherits the
/// parent's environment, exactly as before.
fn apply_scrubbed_env(cmd: &mut Command) {
    cmd.env_clear();
    for key in PROBE_INHERITED_ENV {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
}

// =============================================================================
// CliProcessDriver -- unified CLI subprocess lifecycle
// =============================================================================

/// A running CLI subprocess with helpers for PID tracking, stdin delivery,
/// stdout streaming, and cancellation-aware cleanup.
///
/// Created via [`CliProcessDriver::spawn`] or [`CliProcessDriver::spawn_temp`].
pub struct CliProcessDriver {
    pub child: tokio::process::Child,
    pub exec_dir: PathBuf,
    /// Whether `exec_dir` is a temp dir that should be cleaned up on finish.
    owns_exec_dir: bool,
    /// Cached PID (if available).
    pid: Option<u32>,
}

impl CliProcessDriver {
    /// Build and spawn a CLI process, using a caller-provided working directory.
    ///
    /// The directory is NOT cleaned up automatically (the caller manages it).
    pub fn spawn(cli_args: &CliArgs, exec_dir: PathBuf) -> Result<Self, std::io::Error> {
        let child = Self::build_and_spawn(cli_args, &exec_dir)?;
        let pid = child.id();
        Ok(Self {
            child,
            exec_dir,
            owns_exec_dir: false,
            pid,
        })
    }

    /// Build and spawn a CLI process in a fresh temp directory.
    ///
    /// The temp directory is automatically removed when [`finish`] or [`cleanup`]
    /// is called.
    pub fn spawn_temp(cli_args: &CliArgs, temp_prefix: &str) -> Result<Self, String> {
        let exec_dir =
            std::env::temp_dir().join(format!("{}-{}", temp_prefix, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&exec_dir)
            .map_err(|e| format!("Failed to create temp dir: {e}"))?;

        let child = Self::build_and_spawn(cli_args, &exec_dir)
            .map_err(|e| format!("Failed to spawn CLI: {e}"))?;
        let pid = child.id();
        Ok(Self {
            child,
            exec_dir,
            owns_exec_dir: true,
            pid,
        })
    }

    /// [`spawn`](Self::spawn) with a CHOSEN environment instead of the parent's
    /// plus a delta: `env_clear()`, then only what a CLI needs to locate itself
    /// and its login (the same allowlist [`capture_output`] gives a probe), then
    /// `cli_args.env_overrides`. For a long-lived child that is a node script
    /// and not an agent session (lens-scan's `drive.mjs`): it must not inherit
    /// the bearer tokens this process carries (`PERSONAS_API_KEY`).
    pub fn spawn_scrubbed(cli_args: &CliArgs, exec_dir: PathBuf) -> Result<Self, std::io::Error> {
        let child = Self::build_and_spawn_with(cli_args, Some(&exec_dir), true)?;
        let pid = child.id();
        Ok(Self {
            child,
            exec_dir,
            owns_exec_dir: false,
            pid,
        })
    }

    /// Build and spawn a CLI process using the parent process's current working
    /// directory.  The directory is NOT cleaned up automatically.
    ///
    /// This is the simplest variant — suitable for design analysis, reviews,
    /// and other callers that don't need a specific or temp directory.
    pub fn spawn_cwd(cli_args: &CliArgs) -> Result<Self, std::io::Error> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        let child = Self::build_and_spawn_core(cli_args, Some(&cwd))?;
        let pid = child.id();
        Ok(Self {
            child,
            exec_dir: cwd,
            owns_exec_dir: false,
            pid,
        })
    }

    /// Spawn through the chokepoint and hand back the bare child, for a caller
    /// that owns the process lifetime itself (a pool keyed by credential). The
    /// child gets the same argv, stdio and kill_on_drop as every driver spawn;
    /// only the driver's exec-dir cleanup is the caller's.
    pub fn spawn_child(
        cli_args: &CliArgs,
        exec_dir: &PathBuf,
    ) -> Result<tokio::process::Child, std::io::Error> {
        Self::build_and_spawn(cli_args, exec_dir)
    }

    /// Internal: configure and spawn a `tokio::process::Command` from `CliArgs`.
    ///
    /// stderr is sent to null to prevent buffer-full deadlocks on Windows
    /// (the ~4 KB pipe buffer fills up if nobody reads stderr, causing the
    /// child process to block on its next stderr write and hang forever).
    fn build_and_spawn(
        cli_args: &CliArgs,
        exec_dir: &PathBuf,
    ) -> Result<tokio::process::Child, std::io::Error> {
        Self::build_and_spawn_core(cli_args, Some(exec_dir))
    }

    fn build_and_spawn_core(
        cli_args: &CliArgs,
        exec_dir: Option<&PathBuf>,
    ) -> Result<tokio::process::Child, std::io::Error> {
        Self::build_and_spawn_with(cli_args, exec_dir, false)
    }

    /// `scrub`: start from an empty environment plus [`PROBE_INHERITED_ENV`]
    /// instead of the parent's whole environment.
    fn build_and_spawn_with(
        cli_args: &CliArgs,
        exec_dir: Option<&PathBuf>,
        scrub: bool,
    ) -> Result<tokio::process::Child, std::io::Error> {
        let mut cmd = Command::new(&cli_args.command);
        cmd.args(&cli_args.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            // kill_on_drop is the safety net for every path that drops the
            // `Child` without an explicit kill: cancellation, panics, and most
            // importantly the engine ceiling (`run_execution_with_ceiling`)
            // dropping the runner future when `tokio::time::timeout` fires.
            // Without it the underlying `claude` CLI keeps streaming — and
            // billing the user's API account — until the desktop app restarts.
            .kill_on_drop(true);

        if let Some(dir) = exec_dir {
            cmd.current_dir(dir);
        }

        #[cfg(windows)]
        {
            #[allow(unused_imports)]
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }

        if scrub {
            apply_scrubbed_env(&mut cmd);
        }
        // Always force the subscription path — strip any API-account auth that
        // was inherited from the OS env or slipped through env_overrides.
        apply_cli_env(&mut cmd, cli_args);

        cmd.spawn()
    }

    /// Build and spawn with stderr discarded (piped to null).
    /// Useful for test/lab runners that don't need stderr.
    ///
    /// `build_and_spawn_core` (used by [`spawn_temp`]) already defaults stderr
    /// to `Stdio::null()`, so this variant is now behaviorally identical to
    /// `spawn_temp` — kept as a thin alias for call-site stability (see
    /// refactor-bughunt-2026-07-10, tauri-engine-3-10 #6).
    pub fn spawn_temp_no_stderr(cli_args: &CliArgs, temp_prefix: &str) -> Result<Self, String> {
        Self::spawn_temp(cli_args, temp_prefix)
    }

    /// Returns the PID of the child process (if available).
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Register this process's PID in a shared map (for external cancellation).
    pub async fn register_pid(&self, pids: &Mutex<HashMap<String, u32>>, key: &str) {
        if let Some(pid) = self.pid {
            pids.lock().await.insert(key.to_string(), pid);
        }
    }

    /// Unregister this process's PID from the shared map.
    pub async fn unregister_pid(&self, pids: &Mutex<HashMap<String, u32>>, key: &str) {
        pids.lock().await.remove(key);
    }

    /// Write data to the child's stdin and shut it down.
    pub async fn write_stdin(&mut self, data: &[u8]) {
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(data).await;
            let _ = stdin.shutdown().await;
        }
    }

    /// Write a line to the child's stdin without consuming or closing it.
    /// Suitable for multi-turn Q&A where stdin must remain open for subsequent writes.
    pub async fn write_stdin_line(&mut self, data: &[u8]) -> Result<(), std::io::Error> {
        if let Some(stdin) = self.child.stdin.as_mut() {
            stdin.write_all(data).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stdin already consumed or closed",
            ))
        }
    }

    /// Close stdin without writing anything.
    pub async fn close_stdin(&mut self) {
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.shutdown().await;
        }
    }

    /// Take stdout, returning a `BufReader` suitable for `read_line_limited`.
    pub fn take_stdout_reader(&mut self) -> Option<BufReader<tokio::process::ChildStdout>> {
        self.child.stdout.take().map(BufReader::new)
    }

    /// Take stderr for background collection.
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// Check whether a cancellation flag is set.
    pub fn is_cancelled(cancelled: &Arc<AtomicBool>) -> bool {
        cancelled.load(Ordering::Acquire)
    }

    /// Kill the child process and wait for it to exit.
    pub async fn kill(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }

    /// Wait for the child to exit naturally.
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    /// Clean up the temp directory (if owned). Called automatically by `finish`.
    pub fn cleanup_dir(&self) {
        if self.owns_exec_dir {
            let _ = std::fs::remove_dir_all(&self.exec_dir);
        }
    }

    /// Wait for exit and clean up temp dir. Returns exit status.
    pub async fn finish(mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await;
        self.cleanup_dir();
        status
    }
}

/// A driver that owns its temp dir removes it however it goes out of scope.
///
/// `finish` was the only door that cleaned up, and most callers never walk
/// through it: `cli_capabilities::probe` kills its driver and returns, and every
/// early `?` or timeout in the 13 `spawn_temp` callers drops the driver instead.
/// Each of those left a `personas-capprobe-*` (or sibling) directory in the
/// system temp dir: 421 of them on 2026-09-14. `cleanup_dir` is idempotent, so
/// `finish` followed by this drop is harmless.
impl Drop for CliProcessDriver {
    fn drop(&mut self) {
        self.cleanup_dir();
    }
}

impl CliProcessDriver {
    /// Collect all stdout as lines using `AsyncBufReadExt::next_line` with a timeout.
    /// Simpler than `read_line_limited` -- suited for test/lab runners that don't
    /// need per-line truncation guards.
    pub async fn collect_lines_with_timeout<F>(
        &mut self,
        timeout: std::time::Duration,
        mut on_line: F,
    ) -> Result<(), String>
    where
        F: FnMut(&str),
    {
        let stdout = self.child.stdout.take().ok_or("No stdout")?;
        let mut reader = BufReader::new(stdout).lines();

        let result = tokio::time::timeout(timeout, async {
            while let Ok(Some(line)) = reader.next_line().await {
                on_line(&line);
            }
        })
        .await;

        if result.is_err() {
            return Err(format!("CLI timed out after {} seconds", timeout.as_secs()));
        }

        Ok(())
    }
}

// =============================================================================
// Tests — pin the subscription-auth guarantee (user directive 2026-06-11):
// no spawned CLI may inherit or be handed API-account auth env vars.
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use personas_core::model_class::CallClass;

    #[tokio::test]
    async fn bad_output_escalates_once_to_the_rows_target() {
        let mut seen = Vec::new();
        let out = with_escalation(CallClass::Extract, |r| {
            seen.push(r.model);
            let n = seen.len();
            async move {
                if n == 1 {
                    Err(AttemptError::BadOutput("no json".into()))
                } else {
                    Ok(r.model)
                }
            }
        })
        .await
        .unwrap();
        let (to, _) = CallClass::Extract.route().escalate_to.unwrap();
        assert_eq!(out, to);
        assert_eq!(seen, vec![CallClass::Extract.route().model, to]);
    }

    #[tokio::test]
    async fn fatal_and_unescalatable_rows_never_retry() {
        let mut calls = 0;
        let r = with_escalation(CallClass::Extract, |_| {
            calls += 1;
            async {
                Err::<(), _>(AttemptError::Fatal(
                    personas_core::error::AppError::Internal("spawn".into()),
                ))
            }
        })
        .await;
        assert!(r.is_err());
        assert_eq!(calls, 1, "Fatal belongs to failover, not escalation");

        let mut calls = 0;
        let r = with_escalation(CallClass::Title, |_| {
            calls += 1;
            async { Err::<(), _>(AttemptError::BadOutput("x".into())) }
        })
        .await;
        assert!(matches!(
            r,
            Err(personas_core::error::AppError::Validation(_))
        ));
        assert_eq!(calls, 1, "Title has no escalate_to");
    }

    /// The `outcome` records the current thread emits under `model_routing`,
    /// as (level, field name -> value). A hand-written subscriber because this
    /// crate does not depend on `tracing-subscriber`.
    #[derive(Clone, Default)]
    struct OutcomeCapture(std::sync::Arc<std::sync::Mutex<Vec<CapturedEvent>>>);

    type CapturedEvent = (
        tracing::Level,
        std::collections::BTreeMap<&'static str, String>,
    );

    struct Fields(std::collections::BTreeMap<&'static str, String>);

    impl tracing::field::Visit for Fields {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name(), value.to_string());
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name(), format!("{value:?}"));
        }
    }

    impl tracing::Subscriber for OutcomeCapture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = Fields(Default::default());
            event.record(&mut fields);
            if event.metadata().target() == "model_routing" && fields.0.contains_key("outcome") {
                let level = *event.metadata().level();
                self.0.lock().unwrap().push((level, fields.0));
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Every return path records exactly one outcome, so a class's hold rate
    /// has a denominator.
    #[tokio::test]
    async fn every_routed_call_records_exactly_one_outcome() {
        const SECRET: &str = "model text that must stay out of the outcome";
        let ok = || Ok(SECRET);
        let bad = || Err(AttemptError::BadOutput(SECRET.into()));
        let fatal = || {
            Err(AttemptError::Fatal(
                personas_core::error::AppError::Internal(SECRET.into()),
            ))
        };

        let capture = OutcomeCapture::default();
        let _guard = tracing::subscriber::set_default(capture.clone());
        // A sibling test on another thread may register the callsite first and
        // cache it as disabled: register it here, then recompute the cache.
        let _ = with_escalation(CallClass::Extract, |_| async move { ok() }).await;
        tracing::callsite::rebuild_interest_cache();

        // Title's row names no `escalate_to`; Extract's does.
        let (extract, title) = (CallClass::Extract, CallClass::Title);
        let cases = [
            ("held", extract, vec![ok()]),
            ("escalated_accepted", extract, vec![bad(), ok()]),
            ("rejected", title, vec![bad()]),
            ("rejected_twice", extract, vec![bad(), bad()]),
            ("fatal_first", extract, vec![fatal()]),
            ("fatal_escalated", extract, vec![bad(), fatal()]),
        ];
        for (outcome, class, script) in cases {
            capture.0.lock().unwrap().clear();
            let attempts = script.len();
            let mut script = script.into_iter();
            let mut calls = 0;
            let _ = with_escalation(class, |_| {
                calls += 1;
                let answer = script.next().expect("no attempt beyond the script");
                async move { answer }
            })
            .await;
            assert_eq!(calls, attempts, "{outcome}");

            let events = capture.0.lock().unwrap().clone();
            assert_eq!(events.len(), 1, "{outcome}: {events:?}");
            let (level, fields) = &events[0];
            // Release builds filter at `info` (`default_filter_directives`).
            assert_eq!(*level, tracing::Level::INFO, "{outcome}");
            let mut expected = std::collections::BTreeMap::from([
                ("message", "routed call finished".to_string()),
                ("class", class.as_str().to_string()),
                ("outcome", outcome.to_string()),
                ("from", class.route().model.to_string()),
            ]);
            if attempts == 2 {
                let (to, _) = class.route().escalate_to.unwrap();
                expected.insert("to", to.to_string());
            }
            // Equality, not containment: no prompt, output or reason field.
            assert_eq!(*fields, expected, "{outcome}");
        }
    }

    #[test]
    fn escalation_leg_is_recognised() {
        let first = CallClass::Sql.route();
        let (m, e) = first.escalate_to.unwrap();
        assert!(!is_escalation_leg(CallClass::Sql, first));
        assert!(is_escalation_leg(
            CallClass::Sql,
            personas_core::model_class::ClassRoute {
                model: m,
                effort: e,
                escalate_to: None
            }
        ));
    }

    /// A child that outlives its budget is killed, not abandoned.
    #[tokio::test]
    async fn collect_within_kills_on_timeout() -> Result<(), std::io::Error> {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        let mut child = cmd
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let started = std::time::Instant::now();
        let outcome = collect_within(&mut child, std::time::Duration::from_millis(300)).await;
        assert!(matches!(outcome, Err(CollectError::TimedOut)));
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(
            child.try_wait()?.is_some(),
            "the child must have exited (killed) by the time the timeout returns"
        );
        Ok(())
    }

    fn flag_values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].as_str())
            .collect()
    }

    /// The tiered spawn emits exactly one `--effort` and one `--model`, with
    /// the values the caller passed, and keeps caller extras after them.
    #[test]
    fn headless_args_carry_one_effort_and_one_model() {
        let extra = vec!["--worktree".to_string(), "wt".to_string()];
        let args = headless_claude_args("claude-test-model", "low", &extra).args;
        assert_eq!(flag_values(&args, "--effort"), ["low"]);
        assert_eq!(flag_values(&args, "--model"), ["claude-test-model"]);
        assert_eq!(flag_values(&args, "--worktree"), ["wt"]);
        let model_at = args.iter().position(|a| a == "--model");
        let extra_at = args.iter().position(|a| a == "--worktree");
        assert!(model_at < extra_at, "extras follow the model flag");
    }

    /// The legacy spawn keeps its old argv: default effort, one model flag.
    #[test]
    fn headless_args_default_effort_is_unchanged() {
        let args = headless_claude_args(
            "claude-test-model",
            super::super::prompt::DEFAULT_EFFORT,
            &[],
        )
        .args;
        assert_eq!(flag_values(&args, "--effort"), ["medium"]);
        assert_eq!(flag_values(&args, "--model"), ["claude-test-model"]);
    }

    /// Explicit env state of a Command: `Some(val)` = set, `None` = removed.
    fn env_entry(cmd: &Command, key: &str) -> Option<Option<String>> {
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| k.to_string_lossy() == key)
            .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn force_subscription_auth_strips_every_reserved_var() {
        let mut cmd = Command::new("claude");
        force_subscription_auth(&mut cmd);
        for key in CLI_SUBSCRIPTION_RESERVED_ENV {
            assert_eq!(
                env_entry(&cmd, key),
                Some(None),
                "{key} must be explicitly removed so an inherited OS value cannot leak"
            );
        }
    }

    #[test]
    fn force_subscription_auth_wins_over_prior_env_overrides() {
        // Simulates a vault credential or OS env injecting API auth BEFORE the
        // strip runs — the documented "call AFTER overrides" contract.
        let mut cmd = Command::new("claude");
        cmd.env("ANTHROPIC_API_KEY", "sk-poisoned");
        cmd.env("ANTHROPIC_AUTH_TOKEN", "tok-poisoned");
        cmd.env("ANTHROPIC_BASE_URL", "https://api.example.com");
        force_subscription_auth(&mut cmd);
        for key in CLI_SUBSCRIPTION_RESERVED_ENV {
            assert_eq!(
                env_entry(&cmd, key),
                Some(None),
                "{key} survived the strip despite being overridden earlier"
            );
        }
    }

    /// End-to-end: a poisoned `CliArgs.env_overrides` must NOT reach the child.
    /// Spawns the system shell (not claude) and reads its actual environment.
    #[tokio::test]
    async fn spawned_child_env_has_no_api_auth() {
        #[cfg(windows)]
        let (program, args) = ("cmd".to_string(), vec!["/C".to_string(), "set".to_string()]);
        #[cfg(not(windows))]
        let (program, args) = ("sh".to_string(), vec!["-c".to_string(), "env".to_string()]);

        let cli_args = CliArgs {
            command: program,
            args,
            env_overrides: vec![
                ("ANTHROPIC_API_KEY".to_string(), "sk-poisoned".to_string()),
                ("PERSONAS_TEST_CONTROL".to_string(), "1".to_string()),
            ],
            env_removals: vec![],
            cwd: None,
        };

        let mut driver = CliProcessDriver::spawn(&cli_args, std::env::temp_dir())
            .expect("failed to spawn system shell");
        driver.close_stdin().await;

        let mut lines: Vec<String> = Vec::new();
        driver
            .collect_lines_with_timeout(std::time::Duration::from_secs(30), |l| {
                lines.push(l.to_string());
            })
            .await
            .expect("shell env dump timed out");
        let _ = driver.wait().await;

        // Control var proves overrides reach the child and output was captured.
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("PERSONAS_TEST_CONTROL=")),
            "control env var missing — env dump not captured (lines: {})",
            lines.len()
        );
        for key in CLI_SUBSCRIPTION_RESERVED_ENV {
            let prefix = format!("{key}=");
            assert!(
                !lines.iter().any(|l| l.starts_with(&prefix)),
                "{key} leaked into the spawned child's environment"
            );
        }
    }

    // -- Silence vs EOF (cli-hang-timeout) ---------------------------------
    //
    // A wedged CLI and a finishing CLI used to look identical to the read
    // loop. These pin the difference. `tokio::io::duplex` gives a real async
    // stream whose write half we control: dropping it closes the pipe (EOF),
    // holding it open with nothing written is silence.

    const TEST_SILENCE: std::time::Duration = std::time::Duration::from_millis(200);

    #[tokio::test]
    async fn a_quiet_stream_that_then_closes_reads_as_eof_not_silence() {
        let (client, server) = tokio::io::duplex(256);
        tokio::spawn(async move {
            // Silent for a while — but well inside the window — then the
            // child exits and its pipe closes.
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            drop(server);
        });
        let mut reader = BufReader::new(client);
        assert_eq!(
            read_line_within(&mut reader, TEST_SILENCE).await.unwrap(),
            LineRead::Eof,
            "a process that goes quiet and then exits must NOT look wedged"
        );
    }

    #[tokio::test]
    async fn a_stream_that_never_speaks_and_never_closes_reads_as_silence() {
        let (client, server) = tokio::io::duplex(256);
        // Deliberately held open for the whole test: this is the wedged child.
        let _pipe_stays_open = server;
        let mut reader = BufReader::new(client);
        assert_eq!(
            read_line_within(&mut reader, TEST_SILENCE).await.unwrap(),
            LineRead::Silence,
            "an open, silent pipe is a wedged child, not EOF"
        );
    }

    #[tokio::test]
    async fn chunks_arriving_slowly_keep_resetting_the_window() {
        let (client, server) = tokio::io::duplex(256);
        tokio::spawn(async move {
            let mut server = server;
            // Each chunk lands inside the window; the total (5 x 120ms)
            // exceeds it. A slow-but-healthy turn must survive.
            for chunk in ["he", "ll", "o w", "orl", "d\n"] {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                let _ = server.write_all(chunk.as_bytes()).await;
                let _ = server.flush().await;
            }
        });
        let mut reader = BufReader::new(client);
        assert_eq!(
            read_line_within(&mut reader, TEST_SILENCE).await.unwrap(),
            LineRead::Line("hello world".to_string()),
        );
    }

    #[tokio::test]
    async fn a_partial_line_at_the_window_still_returns_its_prefix() {
        let (client, server) = tokio::io::duplex(256);
        tokio::spawn(async move {
            let mut server = server;
            let _ = server.write_all(b"half a line, no newline").await;
            let _ = server.flush().await;
            // Then wedge: never finish the line, never close.
            std::future::pending::<()>().await;
        });
        let mut reader = BufReader::new(client);
        let out = read_line_within(&mut reader, TEST_SILENCE).await.unwrap();
        match out {
            LineRead::Line(s) => {
                assert!(s.starts_with("half a line"), "prefix lost: {s}");
                assert!(s.ends_with("...[timeout]"), "missing marker: {s}");
            }
            other => panic!("expected the buffered prefix back, got {other:?}"),
        }
    }

    /// TARGET T1, reader half (separate when it moves): a line that hit the
    /// byte cap comes back as its UNTOUCHED prefix, with the reason beside it.
    #[tokio::test]
    async fn t1_the_oob_reader_reports_a_size_clip_beside_unmutated_bytes() {
        let oversize = "y".repeat(MAX_LINE_BYTES + 4096);
        let (client, server) = tokio::io::duplex(8192);
        tokio::spawn(async move {
            let mut server = server;
            let _ = server.write_all(oversize.as_bytes()).await;
            let _ = server.write_all(b"\n").await;
            let _ = server.flush().await;
            std::future::pending::<()>().await;
        });
        let mut reader = BufReader::new(client);
        let (out, clip) = read_line_within_oob(&mut reader, TEST_SILENCE)
            .await
            .unwrap();
        let clip = clip.expect("the cap fired and was not reported");
        assert!(matches!(clip, Clip::SizeCap { .. }));
        assert_eq!(clip.at_bytes(), MAX_LINE_BYTES);
        match out {
            LineRead::Line(s) => {
                assert!(
                    !s.contains("...[truncated]"),
                    "the reader wrote its own metadata into the record"
                );
                assert_eq!(s.len(), MAX_LINE_BYTES, "the prefix was not the raw bytes");
            }
            other => panic!("expected the prefix back, got {other:?}"),
        }
    }

    /// A parsing sink that picked a larger cap gets a line over the 64 KB
    /// default back WHOLE — the build session's 80 KB stream-json envelope
    /// case — and the cap it picked still fires above that.
    #[tokio::test]
    async fn a_caller_chosen_cap_returns_a_line_over_the_default_whole() {
        let long = "z".repeat(MAX_LINE_BYTES + 20_000);
        let expected = long.clone();
        let (client, server) = tokio::io::duplex(8192);
        tokio::spawn(async move {
            let mut server = server;
            let _ = server.write_all(long.as_bytes()).await;
            let _ = server.write_all(b"\n").await;
            let _ = server.write_all("w".repeat(2048).as_bytes()).await;
            let _ = server.write_all(b"\n").await;
            let _ = server.flush().await;
            std::future::pending::<()>().await;
        });
        let mut reader = BufReader::new(client);
        let (out, clip) =
            read_line_within_capped_oob(&mut reader, TEST_SILENCE, 4 * MAX_LINE_BYTES)
                .await
                .unwrap();
        assert!(
            clip.is_none(),
            "a line under the chosen cap must not be clipped"
        );
        match out {
            LineRead::Line(s) => assert_eq!(s, expected),
            other => panic!("expected the whole line, got {other:?}"),
        }
        let (_, clip) = read_line_within_capped_oob(&mut reader, TEST_SILENCE, 1024)
            .await
            .unwrap();
        assert_eq!(clip, Some(Clip::SizeCap { at_bytes: 1024 }));
    }

    /// TARGET T1, the silence half of the reader.
    #[tokio::test]
    async fn t1_the_oob_reader_reports_a_silence_clip_beside_unmutated_bytes() {
        let (client, server) = tokio::io::duplex(256);
        tokio::spawn(async move {
            let mut server = server;
            let _ = server.write_all(b"half a line, no newline").await;
            let _ = server.flush().await;
            std::future::pending::<()>().await;
        });
        let mut reader = BufReader::new(client);
        let (out, clip) = read_line_within_oob(&mut reader, TEST_SILENCE)
            .await
            .unwrap();
        assert!(matches!(
            clip.expect("the window expired and was not reported"),
            Clip::SilenceWindow { .. }
        ));
        match out {
            LineRead::Line(s) => assert_eq!(s, "half a line, no newline"),
            other => panic!("expected the prefix back, got {other:?}"),
        }
    }

    /// TARGET T2, reader half (agree when it does NOT move): a whole line
    /// reports no clip at all. The over-correction — report every line as a
    /// prefix — passes T1 and fails here.
    #[tokio::test]
    async fn t2_a_whole_line_reports_no_clip() {
        let (client, server) = tokio::io::duplex(256);
        tokio::spawn(async move {
            let mut server = server;
            let _ = server.write_all(b"a whole line\n").await;
            let _ = server.flush().await;
            std::future::pending::<()>().await;
        });
        let mut reader = BufReader::new(client);
        let (out, clip) = read_line_within_oob(&mut reader, TEST_SILENCE)
            .await
            .unwrap();
        assert!(
            clip.is_none(),
            "a whole line was reported as a prefix: {clip:?}"
        );
        assert_eq!(out, LineRead::Line("a whole line".to_string()));
    }

    #[tokio::test]
    async fn read_line_limited_still_collapses_both_endings_for_legacy_callers() {
        let (client, server) = tokio::io::duplex(256);
        drop(server);
        let mut reader = BufReader::new(client);
        assert_eq!(read_line_limited(&mut reader).await.unwrap(), None);
    }
}
