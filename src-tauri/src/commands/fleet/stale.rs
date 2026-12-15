//! Staleness ticker — promotes `Idle` (and any non-Exited state with no
//! recent activity) to `Stale` when the session has been silent for
//! [`STALE_AFTER_SECS`] seconds.
//!
//! Hooks (phase 4) already drive the primary state transitions; this
//! ticker fills the gap when a session goes silent without any hook
//! firing (user walked away, model deadlocked, etc.).
//!
//! Spawned from `setup()` in lib.rs as a never-completing
//! `tokio::task::spawn`. Runs every [`TICK_INTERVAL_SECS`] seconds.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tauri::AppHandle;

use super::registry::{now_ms, registry};
use super::screen_activity::{ScreenActivity, ScreenDelta};
use super::transcript_read::transcript_size_and_mtime;
use super::types::FleetSessionState;

/// Per-session transcript growth tracking: `(last_size_bytes, last_grew_ms)`.
/// The ticker polls each session's JSONL size; real growth — not hook timing
/// or mtime touches — is the authoritative "is it actually working" signal.
/// This is what hardens Running↔Stale accuracy (logs flat for a while ⇒ not
/// really in progress; logs growing ⇒ active, even if no hook fired).
static TRANSCRIPT_GROWTH: OnceLock<Mutex<HashMap<String, (u64, i64)>>> = OnceLock::new();
fn growth_map() -> &'static Mutex<HashMap<String, (u64, i64)>> {
    TRANSCRIPT_GROWTH.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Per-session transcript-size baseline, captured the first tick a session is
/// seen in `AwaitingInput`. If a later tick finds the transcript has grown PAST
/// this baseline, the session kept producing output after the await flag was
/// raised — i.e. the `AwaitingInput` was spurious (Claude Code fires its idle
/// "waiting for input" Notification during long tool waits / model-latency gaps)
/// — so we revive it to `Running`. Snapshotting on the first AwaitingInput tick
/// rather than at the hook deliberately sidesteps transcript-flush races: by the
/// next tick, the assistant message that triggered a *legitimate* await (e.g. an
/// AskUserQuestion) is already on disk and folded into the baseline, so a
/// genuinely-waiting session shows no growth past it and is correctly left alone.
static AWAITING_BASELINE: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
fn awaiting_baseline() -> &'static Mutex<HashMap<String, u64>> {
    AWAITING_BASELINE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Per-session "the rendered screen has looked frozen since" timestamp.
///
/// One sample only says the last two renders matched, which a healthy session
/// produces all the time (two renders taken either side of a pause). The
/// frozen-by-screen verdict therefore needs the silence to PERSIST across
/// ticks, and this map is that memory. Cleared the instant any evidence is
/// lost (a moving screen, transcript growth, a state change out of `Running`,
/// or an unusable sample) so the verdict can never be reached on stale data.
static SCREEN_SILENT_SINCE: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
fn silent_since_map() -> &'static Mutex<HashMap<String, i64>> {
    SCREEN_SILENT_SINCE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A session that hasn't seen activity in this long is flagged Stale.
/// 6 minutes by default (the operator can tune it, see
/// [`effective_stale_secs`]) — long enough that a thoughtful user typing slowly doesn't
/// trip it, short enough that a forgotten window is flagged before the
/// user circles back.
pub const STALE_AFTER_SECS: i64 = 6 * 60;

/// How long a session may sit `Spawning` with no bound `claude_session_id`
/// and no activity before we conclude `claude` never attached (trust-prompt
/// hang / crash / failed start). Claude Code binds the SessionStart hook
/// within seconds when it comes up, so 2 min is a confident verdict.
pub const NEVER_ATTACHED_SECS: i64 = 2 * 60;

/// Frozen-process fast path: a `Running` session whose PTY has produced NO
/// bytes at all for this long — alongside no transcript growth and no hooks —
/// is hung, not thinking. claude redraws its status line continuously even
/// when idle, so total PTY silence is a confident "the process is frozen"
/// verdict at 2 min, instead of letting a dead session wear the blue spinner
/// for the full 6-minute flat-log cutoff.
pub const STALLED_AFTER_SECS: i64 = 2 * 60;

/// Multiplier applied to [`STALLED_AFTER_SECS`] for Athena's own dev
/// sessions (`athena-dev*`).
///
/// The frozen verdict reads "no bytes and no transcript growth" as hung.
/// That inference holds for a conversational session; it is simply wrong for
/// a dev run, whose normal working state is a **silent `cargo check`** that
/// on this repo routinely runs 5-15 minutes with no PTY output and no
/// transcript lines. At 2 min every such compile was reported frozen, which
/// is how a healthy build came to wear a "safe to kill" label. 8× puts the
/// verdict at 16 min — past any ordinary compile, still short of a real hang.
pub const DEV_SESSION_STALL_MULTIPLIER: i64 = 8;

/// True when this session is one of Athena's dev runs, by name
/// (`athena-dev…` — the rename applied at dispatch in `execute_dev_improve`).
fn is_dev_session(name: Option<&str>) -> bool {
    name.is_some_and(|n| {
        n.contains(&format!(
            "{}-dev",
            super::registry::ATHENA_SESSION_NAME_SENTINEL
        ))
    })
}

/// How often the ticker runs. 30s is a good balance between
/// responsiveness and idle CPU.
pub const TICK_INTERVAL_SECS: u64 = 30;

/// Read a positive-seconds override from the environment, falling back to
/// `default`. Lets test harnesses shorten the staleness windows for fast
/// observation (`PERSONAS_FLEET_STALE_SECS` / `PERSONAS_FLEET_NEVER_ATTACHED_SECS`)
/// without waiting the production 6 min. Production leaves the env unset.
fn env_secs(key: &str, default: i64) -> i64 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

// ---------------------------------------------------------------------------
// Auto-hibernate policy (P3.2) — process-wide, set from the frontend via
// `fleet_set_auto_hibernate` and read by the always-on ticker, so idle
// sessions are freed even when the Fleet UI isn't focused. Default OFF
// (never kill a process without explicit opt-in).
// ---------------------------------------------------------------------------
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static AUTO_HIBERNATE_ENABLED: AtomicBool = AtomicBool::new(false);
/// Inactivity threshold before an Idle/Stale session is auto-hibernated.
/// 30 min default; floored at 60s by `set_auto_hibernate`.
static AUTO_HIBERNATE_AFTER_SECS: AtomicU64 = AtomicU64::new(30 * 60);

/// Update the auto-hibernate policy. Called by `fleet_set_auto_hibernate`.
pub fn set_auto_hibernate(enabled: bool, after_secs: u64) {
    AUTO_HIBERNATE_ENABLED.store(enabled, Ordering::Relaxed);
    AUTO_HIBERNATE_AFTER_SECS.store(after_secs.max(60), Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Live-slot scheduler (fleet-scale Tier A) — cap how many process-backed
// `claude` sessions run at once. The fleet becomes "N tracked conversations,
// ≤max live processes": overflow Idle/Stale sessions are hibernated
// (transcripts persist; Wake resumes them), so RAM/CPU tracks *active* work,
// not tracked work. Soft on the eviction side by design —
// Running/AwaitingInput/Spawning sessions are never evicted, so a burst of
// genuinely-working sessions may exceed the cap until some go idle.
//
// The cap itself is the `fleet.max_parallel_sessions` setting, read through
// `super::queue::cap` (clamped, durable, never 0). It used to be a
// process-global fed from the frontend on every refresh and lost on restart;
// the ADMISSION side of the cap is now the dispatch queue (`super::queue`),
// which queues a spawn at the cap instead of starting it over the line.
// ---------------------------------------------------------------------------

/// The live-slot cap as last read from the setting. `super::queue::cap`
/// refreshes it on every read (the ticker reads it every tick), so a pool-less
/// caller such as the overnight planner gets a value at most one tick stale.
static LIVE_SLOT_CAP_CACHE: AtomicU64 =
    AtomicU64::new(crate::db::settings_keys::FLEET_MAX_PARALLEL_SESSIONS_DEFAULT as u64);

/// Refresh the cached cap — called by `super::queue::cap` after a read.
pub(super) fn note_live_slot_cap(cap: u32) {
    LIVE_SLOT_CAP_CACHE.store(u64::from(cap), Ordering::Relaxed);
}

/// The configured live-slot cap, from the last setting read (never 0).
pub fn live_slot_cap() -> u64 {
    crate::eco::PROFILE.limit(LIVE_SLOT_CAP_CACHE.load(Ordering::Relaxed) as usize) as u64
}

// ---------------------------------------------------------------------------
// User-tunable state cutoffs — set from Fleet → Settings via
// `fleet_set_state_cutoffs`, mirroring the auto-hibernate plumbing (persisted
// in the frontend slice, pushed on change + on every Fleet refresh). 0 = use
// the built-in default. Env test knobs still take precedence so harnesses
// keep working unchanged.
// ---------------------------------------------------------------------------
static STALE_OVERRIDE_SECS: AtomicU64 = AtomicU64::new(0);
static STALLED_OVERRIDE_SECS: AtomicU64 = AtomicU64::new(0);

/// Bounds for the user-tunable cutoffs. Stale below 1 min flaps while the
/// user is composing; frozen below 30s false-positives on model latency gaps.
const STALE_TUNE_RANGE: (u64, u64) = (60, 3600);
const STALLED_TUNE_RANGE: (u64, u64) = (30, 3600);

/// Update the user-tuned staleness / frozen cutoffs (seconds; clamped).
pub fn set_state_cutoffs(stale_secs: u64, stalled_secs: u64) {
    STALE_OVERRIDE_SECS.store(
        stale_secs.clamp(STALE_TUNE_RANGE.0, STALE_TUNE_RANGE.1),
        Ordering::Relaxed,
    );
    STALLED_OVERRIDE_SECS.store(
        stalled_secs.clamp(STALLED_TUNE_RANGE.0, STALLED_TUNE_RANGE.1),
        Ordering::Relaxed,
    );
}

/// Effective cutoff in seconds: env test knob > user-tuned override > default.
fn effective_secs(env_key: &str, override_atomic: &AtomicU64, default: i64) -> i64 {
    let user = override_atomic.load(Ordering::Relaxed);
    let base = if user > 0 { user as i64 } else { default };
    env_secs(env_key, base)
}

/// The staleness cutoff the ticker applies right now, in seconds: the env test
/// knob, else the operator's Fleet → Settings override, else
/// [`STALE_AFTER_SECS`]. Public so anything that STATES the cutoff (Athena's
/// stale nudge) quotes the number the fleet actually uses.
pub fn effective_stale_secs() -> i64 {
    effective_secs(
        "PERSONAS_FLEET_STALE_SECS",
        &STALE_OVERRIDE_SECS,
        STALE_AFTER_SECS,
    )
}

/// Test-only: drop both user overrides back to "use the default", so a test
/// that tunes them leaves the process-global state as it found it.
#[cfg(test)]
pub(crate) fn reset_state_cutoffs() {
    STALE_OVERRIDE_SECS.store(0, Ordering::Relaxed);
    STALLED_OVERRIDE_SECS.store(0, Ordering::Relaxed);
}

/// How long an OVERNIGHT-dispatched session may sit in `AwaitingInput` before
/// the fleet accepts that nobody is coming — in ms.
///
/// Rides the same env-knob plumbing as the other cutoffs but deliberately gets
/// no user-tunable slider: the two Fleet → Settings cutoffs answer "is this
/// process still producing output", a fast reversible judgement an operator
/// legitimately tunes. This one answers "will anyone answer this question",
/// and for a session the machine spawned unattended the answer is structural,
/// not a matter of taste. See
/// [`personas_engine::unattended::OVERNIGHT_AWAITING_SLOT_CUTOFF_SECS`].
pub fn overnight_awaiting_cutoff_ms() -> i64 {
    env_secs(
        "PERSONAS_FLEET_OVERNIGHT_AWAITING_SECS",
        personas_engine::unattended::OVERNIGHT_AWAITING_SLOT_CUTOFF_SECS,
    ) * 1000
}

/// The same cutoff for an APP MASTER-dispatched session — shorter, for the
/// reasons written down at
/// [`personas_engine::unattended::APP_MASTER_AWAITING_SLOT_CUTOFF_SECS`]. Its
/// own env knob, so a harness can drive the two lanes independently.
pub fn app_master_awaiting_cutoff_ms() -> i64 {
    env_secs(
        "PERSONAS_FLEET_APP_MASTER_AWAITING_SECS",
        personas_engine::unattended::APP_MASTER_AWAITING_SLOT_CUTOFF_SECS,
    ) * 1000
}

/// How long this session's `awaiting_input` may stand before the sweep accepts
/// that nobody is coming — or `None` when nothing may sweep it at all.
///
/// One function answers both halves deliberately. "Is this an unattended run"
/// and "how long does it get" were previously a predicate in the pass's filter
/// and a constant beside it, and the App Master lane went unswept for exactly
/// as long as it took nobody to notice they were two separate reads of the same
/// run label. `None` is an operator's own session: untouchable at any age.
fn unattended_awaiting_cutoff_ms(run_label: Option<&str>) -> Option<i64> {
    use personas_engine::unattended::{is_app_master_run, is_curator_run, is_overnight_run};
    if is_app_master_run(run_label) {
        Some(app_master_awaiting_cutoff_ms())
    } else if is_overnight_run(run_label) || is_curator_run(run_label) {
        // Curator's workers are multi-turn like the night's, so they get the
        // night's longer window rather than the one-shot charter's.
        Some(overnight_awaiting_cutoff_ms())
    } else {
        None
    }
}

/// Spawn the staleness ticker. Idempotent — the caller should call this
/// at most once (in `setup()`).
///
/// Uses `tauri::async_runtime::spawn` instead of `tokio::task::spawn`
/// because Tauri 2's `setup()` callback runs in a sync context with no
/// thread-local Tokio reactor; the bare `tokio::task::spawn` panics
/// there. Tauri's async_runtime is the runtime Tauri itself owns and is
/// safe to spawn into from the setup hook.
pub fn spawn_ticker(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(TICK_INTERVAL_SECS));
        // First tick fires immediately; skip it to give the app a moment to settle.
        interval.tick().await;
        loop {
            interval.tick().await;
            // Boot restore rides this loop rather than a second setup hook: the
            // ticker already starts after the app is up, and `rehydrate` is
            // idempotent + no-ops until AppState (the DB pool) is managed, so
            // an early tick simply retries on the next one.
            super::persist::rehydrate(&app);
            // Mechanism 2 — recover mid-task orphans BEFORE tick_once, so the
            // auto-forget pass can't sweep a rehydrated session that was still
            // working when the app restarted. One-shot; no-ops thereafter.
            super::persist::recover_after_restart(&app);
            // Contest seats the rehydrate just restored (or promoted) get
            // their watcher back now, not when the Contest page is opened.
            // Once per boot; spawned, so the ticker never waits on it.
            crate::commands::contest::driver::kick_reattach(&app);
            tick_once(&app);
            // A queued row gated by `not_before_ms` has no state emit to ride
            // once its time comes; this tick is what promotes it. It is also
            // the queue's one periodic re-measure: the RAM gate and the pace
            // are re-read here, so a gate that reopened or a pace that
            // recovered promotes without waiting for a session to end.
            super::queue::schedule_budget_tick(&app);
        }
    });
}

/// The "last grew" instant a session's growth clock starts from the first
/// tick it is seen: the transcript's mtime when that is a real past instant,
/// otherwise `now`. Pure.
fn seed_grew_ms(mtime_ms: i64, now: i64) -> i64 {
    if mtime_ms > 0 && mtime_ms <= now {
        mtime_ms
    } else {
        now
    }
}

/// Pure staleness decision for one session, given whether its transcript grew
/// this tick and how long since it last grew. Returns the new state to apply,
/// or `None` to leave it unchanged. Extracted so the rules are unit-tested.
///
/// Rules:
/// - grew + (`Stale`|`Idle`) → `Running` (active output revives it)
/// - grew + anything else → unchanged
/// - flat + (`Running`|`Idle`|`Spawning`) idle past the cutoff → `Stale`
/// - flat + `AwaitingInput` → unchanged (waiting on the user, not hung)
/// - already `Stale`/`Exited`/`Hibernated` → unchanged
fn staleness_transition(
    state: FleetSessionState,
    grew: bool,
    idle_since_ms: i64,
    now: i64,
    cutoff_ms: i64,
) -> Option<FleetSessionState> {
    use FleetSessionState::*;
    if grew {
        return match state {
            // Finished included: the operator handed it more work — it's a
            // live session again.
            Stale | Idle | Finished => Some(Running),
            _ => None,
        };
    }
    match state {
        // Finished is a declared-complete park — silence is its normal
        // condition, never staleness.
        Stale | AwaitingInput | Exited | Hibernated | Finished => None,
        Running | Idle | Spawning if now - idle_since_ms >= cutoff_ms => Some(Stale),
        _ => None,
    }
}

/// True when the silence sweep must leave a session's process alone: a
/// contest seat (`contest:<projectId>/<contestId>:<seatId>` or the older
/// `contest:<contestId>:<seatId>`, `contest_seat::parse_contest_run_label`).
///
/// A contest seat is a design run that may think silently for long stretches
/// (a codex or grok seat has no transcript to grow at all), and the contest
/// driver owns its wall-clock ceiling (`wait_until_state` + `kill_contest_seat`).
/// So the ticker never stamps one `Stale` — no flat-log, frozen-PTY,
/// frozen-screen or never-attached verdict — and the doze pass never frees its
/// process. Pure, so the rule is unit-tested. Quiet stays VISIBLE through the
/// separate freshness signal: `last_activity_ms` / `last_grew_ms` keep being
/// written, and the tile's "Xs ago" reads from them.
///
/// A fleet-door run (`fleet-door:…`, `super::door`) is exempt for the same
/// reason: one `claude -p` turn whose caller (lens-scan's driver, an App
/// Master builder) owns its wall clock, and whose long silent tool calls are
/// normal. Dozing one would kill the run its caller is still relaying.
fn exempt_from_silence_sweep(run_label: Option<&str>) -> bool {
    super::contest_seat::is_contest_run_label(run_label)
        || super::door::is_door_run_label(run_label)
}

/// True when a `Running` session looks frozen mid-run: its PTY went totally
/// silent (claude redraws even when idle, so zero bytes ⇒ the process is
/// hung) AND no transcript growth / hook activity either, both past the
/// stall threshold. `last_pty_output_ms == 0` (never produced a byte —
/// covered by the never-attached check, and exempts PTY-less rows) and every
/// non-Running state are left to the other rules.
fn is_frozen_mid_run(
    state: FleetSessionState,
    last_pty_output_ms: i64,
    idle_since_ms: i64,
    now: i64,
    threshold_ms: i64,
) -> bool {
    matches!(state, FleetSessionState::Running)
        && last_pty_output_ms > 0
        && now - last_pty_output_ms >= threshold_ms
        && now - idle_since_ms >= threshold_ms
}

// ---------------------------------------------------------------------------
// Screen-movement corroboration (see `super::screen_activity`).
//
// Freshness has always been `max(last_grew, last_activity)` — growth alone
// falsely staled sessions during long tool ops, hooks alone let hung sessions
// look alive. Screen movement is a THIRD corroborating input, never a
// replacement: it can veto a `Stale` verdict the flat-log rule would have
// produced, and it can reach the frozen verdict on its own evidence, but it
// removes no existing trigger and every rule below degrades to exactly
// today's behaviour when the evidence is unusable.
// ---------------------------------------------------------------------------

/// What the screen says about a session, once the caveats are applied.
/// `None` means "no usable evidence" and every caller must then behave as it
/// did before this signal existed. Evidence is dropped when:
///
/// - nothing ever rendered this session, or only once (the first render has no
///   predecessor and always reads `Working` — `OutputRing::record_delta`),
/// - the screen is too small to separate chrome from content
///   (`ScreenDelta::classifiable`), or
/// - the sample is older than the window of the rule asking. Renders are a
///   byproduct of other work, so a session nobody looked at recently carries a
///   measurement that says nothing about NOW.
fn usable_activity(
    delta: Option<ScreenDelta>,
    now: i64,
    max_age_ms: i64,
) -> Option<ScreenActivity> {
    let d = delta?;
    if !d.classifiable() || d.at_ms <= 0 || now - d.at_ms > max_age_ms {
        return None;
    }
    Some(d.activity())
}

/// Corroboration rule 1 — a screen that is demonstrably producing content is
/// not stale, whatever the transcript says. Suppression only: it can hold a
/// session in its current state, never move it to one.
fn screen_vetoes_stale(activity: Option<ScreenActivity>) -> bool {
    matches!(activity, Some(ScreenActivity::Working))
}

/// Fold this tick's verdict into the per-session silence clock, returning the
/// new "silent since" (`None` = no sustained silence to speak of).
///
/// Deliberately strict: any of growth, a non-`Running` state, or a sample that
/// is not a usable `Silent` resets the clock. A session parked in
/// `AwaitingInput` shows a static screen by definition — letting that
/// accumulate and then firing the moment it flips to `Running` is exactly the
/// false positive this reset prevents.
fn track_silence(
    prev: Option<i64>,
    state: FleetSessionState,
    grew: bool,
    activity: Option<ScreenActivity>,
    now: i64,
) -> Option<i64> {
    if grew || !matches!(state, FleetSessionState::Running) {
        return None;
    }
    match activity {
        Some(ScreenActivity::Silent) => Some(prev.unwrap_or(now)),
        _ => None,
    }
}

/// Corroboration rule 2 — the frozen verdict reached from the screen instead
/// of from the PTY. Additive to [`is_frozen_mid_run`]: that rule catches a
/// process emitting no bytes at all, this one catches a process still
/// repainting an unchanged grid while nothing is logged and no hook fires.
///
/// Requires the silence to have PERSISTED for the whole threshold (see
/// [`SCREEN_SILENT_SINCE`]) on top of the same no-growth-and-no-hooks
/// conjunction the PTY rule uses, so the screen never flags a session the
/// transcript says is working.
fn is_frozen_by_screen(
    state: FleetSessionState,
    activity: Option<ScreenActivity>,
    silent_since_ms: Option<i64>,
    idle_since_ms: i64,
    now: i64,
    threshold_ms: i64,
) -> bool {
    matches!(state, FleetSessionState::Running)
        && matches!(activity, Some(ScreenActivity::Silent))
        && silent_since_ms.is_some_and(|since| now - since >= threshold_ms)
        && now - idle_since_ms >= threshold_ms
}

/// True when a session looks like it never attached: still `Spawning`, no
/// Claude session id bound, and no activity for `idle_ms` past the threshold.
/// The transcript watcher bumps activity (by cwd, even pre-cc-id) for sessions
/// that actually run, so a frozen `idle_ms` here means nothing came up.
fn is_never_attached(
    state: FleetSessionState,
    has_cc_id: bool,
    idle_ms: i64,
    threshold_ms: i64,
) -> bool {
    matches!(state, FleetSessionState::Spawning) && !has_cc_id && idle_ms >= threshold_ms
}

/// One pass over the registry, hardened with real transcript-growth tracking:
///
/// - **Growth ⇒ active.** A session whose JSONL grew since the last tick is
///   genuinely producing output: refresh its activity, and if it was wrongly
///   showing `Stale` / `Idle`, bounce it back to `Running` (fixes "in-progress
///   shown as stale" — a working session can't stay stuck stale).
/// - **Flat ⇒ stale.** A `Running` / `Idle` / `Spawning` session whose logs
///   haven't grown for `STALE_AFTER_SECS` is not actually progressing → `Stale`
///   (fixes "stale shown as in progress"). Staleness is measured from the last
///   real log growth, not the last hook/mtime touch, so a hung session can't
///   masquerade as in-progress. `AwaitingInput` is left alone here — it's
///   legitimately waiting for the user, not stale. The one lane that ever ends
///   an `AwaitingInput` is [`unattended_awaiting_pass`], and only for a session
///   a machine dispatched, where "the user" is nobody.
///
/// Sessions with no transcript yet (unbound `Spawning`) fall back to the
/// hook-driven `last_activity_ms` cutoff.
fn tick_once(app: &AppHandle) {
    // Feed-impact watcher — ingest finished `feed_impact_dispatch` waves and
    // raise the wave-complete notification without any UI open. No-op unless
    // the op registered a pending wave; rides this ticker because the 30s
    // cadence and the AppHandle are already here.
    crate::commands::infrastructure::feed_impact::sweep_pending_feed_impact_ingests(app);
    // Notepad watcher — the `/note-task` runs' one gated door. Reads each
    // published note's `runs/<note_id>/` for `started.json` / `result.json` and
    // moves the note; rides this ticker for the same reason as the two above.
    crate::commands::infrastructure::notepad_ingest::sweep_pending_notepad_ingests(app);
    // Ship-milestone watcher — the other half of the same idea for a note that
    // is a milestone's brief: a `/ship-milestone` run's `result.json` lands in
    // the repo and this is the only path from it into the cut.
    crate::commands::infrastructure::dev_tools::ship_ingest::sweep_pending_ship_ingests(app);
    // Council watcher -- the `/council` skill's one gated door, plus the drift
    // re-check on standing approvals. Same two rules as its siblings: it never
    // panics and it never fails the tick. The drift half is cheap by
    // construction: a repo whose HEAD has not moved is not re-hashed.
    crate::commands::infrastructure::dev_tools::council_ingest::sweep_pending_council_ingests(app);
    let now = now_ms();
    let stale_secs = effective_stale_secs();
    let cutoff_ms = stale_secs * 1000;
    let never_attached_ms =
        env_secs("PERSONAS_FLEET_NEVER_ATTACHED_SECS", NEVER_ATTACHED_SECS) * 1000;
    let stalled_secs = effective_secs(
        "PERSONAS_FLEET_STALLED_SECS",
        &STALLED_OVERRIDE_SECS,
        STALLED_AFTER_SECS,
    );
    let stalled_ms = stalled_secs * 1000;

    // Pass A — snapshot the sessions worth checking (no IO under the lock).
    // `Queued` is excluded here because it has no transcript to stat, not
    // because it is beyond this ticker's reach: `queued_expiry_pass`, at the
    // end of this tick, is the queue's own reaper.
    let snaps: Vec<(String, Option<String>)> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                !matches!(
                    s.state,
                    FleetSessionState::Exited
                        | FleetSessionState::Hibernated
                        | FleetSessionState::Queued
                )
            })
            .map(|s| (s.id.clone(), s.claude_session_id.clone()))
            .collect()
    };
    if snaps.is_empty() {
        auto_hibernate_pass(app);
        live_slot_pass(app);
        return;
    }

    // Pass B — stat transcript sizes (no registry lock). Track growth; the
    // `last_grew_ms` per session is the authoritative freshness signal.
    let mut grew_ids: HashSet<String> = HashSet::new();
    let mut last_grew: HashMap<String, i64> = HashMap::new();
    // Current transcript size per session this tick — feeds the AwaitingInput
    // baseline/revive check in Pass C.
    let mut sizes: HashMap<String, u64> = HashMap::new();
    {
        let mut g = growth_map().lock().unwrap_or_else(|e| e.into_inner());
        for (id, csid) in &snaps {
            let Some(csid) = csid else { continue };
            let Some((size, mtime_ms)) = transcript_size_and_mtime(csid) else {
                continue;
            };
            sizes.insert(id.clone(), size);
            // First sight seeds the growth clock from the transcript's
            // mtime, not from `now`: silence must age in wall-clock across an
            // app restart, not restart its fuse with every boot (see
            // `transcript_size_and_mtime`). A future or unreadable mtime
            // falls back to `now`, which is the pre-existing behaviour.
            let entry = g
                .entry(id.clone())
                .or_insert((size, seed_grew_ms(mtime_ms, now)));
            if size > entry.0 {
                entry.0 = size;
                entry.1 = now;
                grew_ids.insert(id.clone());
            }
            last_grew.insert(id.clone(), entry.1);
        }
        // Drop tracking for sessions that have gone away.
        let present: HashSet<&String> = snaps.iter().map(|(id, _)| id).collect();
        g.retain(|k, _| present.contains(k));
    }

    // Pass C — apply state changes under the lock, via the pure transition fn
    // and THE registry state door (`registry::apply_transition`). Nothing in
    // this pass assigns `session.state` itself: the door owns the transition
    // table, the reason stamp and the waiter wake.
    //
    // `(id, reason)` — the reason the door actually stamped, so the event this
    // pass emits carries the same explanation the tile shows. The pass used to
    // emit a generic "No log growth" / "Transcript growing" while the registry
    // held the specific verdict, and the two drifted.
    let mut newly_stale: Vec<(String, String)> = Vec::new();
    let mut revived: Vec<(String, String)> = Vec::new();
    let (transitions_before, refusals_before) = super::registry::transition_counts();
    {
        // Lock the await-baseline map alongside the registry (consistent order:
        // silence clock before baseline before registry) so the AwaitingInput
        // revive check is atomic with the state mutation.
        let mut silent = silent_since_map().lock().unwrap_or_else(|e| e.into_inner());
        let mut base = awaiting_baseline()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for session in map.values_mut() {
            // Queued included: a dispatch waiting for a slot has no process
            // and no transcript, so nothing about it can grow or go stale.
            // That exclusion is from the SILENCE sweep only — it is no longer
            // true that queued rows are never reaped: `queued_expiry_pass`
            // below retires the ones that have waited past
            // `fleet.queued_expiry_ms`, on their own clock (`queued_at_ms`),
            // which is a wait and not a silence.
            if matches!(
                session.state,
                FleetSessionState::Exited
                    | FleetSessionState::Hibernated
                    | FleetSessionState::Queued
            ) {
                base.remove(&session.id);
                continue;
            }
            // G25b (measured 2026-09-08): a reaped one-shot worker has no
            // process, so nothing about it can be "growing" or "stale". The
            // CLI appends bookkeeping records (attachment, last-prompt) after
            // its final message; read as transcript growth, that revived a
            // reaped `Finished` row to `Running` and six minutes later this
            // sweep stamped it `Stale` — a delivered charter re-read as a
            // stall. Once reaped, the row is history: leave it alone.
            if session.reaped {
                base.remove(&session.id);
                continue;
            }
            // A contest seat is never read as stale (see
            // `exempt_from_silence_sweep`): keep its freshness bookkeeping — the
            // quiet it DISPLAYS — and apply no verdict.
            if exempt_from_silence_sweep(session.run_label.as_deref()) {
                if grew_ids.contains(&session.id) {
                    session.last_activity_ms = now;
                }
                if let Some(&g) = last_grew.get(&session.id) {
                    session.last_grew_ms = g;
                }
                base.remove(&session.id);
                silent.remove(&session.id);
                continue;
            }
            // Never-attached spawn: still `Spawning`, no Claude session id ever
            // bound, and no activity since spawn → claude never actually came up
            // (folder-trust prompt hang, crash, or failed start). Flag it
            // distinctly instead of mislabeling it generic "stale" 3 min later.
            // Safe because the transcript watcher bumps `last_activity_ms` (by
            // cwd, even before a cc id binds) for any session that's really
            // working — so a frozen `last_activity_ms` means nothing ran.
            if is_never_attached(
                session.state,
                session.claude_session_id.is_some(),
                now - session.last_activity_ms,
                never_attached_ms,
            ) {
                let reason = "Claude never attached — the folder may need trust approval, or claude failed to start. Safe to kill.";
                if super::registry::apply_transition(
                    session,
                    FleetSessionState::Stale,
                    reason,
                    "stale:never-attached",
                )
                .changed()
                {
                    newly_stale.push((session.id.clone(), reason.to_string()));
                }
                base.remove(&session.id);
                continue;
            }
            let grew = grew_ids.contains(&session.id);
            if grew {
                session.last_activity_ms = now;
            }
            // Persist the growth timestamp onto the row so the UI's state
            // provenance tooltip can show "transcript grew Xs ago".
            if let Some(&g) = last_grew.get(&session.id) {
                session.last_grew_ms = g;
            }

            // Screen-movement corroboration. FREE: reads whatever the last
            // render already measured and never triggers one, so a session
            // nobody looked at simply has no evidence (`None`) and every rule
            // below falls back to its screen-free behaviour. Two windows
            // because the two rules ask different questions of the same
            // sample — "did content move inside the staleness window" vs "has
            // the grid been frozen across the stall window".
            let delta = session
                .output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .informative_screen_delta();
            let screen_stale = usable_activity(delta, now, cutoff_ms);
            let screen_stall = usable_activity(delta, now, stalled_ms);
            let silent_since = track_silence(
                silent.get(&session.id).copied(),
                session.state,
                grew,
                screen_stall,
                now,
            );
            match silent_since {
                Some(since) => {
                    silent.insert(session.id.clone(), since);
                }
                None => {
                    silent.remove(&session.id);
                }
            }

            // AwaitingInput robustness — revive on growth that happens strictly
            // AFTER the await began. The first tick that sees AwaitingInput
            // records a transcript-size baseline (the question text that may
            // justify a *legitimate* await is already flushed by then); any
            // later tick whose transcript exceeds that baseline proves the
            // session kept working, so the await was spurious → back to Running.
            // A genuinely-waiting session never grows past the baseline and is
            // left untouched (AwaitingInput is also exempt from flat-log
            // staleness below). This is the no-tool backstop to the immediate
            // PreToolUse corrector in `hooks::receive_hook`.
            if matches!(session.state, FleetSessionState::AwaitingInput) {
                if let Some(&size) = sizes.get(&session.id) {
                    match base.get(&session.id).copied() {
                        None => {
                            base.insert(session.id.clone(), size);
                        }
                        Some(baseline) if size > baseline => {
                            let reason = "Transcript grew after awaiting input — still working";
                            if super::registry::apply_transition(
                                session,
                                FleetSessionState::Running,
                                reason,
                                "stale:awaiting-revive",
                            )
                            .changed()
                            {
                                revived.push((session.id.clone(), reason.to_string()));
                            }
                            base.remove(&session.id);
                        }
                        _ => {}
                    }
                }
                continue;
            }
            // Not (any longer) awaiting input → drop any baseline we held.
            base.remove(&session.id);

            // Freshness = the MOST RECENT of (a) real transcript growth and
            // (b) hook-driven activity. Using growth alone marked a working
            // session Stale during a long tool op (hooks firing, transcript
            // not yet flushed); using hooks alone let a hung session look
            // alive. The max of both keeps active sessions fresh without
            // reviving genuinely-hung ones (a hung session has neither).
            let idle_since = last_grew
                .get(&session.id)
                .copied()
                .unwrap_or(0)
                .max(session.last_activity_ms);

            // Athena's own dev sessions spend their normal working life in a
            // silent multi-minute `cargo check`, which the frozen rules below
            // would (and did) read as hung. They get a much longer fuse.
            let (stalled_ms, stalled_secs) = if is_dev_session(session.name.as_deref()) {
                (
                    stalled_ms * DEV_SESSION_STALL_MULTIPLIER,
                    stalled_secs * DEV_SESSION_STALL_MULTIPLIER,
                )
            } else {
                (stalled_ms, stalled_secs)
            };

            // Frozen-process fast path (before the generous flat-log cutoff):
            // total PTY silence while Running means hung, not thinking — flag
            // it at STALLED_AFTER_SECS with a verdict the operator can act on.
            if is_frozen_mid_run(
                session.state,
                session.last_pty_output_ms,
                idle_since,
                now,
                stalled_ms,
            ) {
                let reason = if stalled_secs >= 60 {
                    format!(
                        "No console output for {} min — claude looks frozen mid-run. Safe to kill, or wake it with a prompt.",
                        stalled_secs / 60
                    )
                } else {
                    format!(
                        "No console output for {stalled_secs}s — claude looks frozen mid-run. Safe to kill, or wake it with a prompt."
                    )
                };
                if super::registry::apply_transition(
                    session,
                    FleetSessionState::Stale,
                    &reason,
                    "stale:frozen-pty",
                )
                .changed()
                {
                    newly_stale.push((session.id.clone(), reason));
                }
                silent.remove(&session.id);
                continue;
            }

            // Same verdict reached from the screen: bytes are still arriving
            // (so the PTY rule above stayed quiet) but the rendered grid has
            // not moved for the whole stall window and nothing was logged.
            // That is the "alive-looking but stuck" case byte-presence can
            // never see.
            if is_frozen_by_screen(
                session.state,
                screen_stall,
                silent_since,
                idle_since,
                now,
                stalled_ms,
            ) {
                let reason = if stalled_secs >= 60 {
                    format!(
                        "The screen has not changed for {} min and nothing was logged. Claude looks stuck mid-run; safe to kill, or wake it with a prompt.",
                        stalled_secs / 60
                    )
                } else {
                    format!(
                        "The screen has not changed for {stalled_secs}s and nothing was logged. Claude looks stuck mid-run; safe to kill, or wake it with a prompt."
                    )
                };
                if super::registry::apply_transition(
                    session,
                    FleetSessionState::Stale,
                    &reason,
                    "stale:frozen-screen",
                )
                .changed()
                {
                    newly_stale.push((session.id.clone(), reason));
                }
                silent.remove(&session.id);
                continue;
            }

            match staleness_transition(session.state, grew, idle_since, now, cutoff_ms) {
                Some(FleetSessionState::Running) => {
                    let reason = "Transcript growing — session is active";
                    if super::registry::apply_transition(
                        session,
                        FleetSessionState::Running,
                        reason,
                        "stale:growth-revive",
                    )
                    .changed()
                    {
                        revived.push((session.id.clone(), reason.to_string()));
                    }
                    // Back at work — whatever it was parked on no longer holds.
                    session.stale_kind = None;
                }
                // Corroboration veto: the transcript is flat, but the screen
                // is demonstrably producing content (more than the status
                // area moved, on a screen big enough to tell, within the
                // staleness window). Leave the session alone — a long tool op
                // that streams to the console without flushing JSONL is the
                // exact case the flat-log cutoff used to mislabel. Bounded by
                // the sample's freshness, so a screen that stops moving hands
                // the decision straight back to the flat-log rule.
                Some(FleetSessionState::Stale) if screen_vetoes_stale(screen_stale) => {}
                Some(FleetSessionState::Stale) => {
                    let reason = if stale_secs >= 60 {
                        format!("No log growth for {} min", stale_secs / 60)
                    } else {
                        format!("No log growth for {stale_secs}s")
                    };
                    if super::registry::apply_transition(
                        session,
                        FleetSessionState::Stale,
                        &reason,
                        "stale:flat-log",
                    )
                    .changed()
                    {
                        newly_stale.push((session.id.clone(), reason));
                    }
                }
                _ => {}
            }
        }
        // Drop baselines for sessions that left the registry entirely (the
        // in-loop removals already cover non-AwaitingInput live sessions).
        base.retain(|k, _| map.contains_key(k));
        // Same for the silence clock — a session that left the registry must
        // not leave a clock behind for a future id to inherit.
        silent.retain(|k, _| map.contains_key(k));
    }

    // Pass D — read the transcript for every parked session and turn the one
    // amber "stale" bucket into a typed verdict. Runs outside every lock.
    classify_pass(app, &grew_ids);

    // Emit state changes outside the lock — one event per transition the door
    // actually applied, carrying the reason it stamped.
    for (sid, reason) in revived {
        super::pty::emit_session_state(app, &sid, None, "running", Some(reason));
    }
    for (sid, reason) in newly_stale {
        super::pty::emit_session_state(app, &sid, None, "stale", Some(reason));
    }
    // Measure: how much this pass moved, and whether any lane asked for an edge
    // the table refuses. `debug` — a quiet pass logs one line, and the counters
    // are process-wide so a before/after comparison needs no live fleet.
    {
        let (transitions_after, refusals_after) = super::registry::transition_counts();
        let applied = transitions_after - transitions_before;
        let refused = refusals_after - refusals_before;
        if applied > 0 || refused > 0 {
            tracing::debug!(
                applied,
                refused,
                "fleet stale pass: state transitions through the registry door"
            );
        }
    }

    // Test/debug: log every non-terminal session's decision inputs each tick so
    // the staleness logic can be observed live in the dev console. Gated on
    // `PERSONAS_FLEET_DEBUG` so production stays quiet.
    if std::env::var("PERSONAS_FLEET_DEBUG").is_ok() {
        let g = growth_map().lock().unwrap_or_else(|e| e.into_inner());
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut lines: Vec<String> = Vec::new();
        for s in map.values() {
            if matches!(
                s.state,
                FleetSessionState::Exited
                    | FleetSessionState::Hibernated
                    | FleetSessionState::Queued
            ) {
                continue;
            }
            let grew_at = g.get(&s.id).map(|&(_, t)| (now - t) / 1000).unwrap_or(-1);
            let size = g.get(&s.id).map(|&(sz, _)| sz).unwrap_or(0);
            let out_ago = if s.last_pty_output_ms > 0 {
                (now - s.last_pty_output_ms) / 1000
            } else {
                -1
            };
            // Screen movement since the previous render. `outAgo` only says
            // bytes arrived — a spinner produces bytes forever — so this is the
            // column that separates "working" from "animating while stuck".
            // Free: reports whatever the last render already measured, never
            // triggers one, so sessions nobody rendered show `-`.
            let screen = s
                .output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_screen_delta()
                .map(|d| d.summary())
                .unwrap_or_else(|| "-".into());
            lines.push(format!(
                "{} {:?} cc={} idle={}s grewAgo={}s outAgo={}s size={} screen={} proj={}",
                &s.id[..8.min(s.id.len())],
                s.state,
                s.claude_session_id.is_some(),
                (now - s.last_activity_ms) / 1000,
                grew_at,
                out_ago,
                size,
                screen,
                s.project_label,
            ));
        }
        if !lines.is_empty() {
            tracing::info!(target: "fleet_stale_debug", "cutoff={}s | {}", stale_secs, lines.join(" || "));
        }
    }

    // "Athena's on it" windows are deadlines the DTO evaluates lazily — sweep
    // the lapsed ones and emit, or the frontend's last snapshot wears the
    // light-blue border forever (observed live: tiles stuck "Athena" masking
    // their violet awaiting state after her turn deferred without an action).
    for sid in registry().sweep_expired_athena() {
        super::pty::emit_registry_changed(app, "updated", &sid);
    }

    limit_retry_pass(app, now);
    unattended_awaiting_pass(app, now);
    one_shot_worker_reap_pass(app, now);
    doze_pass(app, now, cutoff_ms);
    auto_hibernate_pass(app);
    live_slot_pass(app);
    auto_forget_pass(app);
    machine_worker_retire_pass(app, now);
    queued_expiry_pass(app, now);
    // Fleet-door runs whose caller (the personas-run shim) stopped polling.
    super::door::lease_pass(app, now);
}

/// Which queued rows have waited past the expiry bound. Pure over the
/// snapshot `FleetRegistry::queued_in_order` returns — `(id, rank,
/// queued_at_ms, not_before_ms)`.
///
/// Three deliberate choices:
///
/// - **The clock is `queued_at_ms`**, the row's own admission stamp, written
///   once by `queue::queued_inner` and never rewritten. NOT `updated_at_ms`,
///   which is the state-change clock the exited-row pruning reads and which
///   the skip/rank setters deliberately leave alone — a row whose rank was
///   renumbered has not restarted its wait.
/// - **A row with no stamp is never expired.** `queued_at_ms` is `Option` on
///   the row, and the snapshot spells a missing one as `0`, which would read
///   as "waiting since the epoch" and retire it on the first tick. A row we
///   cannot date is a row we do not judge.
/// - **A time-gated row (`not_before_ms` in the future) waits on its gate,
///   not on us.** Scheduling a dispatch for tomorrow is not the same thing as
///   a dispatch nobody could start, and expiring one would make
///   `not_before_ms` unusable past the bound.
fn expired_queued(
    rows: &[(String, u32, i64, Option<i64>)],
    now: i64,
    expiry_ms: i64,
) -> Vec<(String, i64)> {
    rows.iter()
        .filter(|(_, _, queued_at, not_before)| {
            *queued_at > 0 && now - *queued_at >= expiry_ms && !not_before.is_some_and(|t| t > now)
        })
        .map(|(id, _, queued_at, _)| (id.clone(), now - *queued_at))
        .collect()
}

/// The queue's reaper: retire rows that have waited longer than
/// `fleet.queued_expiry_ms` without ever starting (`Queued → Expired`).
///
/// **This is the lane that makes "queued rows are never reaped" untrue**, and
/// it lives here, with the other reapers, rather than on a timer of its own.
/// Until it existed the queue had a live-session cap and budget holds but no
/// bound on waiting at all: a row admitted at the cap could sit in `queued`
/// forever, and aging (`budgets::AGING_MAX_WAIT_MS`, 30 min) only ever won it
/// the right to block backfill behind it — it never moved its rank and never
/// retired it.
///
/// Nothing running is reachable from here by construction:
/// `queued_in_order()` returns QUEUED rows only, and `expire_queued`
/// re-validates the state under the registry lock before it writes.
fn queued_expiry_pass(app: &AppHandle, now: i64) {
    let rows = registry().queued_in_order();
    if rows.is_empty() {
        return;
    }
    let expiry_ms = super::queue::queued_expiry_ms_via_app(app);
    for (sid, waited_ms) in expired_queued(&rows, now, expiry_ms) {
        if super::queue::expire_dispatch(app, &sid, waited_ms) {
            tracing::info!(
                session_id = %sid,
                waited_ms,
                expiry_ms,
                "fleet queue: queued dispatch expired without ever running"
            );
        }
    }
}

/// Unanswered-question sweep: an UNATTENDED worker that ends its turn asking
/// something has asked an empty room. Past that lane's cutoff this pass makes
/// it terminal — the session is finished with a `state_reason` naming the
/// question, and the question is **never answered**.
///
/// Unattended means both machine dispatchers, not just the night
/// (`personas_engine::unattended::is_unattended_run`). The App Master's decide
/// lane spawns headless workers of exactly the same shape, and on 2026-09-07
/// one of them ended with `FLEET:BLOCKED, backlog can't be drained by
/// autopilot`, was parked `awaiting_input` by the fleet orchestration, and sat
/// there for over an hour holding one of its persona's two slots — the failure
/// this pass exists to prevent, in a lane the overnight-only tag could not see.
///
/// Why here and not in Athena's assessment: the staleness ticker is always on,
/// while `fleet_bridge::reassess_stale_awaiting` only runs in autonomous mode.
/// A night that dispatched must be reclaimable on a plain install too. Athena
/// still gets first refusal — she runs on the `AwaitingInput` transition and
/// on her own timer, both far inside these cutoffs, and a session she revives
/// to `Running` is no longer a candidate.
///
/// Scoped hard, mirroring `auto_forget_pass`:
///   • only sessions a machine spawned (the run label); an operator's own
///     parked session is never touched, whatever its age,
///   • only `AwaitingInput`, re-validated inside `finish_unanswered`'s lock,
///   • only past that lane's own [`unattended_awaiting_cutoff_ms`].
///
/// The `state_reason` it writes KEEPS the worker's last line verbatim (see
/// `personas_engine::unattended::unanswered_finish_reason`), which is what lets
/// `classify::worker_end_kind` read a `FLEET:BLOCKED` finish as `Blocked` and
/// the App Master's abandoned-dispatch sweep close the task row as `failed`
/// with that reason, rather than as a completion nobody declared.
fn unattended_awaiting_pass(app: &AppHandle, now: i64) {
    // Pass A — snapshot under the lock; no IO while it is held.
    let candidates: Vec<(String, String)> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                matches!(s.state, FleetSessionState::AwaitingInput)
                    && unattended_awaiting_cutoff_ms(s.run_label.as_deref())
                        .is_some_and(|cutoff| now - s.last_activity_ms >= cutoff)
            })
            .map(|s| {
                // The AwaitingInput `state_reason` is the notification message
                // Claude raised — i.e. the question itself, verbatim (see
                // `hooks.rs`). Falling back to the OSC title keeps the row
                // legible when no message came through.
                let question = s.state_reason.clone().or_else(|| s.title.clone());
                (
                    s.id.clone(),
                    personas_engine::unattended::unanswered_finish_reason(question.as_deref()),
                )
            })
            .collect()
    };

    // Pass B — act outside the lock; `finish_unanswered` re-validates.
    for (sid, reason) in candidates {
        if let Some(prev) = registry().finish_unanswered(&sid, &reason) {
            tracing::info!(
                session_id = %sid,
                "fleet unattended sweep: finished a machine-dispatched session that ended on a question"
            );
            super::pty::emit_session_state(app, &sid, Some(prev), "finished", Some(reason));
        }
    }
}

/// How long a ONE-SHOT worker may sit `Idle` — its turn over, nobody about to
/// send it another — before the ticker settles it and frees its process.
///
/// Ten minutes, and the number is a BACKSTOP, not the mechanism: the headless
/// lane settles and reaps a one-shot worker the moment its `result` event lands
/// (`headless::settle_one_shot_turn`), so a session only reaches this window
/// when that path did not run — an event the reader never saw, a `result`
/// carrying no readable text, or a row rehydrated after a restart. Long enough
/// that it can never race the completion path (which fires within seconds) and
/// short enough that ~300 MB of dead worker is not held for an hour.
///
/// Deliberately NOT the 6-minute staleness cutoff, which answers a different
/// question ("is this process still producing output") for every lane; nothing
/// here changes that sweep for anybody.
const ONE_SHOT_IDLE_REAP_SECS: i64 = 10 * 60;

/// How long a **finished** overnight worker keeps its process before the reap
/// pass ends it. The overnight lane is deliberately not one-shot (its
/// dispatcher may drive several turns), so a finished session is given an hour
/// for a further turn to arrive; a night that has not spoken to a finished
/// worker for an hour is not going to. Measured 2026-09-09 20:02Z: nine
/// overnight workers declared complete on a weekly-limit line and held their
/// processes for eleven hours, 144 MB each, because nothing reaped a finished
/// session outside the app-master label.
const OVERNIGHT_FINISHED_REAP_SECS: i64 = 60 * 60;

/// True when a multi-turn unattended session (overnight, or a Curator worker,
/// whose `/research` and `/harvest` passes take further turns as background
/// lanes report back) has declared itself done (`Finished` / `Exited`) and has
/// been silent for [`OVERNIGHT_FINISHED_REAP_SECS`]. Pure, so the rule can be
/// tested without a registry.
fn multi_turn_worker_done_for_good(
    run_label: Option<&str>,
    state: FleetSessionState,
    last_activity_ms: i64,
    now: i64,
) -> bool {
    (personas_engine::unattended::is_overnight_run(run_label)
        || personas_engine::unattended::is_curator_run(run_label))
        && matches!(
            state,
            FleetSessionState::Finished | FleetSessionState::Exited
        )
        && now - last_activity_ms >= OVERNIGHT_FINISHED_REAP_SECS * 1000
}

/// Backstop for one-shot charter workers (**G21 + G25**), in two shapes:
///
///   • a worker still `Idle` past [`ONE_SHOT_IDLE_REAP_SECS`] is finished as an
///     unmarked end — the same verdict the completion path writes — and reaped;
///   • a worker already `Finished` / `Exited` whose process is still resident
///     is reaped, whichever lane parked it (the mechanical `FLEET:DONE` cue,
///     `unattended_awaiting_pass` closing a blocked worker, a rehydrated row).
///
/// Scoped hard, mirroring the other machine-only passes: only sessions whose
/// `run_label` marks them a one-shot charter dispatch, never an operator's own
/// terminal and never an interactive conversation — those keep their process by
/// design. A session parked on a LIMIT is skipped: `limit_retry_pass` owns it
/// and needs the child alive to retry.
fn one_shot_worker_reap_pass(app: &AppHandle, now: i64) {
    use super::classify::{is_one_shot_worker_label, worker_end_kind, WorkerEndKind};
    let idle_cutoff_ms = ONE_SHOT_IDLE_REAP_SECS * 1000;

    // Pass A — snapshot under the lock; no kill, no emit while it is held.
    // `Some(reason)` = finish it first; `None` = it is already terminal.
    let candidates: Vec<(String, Option<String>)> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                (is_one_shot_worker_label(s.run_label.as_deref())
                    || multi_turn_worker_done_for_good(
                        s.run_label.as_deref(),
                        s.state,
                        s.last_activity_ms,
                        now,
                    ))
                    && s.child_pid.is_some()
                    && !s.reaped
                    && !s.dozing
            })
            .filter_map(|s| match s.state {
                FleetSessionState::Finished | FleetSessionState::Exited => {
                    Some((s.id.clone(), None))
                }
                FleetSessionState::Idle
                    if now - s.last_activity_ms >= idle_cutoff_ms
                        && !matches!(
                            worker_end_kind(s.state_reason.as_deref()),
                            WorkerEndKind::Limit
                        ) =>
                {
                    let reason = super::classify::unmarked_finish_reason(&format!(
                        "no further turn for {} min after the last one",
                        ONE_SHOT_IDLE_REAP_SECS / 60
                    ));
                    Some((s.id.clone(), Some(reason)))
                }
                _ => None,
            })
            .collect()
    };

    // Pass B — act outside the lock; both doors re-validate under their own.
    for (sid, finish_reason) in candidates {
        if let Some(reason) = finish_reason {
            let Some(prev) = registry().finish_unmarked(&sid, &reason) else {
                continue; // it went back to work between the snapshot and here
            };
            super::pty::emit_session_state(app, &sid, Some(prev), "finished", Some(reason.clone()));
            super::debug_log::lifecycle(&sid, "finished (unmarked, idle backstop)", &reason);
        }
        super::headless::reap_now(app, &sid, "one-shot worker parked with a live process");
    }
}

/// Auto-maintenance (Mechanism 1): forget Athena-owned sessions that have
/// finished or gone dead, so the fleet sidebar self-cleans without a manual
/// kill. Scoped hard for safety:
///   • only sessions Athena spawned (`is_athena_owned`),
///   • only the terminal / rest states `Finished` / `Stale` / `Exited`
///     (never `Running`/`AwaitingInput`/`Idle`/`Spawning`, and never
///     `Hibernated`, which is a deliberate resumable sleep the operator owns),
///   • and `forget_dead` is a second gate — it removes only sessions with no
///     live PTY, so a `Stale` session that revived to `Running` between the
///     snapshot and the act (regaining a live child) is left untouched.
/// On removal the durable `fleet_sessions` row is pruned too (`note_removed`)
/// so a forgotten session does not resurrect on the next rehydrate.
fn auto_forget_pass(app: &AppHandle) {
    // Pass A — snapshot candidate ids under the lock; no IO while it is held.
    let candidates: Vec<String> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                matches!(
                    s.state,
                    FleetSessionState::Finished
                        | FleetSessionState::Stale
                        | FleetSessionState::Exited
                )
            })
            .map(|s| s.id.clone())
            .collect()
    };
    // Pass B — act per candidate outside the lock. Both `is_athena_owned` and
    // `forget_dead` re-take the lock briefly and re-validate current truth, so
    // a session that moved on between the passes is skipped, not clobbered.
    for sid in candidates {
        if !registry().is_athena_owned(&sid) {
            continue;
        }
        if registry().forget_dead(&sid) {
            super::persist::note_removed(app, &sid);
            super::pty::emit_registry_changed(app, "removed", &sid);
        }
    }
}

/// How long a machine-dispatched worker that has ended stays on the grid.
///
/// An hour, matching [`OVERNIGHT_FINISHED_REAP_SECS`]: long enough for the
/// operator to read what a burst delivered, short enough that the fleet does not
/// become an archive. Measured 2026-09-14: 184 `finished` and 78 `stale` App
/// Master workers sat in the footer, some five days old, because
/// `auto_forget_pass` only ever forgot Athena-named sessions and every restart
/// rehydrated the rest.
pub(crate) const MACHINE_WORKER_RETIRE_MS: i64 = 60 * 60 * 1000;

/// How long a retired machine worker's DURABLE row is kept. The App Master's
/// dispatch sweep and the last-dispatch reader decide a task's fate from this
/// row, so it outlives the tile by far; a dispatch still unsettled after two
/// weeks belongs to the orphaned-task sweep, not to this row.
pub(crate) const MACHINE_WORKER_ROW_RETENTION_MS: i64 = 14 * 24 * 60 * 60 * 1000;

/// True when a session is a machine dispatch (App Master, overnight, Dev
/// runner or a contest seat: the run label says so, never a name) that has
/// ENDED and been silent for `after_ms`. Pure, so the ticker, rehydrate and the
/// prune share one rule. A contest seat's record lives in its arena
/// (`runs/<seat>/record.json`), written the moment it settles, so its tile
/// leaves the grid on the same hour as any other machine worker.
///
/// `Stale` counts as ended here even though it is not terminal for an
/// operator's session: a machine worker has nobody coming back to it, and the
/// dispatch sweep already reads `stale` as an end. So does `Hibernated`, for
/// the same reason: for an operator it is a resumable sleep, but the sleep a
/// machine worker gets is `auto_hibernate_pass` freeing a quiet process, and
/// nothing ever wakes it. Measured 2026-09-29: 106 hibernated Curator workers,
/// up to three days old, rehydrated as tiles on every restart.
pub(crate) fn machine_worker_ended_for(
    run_label: Option<&str>,
    state: FleetSessionState,
    last_activity_ms: i64,
    now: i64,
    after_ms: i64,
) -> bool {
    (personas_engine::unattended::is_unattended_run(run_label)
        || super::contest_seat::is_contest_run_label(run_label))
        && matches!(
            state,
            FleetSessionState::Finished
                | FleetSessionState::Stale
                | FleetSessionState::Exited
                | FleetSessionState::Hibernated
        )
        && now - last_activity_ms >= after_ms
}

/// Take ended machine workers off the grid (see [`MACHINE_WORKER_RETIRE_MS`]).
///
/// The counterpart of `auto_forget_pass` for the lanes Athena does not own, with
/// one deliberate difference: the durable row is KEPT (`emit_registry_retired`,
/// not `note_removed`), because the dispatch sweep closes a task from it; a
/// deleted row reads as "could not tell" and the task would stay open.
/// `forget_dead` is the liveness gate: a worker whose process is still resident
/// is left to the reap passes and retired on a later tick.
fn machine_worker_retire_pass(app: &AppHandle, now: i64) {
    let candidates: Vec<String> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                machine_worker_ended_for(
                    s.run_label.as_deref(),
                    s.state,
                    s.last_activity_ms,
                    now,
                    MACHINE_WORKER_RETIRE_MS,
                )
            })
            .map(|s| s.id.clone())
            .collect()
    };
    for sid in candidates {
        if registry().forget_dead(&sid) {
            super::debug_log::lifecycle(&sid, "retired", "machine worker ended an hour ago");
            super::pty::emit_registry_retired(app, &sid);
        }
    }
}

/// Per-session mechanical retry state for the Claude server/usage-limit lane.
#[derive(Clone, Copy, Default)]
struct LimitRetry {
    /// Wall-clock ms of the last attempt.
    last_ms: i64,
    /// Attempts made so far (capped by [`LIMIT_RETRY_MAX`]).
    count: u32,
    /// Reset time parsed from the banner, `0` when unknown/unparseable.
    reset_at_ms: i64,
    /// Whether the ONE scheduled post-reset attempt has already fired. After
    /// it does we fall back to the blind cadence — if the stated time was
    /// wrong (or the limit outlasted it) the session must still recover.
    fired_after_reset: bool,
}

/// Give back the attempt charged to a retry whose keystroke never landed.
///
/// `limit_retry_pass` charges the attempt BEFORE typing, because the typing is
/// fire-and-forget. When the write is refused (a dead PTY, a session that left
/// the registry between the snapshot and the write) the attempt did not happen,
/// and counting it burns the [`LIMIT_RETRY_MAX`] budget on keystrokes nobody
/// ever sent — the ledger then reads "retried 24 times" for a session that was
/// never typed into once.
///
/// The cadence stamp (`last_ms`) is deliberately KEPT: a PTY that refuses
/// writes must not be re-attempted every single tick. A scheduled post-reset
/// attempt also gets its one shot back (`fired_after_reset`), since the point of
/// that flag is "the ETA was spent", and it was not.
fn refund_limit_retry(session_id: &str, was_scheduled: bool) {
    let mut m = limit_retry_map().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = m.get_mut(session_id) {
        entry.count = entry.count.saturating_sub(1);
        if was_scheduled {
            entry.fired_after_reset = false;
        }
    }
}

fn limit_retry_map() -> &'static Mutex<HashMap<String, LimitRetry>> {
    static MAP: OnceLock<Mutex<HashMap<String, LimitRetry>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Grace after the stated reset before the single scheduled retry fires —
/// Claude's clock and ours are not the same clock, and a retry that lands one
/// second early just burns the attempt.
const LIMIT_RESET_GRACE_MS: i64 = 2 * 60 * 1000;

/// Extract the reset time Claude states in its limit banner and resolve it to
/// an absolute wall-clock ms.
///
/// The live banner (2026-07-24) reads:
/// `You've hit your session limit · resets 7:50pm (Europe/Prague) …`
///
/// Design decisions, both deliberate:
/// - **The stated time is treated as LOCAL wall-clock.** The banner shows the
///   user's own timezone, so the machine's local clock already agrees with it.
///   The `(Europe/Prague)` parenthetical is display-only; parsing it would mean
///   shipping a tz database for zero behavioural gain.
/// - **Ambiguity yields `None`**, which keeps today's blind retry cadence
///   exactly as-is. A wrong ETA is worse than no ETA: it would silence the
///   retries until a moment that never comes.
///
/// A stated time that has already passed today is read as tomorrow (a limit
/// hit at 11pm resetting "7:50am" is the next morning).
pub fn parse_limit_reset(screen: &str, now_ms: i64) -> Option<i64> {
    use chrono::{Duration, Local, NaiveTime, TimeZone};

    let lower = screen.to_lowercase();
    // Anchor on the word that introduces the time so we never pick up an
    // unrelated clock elsewhere on the screen (a log timestamp, a diff line).
    let anchor = [
        "resets ",
        "reset at ",
        "resets at ",
        "will reset ",
        "resume at ",
    ]
    .iter()
    .filter_map(|kw| lower.find(kw).map(|i| i + kw.len()))
    .min()?;
    let tail: String = lower[anchor..].chars().take(24).collect();
    let (hour, minute) = parse_clock(&tail)?;

    let now = Local.timestamp_millis_opt(now_ms).single()?;
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let today = now.date_naive();
    let candidate = Local
        .from_local_datetime(&today.and_time(time))
        .single()
        .or_else(|| {
            // DST spring-forward gap / fold: nudge a day rather than guess.
            Local
                .from_local_datetime(&today.succ_opt()?.and_time(time))
                .single()
        })?;
    let resolved = if candidate.timestamp_millis() <= now_ms {
        Local
            .from_local_datetime(&(today + Duration::days(1)).and_time(time))
            .single()?
    } else {
        candidate
    };
    // Sanity floor: a "reset" more than 24h out is a misparse, not a limit.
    let ms = resolved.timestamp_millis();
    if ms - now_ms > 24 * 60 * 60 * 1000 {
        return None;
    }
    Some(ms)
}

/// Pull `(hour_24, minute)` off the front of `tail` (already lowercased).
/// Accepts `7:50pm`, `7:50 pm`, `19:50`, `7pm`. Anything else → `None`.
fn parse_clock(tail: &str) -> Option<(u32, u32)> {
    let bytes: Vec<char> = tail.chars().collect();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        // Only skip immediate padding — a digit must start within a few chars,
        // otherwise the anchor wasn't followed by a time at all.
        if i >= 3 {
            return None;
        }
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start || i - start > 2 {
        return None;
    }
    let mut hour: u32 = bytes[start..i].iter().collect::<String>().parse().ok()?;
    let mut minute: u32 = 0;
    if i < bytes.len() && bytes[i] == ':' {
        i += 1;
        let ms = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i - ms != 2 {
            return None;
        }
        minute = bytes[ms..i].iter().collect::<String>().parse().ok()?;
    }
    // Optional whitespace then an am/pm marker.
    let rest: String = bytes[i..].iter().collect();
    let rest = rest.trim_start();
    let meridiem = if rest.starts_with("pm") {
        Some(true)
    } else if rest.starts_with("am") {
        Some(false)
    } else {
        None
    };
    match meridiem {
        Some(true) => {
            if hour > 12 {
                return None; // "19:50pm" is not a time
            }
            if hour != 12 {
                hour += 12;
            }
        }
        Some(false) => {
            if hour > 12 {
                return None;
            }
            if hour == 12 {
                hour = 0;
            }
        }
        // Bare 24h clock — a bare `7:50` with no meridiem below 13 is
        // genuinely ambiguous (7:50am or 7:50pm?), so refuse it rather than
        // schedule a retry against a coin flip. `19:50` is unambiguous.
        None => {
            if minute == 0 && !tail.contains(':') {
                return None; // bare "7" is a token, not a time
            }
            if hour < 13 {
                return None;
            }
        }
    }
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// Screen signature of a Claude-side limit / transient server error. Kept
/// deliberately narrow — sessions legitimately *talk about* rate limits, so
/// bare "rate limit" does not match. "session limit" / "usage-credits" are the
/// REAL banner text observed live 2026-07-24 ("You've hit your session limit ·
/// resets 7:50pm … /usage-credits to finish what you're working on") — the
/// first signature guess missed it and 8 of 16 sessions sat invisible.
///
/// `pub(super)` so [`super::classify::worker_end_kind`] reads the SAME shapes
/// rather than mirroring them — a second copy of this list is exactly how the
/// 8-of-16 miss above would come back on a different lane.
pub(super) fn screen_shows_limit_error(screen: &str) -> bool {
    let s = screen.to_lowercase();
    s.contains("usage limit")
        || s.contains("session limit")
        // "You've hit your weekly limit · resets Sep 13" — the CLI's wording for
        // the seven-day window. Measured 2026-09-09 20:02Z: nine overnight
        // workers ended on that line, were filed `finished` ("Task complete:
        // You've hit your weekly limit…") and held their processes for eleven
        // hours, because "weekly limit · resets" matched none of the phrases
        // below.
        || (s.contains("hit your") && s.contains("limit"))
        || s.contains("usage-credits")
        || s.contains("limit will reset")
        || s.contains("limit resets")
        || s.contains("overloaded_error")
        || s.contains("api error")
        || (s.contains("rate limit") && (s.contains("retry") || s.contains("try again")))
}

const LIMIT_RETRY_INTERVAL_MS: i64 = 4 * 60 * 1000;
/// A dozed limited session retries on a slower cadence — each attempt is a
/// wake (process spawn) + typed `continue`, and a session limit can be hours
/// from reset. 15-minute wake cycles keep the cost at ~4 spawns/hour while
/// still converging within minutes of the limit lifting.
const LIMIT_RETRY_DOZED_INTERVAL_MS: i64 = 15 * 60 * 1000;
/// High cap: a 5-hour session-limit window at mixed cadence needs ~20+
/// attempts to ride out. Attempts are cheap (a typed word / a wake).
const LIMIT_RETRY_MAX: u32 = 24;

/// Athena-autonomy for Claude-side outages (2026-07-24): a session that hit a
/// usage/rate limit or transient server error used to sit parked until the
/// operator noticed. In autonomous mode the retry is MECHANICAL — no Athena
/// turn spent (her turns fail under the same limit): every ~4 min, type a
/// confirmed-submit "continue" into the parked session; once the limit lifts,
/// the turn resumes and the state machine takes over. The retry stamp also
/// arms the doze guard so the process stays alive between attempts; after
/// [`LIMIT_RETRY_MAX`] attempts the session is left to doze (a multi-hour cap
/// is the operator's call — the next app-side wake still finds it).
/// Read every PARKED session's transcript tail and give it a typed verdict.
///
/// "Stale" conflated three situations the operator responds to completely
/// differently — the task is DONE, the session is BLOCKED on a question or a
/// permission prompt, or it is genuinely HUNG mid-tool — and the ticker never
/// looked at the one artifact that knows which: the transcript. This pass
/// closes that, and maps each verdict onto the EXISTING lifecycle rather than
/// inventing a state:
///
/// - `Done`   → `mark_finished` (the same path the `FLEET:DONE` cue uses), and
///   the completion is handed to Athena's fleet bridge so a finished
///   run finally reaches the chat instead of dying in the grid.
/// - `Blocked`→ `AwaitingInput` with a typed reason.
/// - `Hung`   → left `Stale`; only the typed kind is stamped, because the
///   existing frozen reasons already say it well.
fn classify_pass(app: &AppHandle, grew_ids: &HashSet<String>) {
    use super::classify::{classify_parked, verdict_token, BlockedKind, ParkedVerdict};

    // Candidates: parked states only. A Running session is not parked, and a
    // Finished/Exited one has nothing left to decide.
    let candidates: Vec<(String, Option<String>)> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                matches!(
                    s.state,
                    FleetSessionState::Stale
                        | FleetSessionState::AwaitingInput
                        | FleetSessionState::Idle
                )
            })
            .map(|s| (s.id.clone(), s.claude_session_id.clone()))
            .collect()
    };

    for (sid, csid) in candidates {
        let Some(csid) = csid else { continue };
        let Some(tail) = super::transcript_read::tail_lines(&csid) else {
            continue;
        };
        let screen = registry()
            .render_screen_for(&sid)
            .map(|(_, lines)| lines.join("\n"));
        let verdict = classify_parked(&tail, screen.as_deref(), grew_ids.contains(&sid));
        if verdict == ParkedVerdict::Unknown {
            continue;
        }
        let changed = registry().set_stale_kind(&sid, verdict_token(&verdict).map(str::to_string));

        match &verdict {
            ParkedVerdict::Done { summary } => {
                let summary = if summary.is_empty() {
                    "detected complete".to_string()
                } else {
                    summary.clone()
                };
                if let Some(prev) = registry().mark_finished(&sid, &summary) {
                    super::pty::emit_session_state(
                        app,
                        &sid,
                        Some(prev),
                        "finished",
                        Some(format!("Task complete: {summary}")),
                    );
                    super::debug_log::athena(
                        &sid,
                        "finished (classified)",
                        &format!("transcript tail reads as done — {summary}"),
                    );
                    crate::commands::companion::fleet_bridge::notify_completion(
                        app, &sid, &summary,
                    );
                }
            }
            ParkedVerdict::Blocked(kind) => {
                let reason = match kind {
                    BlockedKind::Question => {
                        "Waiting on your answer — the session asked a question."
                    }
                    BlockedKind::Permission => {
                        "Waiting on you — a permission or login prompt is on screen."
                    }
                };
                if let Some(prev) = registry().escalate_to_awaiting(&sid, reason) {
                    super::pty::emit_session_state(
                        app,
                        &sid,
                        Some(prev),
                        "awaiting_input",
                        Some(reason.to_string()),
                    );
                } else if changed {
                    super::pty::emit_registry_changed(app, "updated", &sid);
                }
            }
            // Hung keeps whatever frozen reason the time rules already wrote —
            // they describe it accurately. Only the typed kind is new.
            ParkedVerdict::Hung(_) => {
                if changed {
                    super::pty::emit_registry_changed(app, "updated", &sid);
                }
            }
            ParkedVerdict::Unknown => {}
        }
    }
}

fn limit_retry_pass(app: &AppHandle, now: i64) {
    let candidates: Vec<(String, bool)> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                matches!(
                    s.state,
                    FleetSessionState::AwaitingInput
                        | FleetSessionState::Stale
                        | FleetSessionState::Idle
                )
            })
            .map(|s| (s.id.clone(), s.dozing || s.child_pid.is_none()))
            .collect()
    };
    // Entries for sessions the registry no longer knows (wake replaced the id
    // via lineage, or the row was removed) just age out here.
    {
        let ids: std::collections::HashSet<String> =
            candidates.iter().map(|(id, _)| id.clone()).collect();
        let mut m = limit_retry_map().lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|id, _| ids.contains(id));
    }
    for (sid, asleep) in candidates {
        let Some((_, lines)) = registry().render_screen_for(&sid) else {
            continue;
        };
        let screen = lines.join("\n");
        if !screen_shows_limit_error(&screen) {
            let mut m = limit_retry_map().lock().unwrap_or_else(|e| e.into_inner());
            m.remove(&sid);
            // The session moved on — drop the countdown so the tile stops
            // advertising a reset that no longer gates anything.
            if registry().set_limit_reset(&sid, None) {
                super::pty::emit_registry_changed(app, "updated", &sid);
            }
            continue;
        }
        let mut entry = {
            let m = limit_retry_map().lock().unwrap_or_else(|e| e.into_inner());
            m.get(&sid).copied().unwrap_or_default()
        };
        // Read the ETA off the banner once (it does not change while parked)
        // and publish it — the operator can now SEE when the fleet comes back
        // instead of watching blind retries burn cycles.
        if entry.reset_at_ms == 0 {
            if let Some(at) = parse_limit_reset(&screen, now) {
                entry.reset_at_ms = at;
                if registry().set_limit_reset(&sid, Some(at)) {
                    super::pty::emit_registry_changed(app, "updated", &sid);
                }
                super::debug_log::athena(
                    &sid,
                    "limit eta",
                    &format!(
                        "banner states a reset — one retry scheduled in {}s",
                        (at + LIMIT_RESET_GRACE_MS - now) / 1000
                    ),
                );
            }
        }
        let interval = if asleep {
            LIMIT_RETRY_DOZED_INTERVAL_MS
        } else {
            LIMIT_RETRY_INTERVAL_MS
        };
        // Known ETA → hold fire until reset + grace, then spend exactly ONE
        // attempt. Unknown ETA (or that attempt already spent, meaning the
        // stated time did not hold) → today's blind cadence, unchanged.
        let scheduled = entry.reset_at_ms > 0 && !entry.fired_after_reset;
        if scheduled {
            if now < entry.reset_at_ms + LIMIT_RESET_GRACE_MS {
                continue;
            }
        } else if entry.count >= LIMIT_RETRY_MAX || now - entry.last_ms < interval {
            continue;
        }
        let count = entry.count;
        {
            entry.last_ms = now;
            entry.count += 1;
            if scheduled {
                entry.fired_after_reset = true;
            }
            let mut m = limit_retry_map().lock().unwrap_or_else(|e| e.into_inner());
            m.insert(sid.clone(), entry);
        }
        // Keep the process alive across the retry window (doze guard).
        crate::commands::companion::fleet_bridge::stamp_pending_assessment(&sid);
        super::debug_log::athena(
            &sid,
            "limit retry",
            &format!(
                "limit screen — mechanical retry {}/{} ({})",
                count + 1,
                LIMIT_RETRY_MAX,
                if asleep {
                    "wake + `continue`"
                } else {
                    "typing `continue`"
                }
            ),
        );
        if asleep {
            // The dozed process is gone — resume it (lineage-adopting wake),
            // then type `continue` once it boots. Under a still-active limit
            // the turn fails again and the session re-dozes in ~60s; the next
            // cycle fires in 15 min. Converges shortly after the limit lifts.
            let app = app.clone();
            let old = sid.clone();
            tauri::async_runtime::spawn(async move {
                match crate::commands::fleet::commands::fleet_wake_session(
                    app,
                    old.clone(),
                    None,
                    None,
                )
                .await
                {
                    Ok(new_id) => {
                        tokio::time::sleep(std::time::Duration::from_secs(25)).await;
                        if let Err(e) = registry().write_text_line(&new_id, "continue") {
                            // 25 s after the wake, the fresh PTY refused the
                            // keystroke. The attempt did not happen — refund it
                            // (against the OLD id, which still keys the entry
                            // until the wake's lineage swap ages it out) and say
                            // so on the session the operator is looking at.
                            tracing::warn!(
                                session_id = %new_id,
                                woke_from = %old,
                                error = %e,
                                "limit retry: the `continue` keystroke was refused after a wake"
                            );
                            refund_limit_retry(&old, scheduled);
                            registry().set_state_reason(
                                &new_id,
                                "Limit retry woke this session but the `continue` keystroke was refused — the terminal is not accepting input.",
                            );
                            super::debug_log::athena(
                                &old,
                                "limit retry",
                                "woke the session but the `continue` keystroke was refused — attempt refunded",
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(session_id = %old, error = %e, "limit retry: wake failed");
                    }
                }
            });
        } else if let Err(e) = registry().write_text_line(&sid, "continue") {
            // The PTY refused the write: nothing was typed, so nothing was
            // attempted. Refund the charge, report it on the tile, and let the
            // cadence hold the next try.
            tracing::warn!(
                session_id = %sid,
                error = %e,
                "limit retry: the `continue` keystroke was refused"
            );
            refund_limit_retry(&sid, scheduled);
            registry().set_state_reason(
                &sid,
                "Limit retry could not type `continue` — the terminal is not accepting input.",
            );
            super::debug_log::athena(
                &sid,
                "limit retry",
                "the `continue` keystroke was refused — attempt refunded",
            );
        }
    }
}

/// Seconds a session may sit in `Stale` / `AwaitingInput` before its process
/// is dozed (light sleep — freed but displayed state kept; see
/// `registry::doze`). Override with `PERSONAS_FLEET_DOZE_SECS`; `0` disables.
const DOZE_AFTER_SECS: i64 = 60;

/// Light-sleep pass: free the process of any session that has sat in `Stale`
/// or `AwaitingInput` past `DOZE_AFTER_SECS` — the operator clearly isn't
/// mid-reply, and four parked `claude` processes cost real RAM/CPU. Unlike
/// auto-hibernate this keeps the DISPLAYED state (the tile still says what the
/// session was doing, with a sleep indicator), always applies (no settings
/// toggle — it's the resource floor), and wakes on the operator's return
/// (selecting the session resumes it via `claude --resume`).
///
/// Timing derives from signals that already exist rather than a new
/// state-age field:
/// - `AwaitingInput` stamps `last_activity_ms` on entry and any real progress
///   revives the session out of the state — so `now - idle_since ≥ doze` means
///   "has been waiting on the human for at least that long".
/// - `Stale` *means* `idle_since` is already past the stale cutoff, so "stale
///   for a minute" is `idle_since ≥ cutoff + doze`.
///
/// Athena interplay: her orchestration wake fires within seconds of
/// `AwaitingInput` and her verdict lands well inside the doze window; a
/// session she auto-fires goes `Running` (never dozed), a deferred one is
/// exactly the "waiting on the human" case doze exists for. `doze()` itself
/// re-validates state + a bound claude id under the lock, so never-attached
/// rows (nothing to resume) are skipped by construction.
fn doze_pass(app: &AppHandle, now: i64, stale_cutoff_ms: i64) {
    let doze_secs = env_secs("PERSONAS_FLEET_DOZE_SECS", DOZE_AFTER_SECS);
    if doze_secs <= 0 {
        return;
    }
    let doze_ms = doze_secs * 1000;

    // Snapshot candidates without holding the lock across the kills.
    let candidates: Vec<String> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                if s.dozing
                    || s.child_pid.is_none()
                    || exempt_from_silence_sweep(s.run_label.as_deref())
                {
                    return false;
                }
                let idle_since = s.last_grew_ms.max(s.last_activity_ms);
                match s.state {
                    FleetSessionState::AwaitingInput => now - idle_since >= doze_ms,
                    FleetSessionState::Stale => now - idle_since >= stale_cutoff_ms + doze_ms,
                    // Declared complete — nothing left to type; free the
                    // process on the same window as awaiting.
                    FleetSessionState::Finished => now - idle_since >= doze_ms,
                    _ => false,
                }
            })
            .map(|s| s.id.clone())
            .collect()
    };

    for sid in candidates {
        // Athena still owes this session a verdict (its wake is queued or in
        // flight) — freeing the process now would strand her eventual answer
        // (typing fails closed once the writer is gone). Observed in the 30x
        // burst: queued wakes outlived the 60s doze window. The guard expires
        // after 6 min so a wedged turn can't pin sessions awake.
        if crate::commands::companion::fleet_bridge::has_pending_assessment(&sid) {
            continue;
        }
        if registry().doze(&sid) {
            tracing::info!(session_id = %sid, "fleet doze: freed a parked session's process (state kept)");
            super::debug_log::sleep_event(
                &sid,
                "dozed",
                &format!("parked {doze_secs}s+ — process freed, state kept; select to wake"),
            );
            // No state event — the state deliberately didn't change. The
            // registry-changed refresh carries the `dozing` flag to the UI.
            super::pty::emit_registry_changed(app, "updated", &sid);
        }
    }
}

/// Auto-hibernate Idle/Stale sessions that have been inactive past the
/// configured threshold (P3.2). Only fires when enabled; only targets
/// genuinely-resting sessions with a bound `claude_session_id` (so they can
/// be resumed) — never `AwaitingInput` (the user may be mid-response).
fn auto_hibernate_pass(app: &AppHandle) {
    if !AUTO_HIBERNATE_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let after_secs = AUTO_HIBERNATE_AFTER_SECS.load(Ordering::Relaxed) as i64;
    let cutoff = now_ms() - after_secs * 1000;

    // Collect candidates under the lock, then hibernate outside it (hibernate
    // re-locks the registry).
    let candidates: Vec<String> = {
        let map = registry()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|s| {
                matches!(s.state, FleetSessionState::Idle | FleetSessionState::Stale)
                    && s.claude_session_id.is_some()
                    // Already process-free (dozed, or rehydrated after a
                    // restart) — there is nothing left to free, and flipping
                    // the row to `Hibernated` would only hide what it was
                    // doing. Wake is the same gesture either way.
                    && !s.dozing
                    && s.child_pid.is_some()
                    && s.last_activity_ms < cutoff
            })
            .map(|s| s.id.clone())
            .collect()
    };

    for sid in candidates {
        // `require_resting = true`: re-validate Idle/Stale inside hibernate()'s
        // lock. A hook may have flipped the session to Running/AwaitingInput
        // between our snapshot above and now — never sleep a live turn.
        if registry().hibernate(&sid, true) {
            tracing::info!(session_id = %sid, "fleet auto-hibernate: slept idle session");
            super::pty::emit_session_state(
                app,
                &sid,
                None,
                "hibernated",
                Some(format!(
                    "Auto-hibernated after {} min idle",
                    after_secs / 60
                )),
            );
        }
    }
}

/// Minimal per-session facts the live-slot policy needs — extracted so the
/// eviction choice is a pure, unit-tested decision.
#[derive(Clone)]
struct SlotSnap {
    id: String,
    state: FleetSessionState,
    /// Resumable: hibernate only makes sense with a bound claude_session_id.
    has_cc_id: bool,
    /// Process-backed: only sessions whose process Fleet owns count against
    /// (and can free) a slot. Hooks-only external rows have no child_pid.
    has_pid: bool,
    last_activity_ms: i64,
}

/// Pure live-slot policy: given the fleet's process-backed population and the
/// cap, return the sessions to hibernate — oldest-idle first, Idle/Stale +
/// resumable only, and never more than the overflow. Running / AwaitingInput /
/// Spawning sessions are untouchable (soft cap): evicting working sessions
/// would lose in-flight work, which the never-lose-work rule forbids.
fn live_slot_evictions(snaps: &[SlotSnap], cap: u64) -> Vec<String> {
    if cap == 0 {
        return Vec::new();
    }
    let live = snaps
        .iter()
        .filter(|s| {
            s.has_pid
                && !matches!(
                    s.state,
                    FleetSessionState::Exited | FleetSessionState::Hibernated
                )
        })
        .count() as u64;
    if live <= cap {
        return Vec::new();
    }
    let overflow = (live - cap) as usize;
    let mut candidates: Vec<&SlotSnap> = snaps
        .iter()
        .filter(|s| {
            s.has_pid
                && s.has_cc_id
                && matches!(s.state, FleetSessionState::Idle | FleetSessionState::Stale)
        })
        .collect();
    candidates.sort_by_key(|s| s.last_activity_ms);
    candidates
        .into_iter()
        .take(overflow)
        .map(|s| s.id.clone())
        .collect()
}

/// Snapshot the registry into the pure policy's shape.
fn slot_snapshot() -> Vec<SlotSnap> {
    let map = registry()
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.values()
        .map(|s| SlotSnap {
            id: s.id.clone(),
            state: s.state,
            has_cc_id: s.claude_session_id.is_some(),
            has_pid: s.child_pid.is_some(),
            last_activity_ms: s.last_activity_ms,
        })
        .collect()
}

/// Enforce the live-slot cap: hibernate overflow Idle/Stale sessions (oldest
/// idle first) until the process-backed live count fits the cap. Runs every
/// ticker tick; also the rebalance path after a burst of spawns.
fn live_slot_pass(app: &AppHandle) {
    let cap = super::queue::cap_via_app(app);
    if cap == 0 {
        return;
    }
    let evict = live_slot_evictions(&slot_snapshot(), cap);
    for sid in evict {
        // `require_resting = true`: re-validate Idle/Stale inside hibernate()'s
        // lock — a hook may have flipped the session to Running/AwaitingInput
        // between the snapshot and now. Never sleep a live turn.
        if registry().hibernate(&sid, true) {
            tracing::info!(session_id = %sid, cap, "fleet live-slots: hibernated overflow session");
            super::pty::emit_session_state(
                app,
                &sid,
                None,
                "hibernated",
                Some(format!(
                    "Hibernated to stay within the live-session limit ({cap}) — wake to resume"
                )),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    /// A contest seat and a fleet-door run are exempt from the silence sweep
    /// (never stamped stale, never dozed); every other label, and a lookalike,
    /// is not.
    #[test]
    fn only_a_contest_seat_or_a_door_run_is_exempt_from_the_silence_sweep() {
        use personas_engine::unattended::app_master_run_label;
        let seat =
            crate::commands::fleet::contest_seat::contest_run_label("p1", "c1", "grok-4.6_high");
        assert!(super::exempt_from_silence_sweep(Some(&seat)));
        // A seat labelled before the project joined the label keeps its exemption.
        assert!(super::exempt_from_silence_sweep(Some(
            "contest:c1:grok-4.6_high"
        )));
        assert!(!super::exempt_from_silence_sweep(Some("contest:p1/c1")));
        assert!(!super::exempt_from_silence_sweep(Some(
            &app_master_run_label("p1")
        )));
        assert!(!super::exempt_from_silence_sweep(Some("contest notes")));
        assert!(!super::exempt_from_silence_sweep(Some("contest:c1")));
        assert!(!super::exempt_from_silence_sweep(None));
        assert!(super::exempt_from_silence_sweep(Some(
            "fleet-door:lens_scan:bp nightly"
        )));
        assert!(super::exempt_from_silence_sweep(Some(
            "fleet-door:app_master"
        )));
        assert!(!super::exempt_from_silence_sweep(Some("fleet door")));
    }

    /// Only machine dispatches that ENDED leave the grid, and only once silent
    /// past the window; an operator's session and a live state never do.
    #[test]
    fn an_ended_machine_worker_retires_after_its_window_and_nothing_else_does() {
        use super::{machine_worker_ended_for, MACHINE_WORKER_RETIRE_MS as W};
        use crate::commands::fleet::types::FleetSessionState as S;
        use personas_engine::unattended::{
            app_master_run_label, curator_run_label, overnight_run_label,
        };
        const NOW: i64 = 1_700_000_000_000;
        let am = app_master_run_label("p1");
        let night = overnight_run_label("bank");
        let curator = curator_run_label("plan");
        let seat = crate::commands::fleet::contest_seat::contest_run_label("p1", "c1", "seat-a");
        for state in [S::Finished, S::Stale, S::Exited, S::Hibernated] {
            assert!(machine_worker_ended_for(Some(&am), state, NOW - W, NOW, W));
            assert!(machine_worker_ended_for(
                Some(&curator),
                state,
                NOW - W,
                NOW,
                W
            ));
            assert!(machine_worker_ended_for(
                Some(&seat),
                state,
                NOW - W,
                NOW,
                W
            ));
            assert!(machine_worker_ended_for(
                Some(&night),
                state,
                NOW - W,
                NOW,
                W
            ));
            // Inside the window it stays.
            assert!(!machine_worker_ended_for(
                Some(&am),
                state,
                NOW - W + 1,
                NOW,
                W
            ));
            // An operator's run, named or not, is never retired by this rule.
            assert!(!machine_worker_ended_for(None, state, 0, NOW, W));
            assert!(!machine_worker_ended_for(
                Some("app master notes"),
                state,
                0,
                NOW,
                W
            ));
        }
        for state in [S::Running, S::AwaitingInput, S::Idle, S::Spawning] {
            assert!(!machine_worker_ended_for(Some(&am), state, 0, NOW, W));
        }
    }

    /// A session first seen by the ticker starts its silence clock at the
    /// transcript's last write, so a restart does not hand it a fresh fuse.
    #[test]
    fn the_growth_clock_seeds_from_the_transcripts_mtime_not_from_boot() {
        use super::seed_grew_ms;
        const NOW: i64 = 1_700_000_000_000;
        // Three days of silence stay three days of silence across a restart.
        assert_eq!(
            seed_grew_ms(NOW - 3 * 24 * 3_600_000, NOW),
            NOW - 3 * 24 * 3_600_000
        );
        // Unreadable or future mtimes fall back to `now` (the old behaviour).
        assert_eq!(seed_grew_ms(0, NOW), NOW);
        assert_eq!(seed_grew_ms(NOW + 60_000, NOW), NOW);
        assert_eq!(seed_grew_ms(NOW, NOW), NOW);
    }

    /// The multi-turn reap rule: label, declared end, and an hour of silence —
    /// all three, or the process stays (a night may still send a turn).
    #[test]
    fn a_finished_overnight_worker_is_reaped_only_after_an_hour_of_silence() {
        use super::{multi_turn_worker_done_for_good, OVERNIGHT_FINISHED_REAP_SECS};
        use crate::commands::fleet::types::FleetSessionState as S;
        let hour = OVERNIGHT_FINISHED_REAP_SECS * 1000;
        let now = 10 * hour;
        let label = Some("overnight: bank-edge");
        assert!(multi_turn_worker_done_for_good(
            label,
            S::Finished,
            now - hour,
            now
        ));
        assert!(multi_turn_worker_done_for_good(
            label,
            S::Exited,
            now - 2 * hour,
            now
        ));
        assert!(
            !multi_turn_worker_done_for_good(label, S::Finished, now - hour + 1, now),
            "a minute short of the hour is not the hour"
        );
        assert!(
            !multi_turn_worker_done_for_good(label, S::Running, now - 3 * hour, now),
            "a running night is never reaped by this rule"
        );
        assert!(
            !multi_turn_worker_done_for_good(label, S::Idle, now - 3 * hour, now),
            "idle between turns is the overnight lane's normal state"
        );
        // Curator's workers are the same multi-turn shape.
        let curator = personas_engine::unattended::curator_run_label("refill");
        assert!(multi_turn_worker_done_for_good(
            Some(&curator),
            S::Finished,
            now - hour,
            now
        ));
        assert!(
            !multi_turn_worker_done_for_good(Some(&curator), S::Idle, now - 3 * hour, now),
            "idle between turns is also a Curator worker's normal state"
        );
        assert!(
            !multi_turn_worker_done_for_good(Some("app-master:x"), S::Finished, now - hour, now),
            "the one-shot lane has its own rule"
        );
        assert!(!multi_turn_worker_done_for_good(
            None,
            S::Finished,
            now - hour,
            now
        ));
    }

    use super::*;

    /// The sweeper must reach the registry's state door for EVERY verdict.
    ///
    /// Asserted against this file's own source because the condition is
    /// "nobody wrote the field", which no runtime fixture can observe: a
    /// bypass produces exactly the same session, minus the transition-table
    /// check and the waiter wake. The census engine cannot express it either —
    /// `run-census.mjs` fails any rule that matches zero files anywhere, and
    /// "zero matches" is precisely the passing state here.
    #[test]
    fn the_sweeper_never_assigns_state_outside_the_registry_door() {
        // Assembled at runtime so this assertion cannot match itself.
        let needle: String = ["session", ".state", " ="].concat();
        let src = include_str!("stale.rs");
        assert!(
            !src.contains(&needle),
            "stale.rs assigns session state inline — route it through \
             `registry::apply_transition` (the one state door) instead"
        );
    }

    #[test]
    fn a_refused_keystroke_does_not_burn_a_retry_attempt() {
        // Fixture-driven: the bookkeeping, not the PTY. `limit_retry_pass`
        // charges the attempt before typing (the typing is fire-and-forget), so
        // the refund is the only thing standing between "the write was refused"
        // and a ledger that claims 24 retries nobody ever sent.
        let sid = "unit-limit-refund";
        let put = |e: LimitRetry| {
            limit_retry_map()
                .lock()
                .unwrap_or_else(|x| x.into_inner())
                .insert(sid.to_string(), e);
        };
        let get = || {
            limit_retry_map()
                .lock()
                .unwrap_or_else(|x| x.into_inner())
                .get(sid)
                .copied()
                .expect("entry present")
        };

        // A blind-cadence attempt: the count is given back, the cadence is not
        // (a PTY that refuses writes must not be hammered every tick).
        put(LimitRetry {
            last_ms: NOW,
            count: 4,
            reset_at_ms: 0,
            fired_after_reset: false,
        });
        refund_limit_retry(sid, false);
        assert_eq!(get().count, 3);
        assert_eq!(
            get().last_ms,
            NOW,
            "the cadence stamp must survive a refund"
        );

        // The ONE scheduled post-reset attempt also comes back — the ETA was
        // not actually spent.
        put(LimitRetry {
            last_ms: NOW,
            count: 1,
            reset_at_ms: NOW,
            fired_after_reset: true,
        });
        refund_limit_retry(sid, true);
        assert_eq!(get().count, 0);
        assert!(!get().fired_after_reset);

        // Never underflows, and an unknown id is a no-op rather than a panic.
        refund_limit_retry(sid, false);
        assert_eq!(get().count, 0);
        refund_limit_retry("unit-limit-refund-absent", true);

        limit_retry_map()
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .remove(sid);
    }

    #[test]
    fn cutoff_is_sane() {
        // Sanity: the cutoff (6 min) sits between 1 minute (too jumpy — fires while
        // the user is still typing into the console) and 60 minutes (too slow).
        const _: () = assert!(STALE_AFTER_SECS >= 60);
        const _: () = assert!(STALE_AFTER_SECS <= 3600);
    }

    // now=10_000_000ms, cutoff=5min. "fresh" grew 1min ago, "old" grew 6min ago.
    const NOW: i64 = 10_000_000;
    const CUTOFF: i64 = 5 * 60 * 1000;
    const FRESH: i64 = NOW - 60_000; // 1 min ago
    const OLD: i64 = NOW - 6 * 60_000; // 6 min ago

    #[test]
    fn dev_sessions_get_a_much_longer_frozen_fuse() {
        assert!(is_dev_session(Some("athena-dev")));
        assert!(is_dev_session(Some("athena-dev · personas")));
        assert!(!is_dev_session(Some("athena · personas")));
        assert!(!is_dev_session(None));

        // A dev run silent for 10 minutes is a `cargo check`, not a hang: the
        // ordinary 2-min fuse fires, the dev fuse does not.
        let stalled_ms = STALLED_AFTER_SECS * 1000;
        let silent_10min = NOW - 10 * 60_000;
        assert!(
            is_frozen_mid_run(
                FleetSessionState::Running,
                silent_10min,
                silent_10min,
                NOW,
                stalled_ms
            ),
            "ordinary session at 10 min silence reads as frozen"
        );
        assert!(
            !is_frozen_mid_run(
                FleetSessionState::Running,
                silent_10min,
                silent_10min,
                NOW,
                stalled_ms * DEV_SESSION_STALL_MULTIPLIER
            ),
            "a dev session mid-compile must NOT be labelled frozen"
        );
    }

    #[test]
    fn growth_revives_stale_and_idle_to_running() {
        use FleetSessionState::*;
        assert_eq!(
            staleness_transition(Stale, true, OLD, NOW, CUTOFF),
            Some(Running)
        );
        assert_eq!(
            staleness_transition(Idle, true, OLD, NOW, CUTOFF),
            Some(Running)
        );
        // Growth while already Running / AwaitingInput → no state change.
        assert_eq!(staleness_transition(Running, true, OLD, NOW, CUTOFF), None);
        assert_eq!(
            staleness_transition(AwaitingInput, true, OLD, NOW, CUTOFF),
            None
        );
    }

    #[test]
    fn flat_logs_past_cutoff_go_stale() {
        use FleetSessionState::*;
        assert_eq!(
            staleness_transition(Running, false, OLD, NOW, CUTOFF),
            Some(Stale)
        );
        assert_eq!(
            staleness_transition(Idle, false, OLD, NOW, CUTOFF),
            Some(Stale)
        );
        assert_eq!(
            staleness_transition(Spawning, false, OLD, NOW, CUTOFF),
            Some(Stale)
        );
    }

    #[test]
    fn flat_but_recent_stays_put() {
        use FleetSessionState::*;
        assert_eq!(
            staleness_transition(Running, false, FRESH, NOW, CUTOFF),
            None
        );
        assert_eq!(staleness_transition(Idle, false, FRESH, NOW, CUTOFF), None);
    }

    #[test]
    fn awaiting_input_is_never_staled_by_flat_logs() {
        // Waiting on the user is a correct state, not a hung one.
        assert_eq!(
            staleness_transition(FleetSessionState::AwaitingInput, false, OLD, NOW, CUTOFF),
            None,
        );
    }

    #[test]
    fn already_stale_or_terminal_unchanged() {
        use FleetSessionState::*;
        assert_eq!(staleness_transition(Stale, false, OLD, NOW, CUTOFF), None);
        assert_eq!(staleness_transition(Exited, false, OLD, NOW, CUTOFF), None);
        assert_eq!(
            staleness_transition(Hibernated, false, OLD, NOW, CUTOFF),
            None
        );
    }

    const STALL_MS: i64 = STALLED_AFTER_SECS * 1000;
    const SILENT: i64 = NOW - STALL_MS; // PTY last emitted exactly at the threshold
    const EMITTING: i64 = NOW - 5_000; // PTY emitted 5s ago (status redraws)

    #[test]
    fn frozen_running_session_is_flagged() {
        use FleetSessionState::*;
        // Running + total PTY silence + no growth/hooks past threshold → frozen.
        assert!(is_frozen_mid_run(Running, SILENT, SILENT, NOW, STALL_MS));
    }

    #[test]
    fn recent_output_or_activity_is_not_frozen() {
        use FleetSessionState::*;
        // Status line still redrawing → alive (even with flat logs).
        assert!(!is_frozen_mid_run(Running, EMITTING, SILENT, NOW, STALL_MS));
        // Recent growth/hook → working quietly (transcript flushed late).
        assert!(!is_frozen_mid_run(
            Running,
            SILENT,
            NOW - 10_000,
            NOW,
            STALL_MS
        ));
    }

    #[test]
    fn frozen_check_only_applies_to_running_pty_sessions() {
        use FleetSessionState::*;
        // Never produced a byte (0) → never-attached's case, not ours.
        assert!(!is_frozen_mid_run(Running, 0, SILENT, NOW, STALL_MS));
        // Non-Running states are governed by the other rules.
        assert!(!is_frozen_mid_run(Idle, SILENT, SILENT, NOW, STALL_MS));
        assert!(!is_frozen_mid_run(
            AwaitingInput,
            SILENT,
            SILENT,
            NOW,
            STALL_MS
        ));
        assert!(!is_frozen_mid_run(Spawning, SILENT, SILENT, NOW, STALL_MS));
        assert!(!is_frozen_mid_run(Stale, SILENT, SILENT, NOW, STALL_MS));
    }

    // ---- screen-movement corroboration ------------------------------------

    /// A delta measured `age_ms` before NOW.
    fn screen(changed: usize, total: usize, age_ms: i64) -> Option<ScreenDelta> {
        Some(ScreenDelta {
            changed_lines: changed,
            total_lines: total,
            at_ms: NOW - age_ms,
        })
    }

    #[test]
    fn no_delta_means_no_evidence_and_todays_behaviour() {
        // The fallback that makes the whole feature additive: nothing rendered
        // → no verdict → the flat-log rule and the PTY frozen rule decide
        // exactly as they did before.
        assert_eq!(usable_activity(None, NOW, CUTOFF), None);
        assert!(!screen_vetoes_stale(None));
        assert!(!is_frozen_by_screen(
            FleetSessionState::Running,
            None,
            Some(0),
            OLD,
            NOW,
            STALL_MS
        ));
        // And the transition itself is untouched.
        assert_eq!(
            staleness_transition(FleetSessionState::Running, false, OLD, NOW, CUTOFF),
            Some(FleetSessionState::Stale),
        );
    }

    #[test]
    fn unusable_samples_are_discarded() {
        // Too small to classify — `Working` there is a fail-safe, not evidence.
        assert_eq!(usable_activity(screen(1, 4, 0), NOW, CUTOFF), None);
        assert_eq!(usable_activity(screen(0, 3, 0), NOW, CUTOFF), None);
        // Older than the window asking → says nothing about now.
        assert_eq!(
            usable_activity(screen(9, 24, CUTOFF + 1), NOW, CUTOFF),
            None
        );
        // Fresh + classifiable → a real verdict.
        assert_eq!(
            usable_activity(screen(9, 24, 1_000), NOW, CUTOFF),
            Some(ScreenActivity::Working)
        );
        assert_eq!(
            usable_activity(screen(0, 24, 1_000), NOW, CUTOFF),
            Some(ScreenActivity::Silent)
        );
        assert_eq!(
            usable_activity(screen(1, 24, 1_000), NOW, CUTOFF),
            Some(ScreenActivity::Cosmetic)
        );
    }

    #[test]
    fn a_working_screen_vetoes_the_flat_log_stale_verdict() {
        // The flat-log rule still SAYS stale...
        assert_eq!(
            staleness_transition(FleetSessionState::Running, false, OLD, NOW, CUTOFF),
            Some(FleetSessionState::Stale),
        );
        // ...but content is visibly moving, so the tick suppresses it.
        assert!(screen_vetoes_stale(usable_activity(
            screen(9, 24, 1_000),
            NOW,
            CUTOFF
        )));
        // A spinner is not content, and neither is a frozen grid.
        assert!(!screen_vetoes_stale(usable_activity(
            screen(1, 24, 1_000),
            NOW,
            CUTOFF
        )));
        assert!(!screen_vetoes_stale(usable_activity(
            screen(0, 24, 1_000),
            NOW,
            CUTOFF
        )));
        // A tiny screen must never become a "never stale" hole.
        assert!(!screen_vetoes_stale(usable_activity(
            screen(1, 3, 1_000),
            NOW,
            CUTOFF
        )));
    }

    #[test]
    fn silence_clock_starts_holds_and_resets() {
        use FleetSessionState::*;
        let silent = Some(ScreenActivity::Silent);
        // Starts at the first silent observation, then holds that instant.
        assert_eq!(track_silence(None, Running, false, silent, NOW), Some(NOW));
        assert_eq!(
            track_silence(Some(OLD), Running, false, silent, NOW),
            Some(OLD)
        );
        // Any evidence of life clears it.
        assert_eq!(track_silence(Some(OLD), Running, true, silent, NOW), None);
        assert_eq!(
            track_silence(
                Some(OLD),
                Running,
                false,
                Some(ScreenActivity::Cosmetic),
                NOW
            ),
            None,
        );
        assert_eq!(track_silence(Some(OLD), Running, false, None, NOW), None);
        // A parked session shows a static screen by definition — never let
        // that accumulate and fire when it flips back to Running.
        assert_eq!(
            track_silence(Some(OLD), AwaitingInput, false, silent, NOW),
            None
        );
        assert_eq!(track_silence(Some(OLD), Idle, false, silent, NOW), None);
    }

    #[test]
    fn a_sustained_silent_screen_corroborates_frozen() {
        use FleetSessionState::*;
        let silent = Some(ScreenActivity::Silent);
        let since = NOW - STALL_MS; // silent for the whole stall window
                                    // Bytes are still arriving (the PTY rule stays quiet), nothing logged,
                                    // grid frozen throughout → stuck.
        assert!(!is_frozen_mid_run(Running, EMITTING, SILENT, NOW, STALL_MS));
        assert!(is_frozen_by_screen(
            Running,
            silent,
            Some(since),
            SILENT,
            NOW,
            STALL_MS
        ));
    }

    #[test]
    fn screen_frozen_verdict_needs_every_condition() {
        use FleetSessionState::*;
        let silent = Some(ScreenActivity::Silent);
        let since = NOW - STALL_MS;
        // One tick of silence is not sustained silence.
        assert!(!is_frozen_by_screen(
            Running,
            silent,
            Some(NOW),
            SILENT,
            NOW,
            STALL_MS
        ));
        // No clock at all (evidence was lost this tick).
        assert!(!is_frozen_by_screen(
            Running, silent, None, SILENT, NOW, STALL_MS
        ));
        // Recent growth or a hook → working quietly, never flagged.
        assert!(!is_frozen_by_screen(
            Running,
            silent,
            Some(since),
            NOW - 10_000,
            NOW,
            STALL_MS
        ));
        // The screen is moving.
        assert!(!is_frozen_by_screen(
            Running,
            Some(ScreenActivity::Cosmetic),
            Some(since),
            SILENT,
            NOW,
            STALL_MS
        ));
        // Only Running sessions; the rest are governed by the other rules.
        for state in [
            Idle,
            AwaitingInput,
            Spawning,
            Stale,
            Finished,
            Exited,
            Hibernated,
        ] {
            assert!(
                !is_frozen_by_screen(state, silent, Some(since), SILENT, NOW, STALL_MS),
                "{state:?}"
            );
        }
    }

    const ATTACH_MS: i64 = NEVER_ATTACHED_SECS * 1000;

    #[test]
    fn never_attached_flags_silent_unbound_spawn() {
        // Spawning, no cc id, idle past threshold → never attached.
        assert!(is_never_attached(
            FleetSessionState::Spawning,
            false,
            ATTACH_MS,
            ATTACH_MS
        ));
    }

    #[test]
    fn never_attached_ignores_bound_or_active_or_recent() {
        use FleetSessionState::*;
        // Has a cc id → it attached.
        assert!(!is_never_attached(Spawning, true, ATTACH_MS, ATTACH_MS));
        // Recent activity (transcript watcher bumped it) → it's running.
        assert!(!is_never_attached(Spawning, false, 5_000, ATTACH_MS));
        // Already past Spawning → not our case.
        assert!(!is_never_attached(Running, false, ATTACH_MS, ATTACH_MS));
        assert!(!is_never_attached(Idle, false, ATTACH_MS, ATTACH_MS));
    }

    fn snap(
        id: &str,
        state: FleetSessionState,
        has_cc_id: bool,
        has_pid: bool,
        last_activity_ms: i64,
    ) -> SlotSnap {
        SlotSnap {
            id: id.into(),
            state,
            has_cc_id,
            has_pid,
            last_activity_ms,
        }
    }

    #[test]
    fn live_slots_zero_cap_is_off() {
        use FleetSessionState::*;
        let snaps = vec![
            snap("a", Idle, true, true, 1),
            snap("b", Idle, true, true, 2),
        ];
        assert!(live_slot_evictions(&snaps, 0).is_empty());
    }

    #[test]
    fn live_slots_under_cap_evicts_nothing() {
        use FleetSessionState::*;
        let snaps = vec![
            snap("a", Running, true, true, 1),
            snap("b", Idle, true, true, 2),
        ];
        assert!(live_slot_evictions(&snaps, 2).is_empty());
        assert!(live_slot_evictions(&snaps, 5).is_empty());
    }

    #[test]
    fn live_slots_evicts_oldest_idle_first_up_to_overflow() {
        use FleetSessionState::*;
        let snaps = vec![
            snap("working", Running, true, true, 1),
            snap("old-idle", Idle, true, true, 10),
            snap("older-stale", Stale, true, true, 5),
            snap("fresh-idle", Idle, true, true, 100),
        ];
        // 4 live, cap 2 → evict 2, oldest-activity first.
        assert_eq!(
            live_slot_evictions(&snaps, 2),
            vec!["older-stale".to_string(), "old-idle".to_string()]
        );
        // cap 3 → evict only the single oldest candidate.
        assert_eq!(
            live_slot_evictions(&snaps, 3),
            vec!["older-stale".to_string()]
        );
    }

    #[test]
    fn live_slots_never_evicts_working_awaiting_or_unresumable() {
        use FleetSessionState::*;
        let snaps = vec![
            snap("running", Running, true, true, 1),
            snap("awaiting", AwaitingInput, true, true, 2),
            snap("spawning", Spawning, false, true, 3),
            // Idle but no cc id → can't be resumed, so never hibernated.
            snap("unbound-idle", Idle, false, true, 4),
        ];
        // 4 live, cap 1 → overflow 3, but zero eligible candidates.
        assert!(live_slot_evictions(&snaps, 1).is_empty());
    }

    #[test]
    fn live_slots_ignores_processless_and_terminal_rows() {
        use FleetSessionState::*;
        let snaps = vec![
            // External hooks-only row (no pid) — neither counts nor evicts.
            snap("external", Idle, true, false, 1),
            snap("hibernated", Hibernated, true, false, 2),
            snap("exited", Exited, true, false, 3),
            snap("live", Idle, true, true, 4),
        ];
        // Only one process-backed live session → within cap 1 → nothing.
        assert!(live_slot_evictions(&snaps, 1).is_empty());
    }

    // ---- the unattended unanswered-question sweep --------------------------

    #[test]
    fn only_a_machine_dispatched_run_is_ever_swept() {
        use personas_engine::unattended::{
            app_master_run_label, curator_run_label, overnight_run_label,
        };
        // Both dispatchers are in scope, each with its own cutoff.
        assert_eq!(
            unattended_awaiting_cutoff_ms(Some(&app_master_run_label("p-web-master"))),
            Some(app_master_awaiting_cutoff_ms()),
        );
        assert_eq!(
            unattended_awaiting_cutoff_ms(Some(&overnight_run_label("kp"))),
            Some(overnight_awaiting_cutoff_ms()),
        );
        assert_eq!(
            unattended_awaiting_cutoff_ms(Some(&curator_run_label("plan"))),
            Some(overnight_awaiting_cutoff_ms()),
        );
        // An operator's own run is untouchable at any age — including the two
        // human labels that merely READ like the machine tags.
        for human in [
            "app master notes",
            "overnight cleanup",
            "perfect round 9",
            "",
        ] {
            assert_eq!(unattended_awaiting_cutoff_ms(Some(human)), None, "{human}");
        }
        assert_eq!(unattended_awaiting_cutoff_ms(None), None);

        // …and "is there a cutoff at all" IS `is_unattended_run`, so the two
        // cannot drift into disagreeing about who may be swept.
        use personas_engine::unattended::is_unattended_run;
        let labels = [
            Some(app_master_run_label("p1")),
            Some(overnight_run_label("kp")),
            Some(curator_run_label("refill")),
            Some("app master notes".to_string()),
            Some("overnight cleanup".to_string()),
            Some(String::new()),
            None,
        ];
        for label in &labels {
            let l = label.as_deref();
            assert_eq!(
                unattended_awaiting_cutoff_ms(l).is_some(),
                is_unattended_run(l),
                "{l:?}"
            );
        }
    }

    #[test]
    fn an_app_master_park_is_swept_on_the_shorter_cutoff() {
        use personas_engine::unattended::{app_master_run_label, overnight_run_label};
        let am = unattended_awaiting_cutoff_ms(Some(&app_master_run_label("p1")))
            .expect("app-master runs are sweepable");
        let night = unattended_awaiting_cutoff_ms(Some(&overnight_run_label("kp")))
            .expect("overnight runs are sweepable");
        assert!(
            am < night,
            "a headless worker that asked a question is done sooner than a night is"
        );
        assert_eq!(
            am,
            personas_engine::unattended::APP_MASTER_AWAITING_SLOT_CUTOFF_SECS * 1000
        );

        // The observed session: parked `awaiting_input` for over an hour. It is
        // due on its own cutoff, exactly as an `overnight:` one is on its.
        let parked_ms = 65 * 60 * 1000;
        assert!(parked_ms >= am);
        assert!(parked_ms >= night);
        // …and at 20 minutes the App Master is already due where the night is
        // not, which is the whole point of splitting the two.
        let twenty_min = 20 * 60 * 1000;
        assert!(twenty_min >= am);
        assert!(twenty_min < night);
    }

    #[test]
    fn the_swept_reason_keeps_the_workers_own_blocked_line() {
        use crate::commands::fleet::classify::{worker_end_kind, WorkerEndKind};
        // Verbatim from the parked personas-web worker, 2026-09-07 08:08 UTC.
        let question = "Athena left this to you: turn complete but FLEET:BLOCKED — \
             backlog can't be drained by autopilot (no idea accept verb in the \
             dev-tools bridge); needs in-app triage";
        let reason = personas_engine::unattended::unanswered_finish_reason(Some(question));
        // The sweep reports what happened without claiming a completion…
        assert!(reason.starts_with(personas_engine::unattended::UNANSWERED_FINISH_PREFIX));
        assert!(!reason.contains("Task complete: "));
        // …and the worker's own last line survives into the durable row, which
        // is what the App Master's dispatch sweep reads back.
        assert!(reason.contains("FLEET:BLOCKED"));
        assert_eq!(worker_end_kind(Some(&reason)), WorkerEndKind::Blocked);
    }

    // ---- limit-reset ETA parsing ------------------------------------------

    use chrono::{Local, TimeZone, Timelike};

    /// Local wall-clock ms for "today at hh:mm" — the tests express intent in
    /// local time because that is exactly how the banner is interpreted.
    fn local_today_at(hour: u32, min: u32) -> i64 {
        let now = Local::now();
        Local
            .from_local_datetime(&now.date_naive().and_hms_opt(hour, min, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis()
    }

    /// A "now" that leaves room for both an earlier and a later time today.
    fn midday() -> i64 {
        local_today_at(12, 0)
    }

    fn hm_of(ms: i64) -> (u32, u32) {
        let dt = Local.timestamp_millis_opt(ms).single().unwrap();
        (dt.hour(), dt.minute())
    }

    #[test]
    fn parses_the_live_banner_text() {
        // Verbatim from the 2026-07-24 fleet incident.
        let screen = "You've hit your session limit · resets 7:50pm (Europe/Prague) \
                      /usage-credits to finish what you're working on";
        let at = parse_limit_reset(screen, midday()).expect("banner states a time");
        assert_eq!(hm_of(at), (19, 50));
        assert!(at > midday());
    }

    #[test]
    fn parses_meridiem_and_24h_forms() {
        for (text, expect) in [
            ("resets 7:50pm", (19, 50)),
            ("resets 7:50 pm", (19, 50)),
            ("resets 12:05am", (0, 5)),
            ("resets 12:05pm", (12, 5)),
            ("resets 19:50", (19, 50)),
            ("limit resets 23:00 (utc)", (23, 0)),
        ] {
            let at = parse_limit_reset(text, local_today_at(0, 1))
                .unwrap_or_else(|| panic!("should parse: {text}"));
            assert_eq!(hm_of(at), expect, "{text}");
        }
    }

    #[test]
    fn timezone_parenthetical_is_display_only() {
        // Both resolve to the SAME local instant — we never shift by the
        // stated zone, by design (the banner already shows the user's tz).
        let a = parse_limit_reset("resets 7:50pm (Europe/Prague)", midday()).unwrap();
        let b = parse_limit_reset("resets 7:50pm", midday()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn ambiguous_or_absent_times_yield_none() {
        // A bare sub-13 clock with no meridiem could be either half of the day.
        assert!(parse_limit_reset("resets 7:50", midday()).is_none());
        // Not a time at all.
        assert!(parse_limit_reset("resets soon", midday()).is_none());
        assert!(parse_limit_reset("resets", midday()).is_none());
        // No anchor word — never scrape an unrelated clock off the screen.
        assert!(parse_limit_reset("build finished at 19:50", midday()).is_none());
        // Impossible clocks.
        assert!(parse_limit_reset("resets 19:50pm", midday()).is_none());
        assert!(parse_limit_reset("resets 25:00", midday()).is_none());
        assert!(parse_limit_reset("resets 12:99", midday()).is_none());
    }

    #[test]
    fn a_time_already_past_today_rolls_to_tomorrow() {
        // "now" is 23:00; a stated 07:50 must mean the next morning.
        let now = local_today_at(23, 0);
        let at = parse_limit_reset("resets 7:50am", now).expect("parses");
        assert!(at > now, "reset must be in the future");
        assert!(at - now < 24 * 60 * 60 * 1000);
        assert_eq!(hm_of(at), (7, 50));
    }

    // ---------------------------------------------------------------
    // The queue's expiry reaper
    // ---------------------------------------------------------------

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    /// One `queued_in_order` row: `(id, rank, queued_at_ms, not_before_ms)`.
    fn waiting(
        id: &str,
        queued_at: i64,
        not_before: Option<i64>,
    ) -> (String, u32, i64, Option<i64>) {
        (id.into(), 1, queued_at, not_before)
    }

    #[test]
    fn only_a_row_past_the_expiry_bound_is_reaped() {
        let now = 10 * DAY_MS;
        let rows = vec![
            waiting("old", now - DAY_MS - 1, None),
            waiting("exactly-at-the-bound", now - DAY_MS, None),
            waiting("young", now - DAY_MS + 1, None),
        ];
        let picked: Vec<String> = super::expired_queued(&rows, now, DAY_MS)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(picked, vec!["old", "exactly-at-the-bound"]);
    }

    #[test]
    fn the_reaper_reports_how_long_the_row_actually_waited() {
        let now = 10 * DAY_MS;
        let rows = vec![waiting("old", now - 3 * DAY_MS, None)];
        assert_eq!(
            super::expired_queued(&rows, now, DAY_MS),
            vec![("old".to_string(), 3 * DAY_MS)]
        );
    }

    #[test]
    fn an_undated_row_and_a_still_gated_row_are_never_expired() {
        let now = 10 * DAY_MS;
        let rows = vec![
            // No `queued_at_ms` on the row: the snapshot spells that `0`,
            // which must not read as "waiting since the epoch".
            waiting("undated", 0, None),
            // Scheduled for tomorrow: waiting on its own gate, not on a slot.
            waiting("gated", now - 5 * DAY_MS, Some(now + DAY_MS)),
            // A gate that has already come due does not protect it.
            waiting("gate-passed", now - 5 * DAY_MS, Some(now - 1)),
        ];
        let picked: Vec<String> = super::expired_queued(&rows, now, DAY_MS)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(picked, vec!["gate-passed"]);
    }

    #[test]
    fn expiry_always_sits_far_above_aging() {
        // The two clocks measure the same quantity (how long a row has
        // waited) and must never be confusable: aging wins a row the right
        // to block backfill, expiry ends its wait. Measured, not asserted
        // from the prose: the DEFAULT expiry is 48x the aging window, and
        // even the shortest an operator may configure is 2x it.
        use crate::db::settings_keys as k;
        let aging = crate::commands::fleet::budgets::AGING_MAX_WAIT_MS;
        assert_eq!(aging, 30 * 60 * 1000);
        assert!(
            i64::from(k::FLEET_QUEUED_EXPIRY_MS_DEFAULT) >= aging * 24,
            "the default expiry must be nowhere near the aging window"
        );
        assert!(
            i64::from(k::FLEET_QUEUED_EXPIRY_MS_MIN) >= aging * 2,
            "the SHORTEST expiry anyone can configure still outlasts the aging window"
        );
        const _: () = assert!(k::FLEET_QUEUED_EXPIRY_MS_DEFAULT > k::FLEET_QUEUED_EXPIRY_MS_MIN);
        const _: () = assert!(k::FLEET_QUEUED_EXPIRY_MS_MAX > k::FLEET_QUEUED_EXPIRY_MS_DEFAULT);
    }
}
