//! Backend boot sequence.
//!
//! This module is the `.setup(...)` closure that used to live inline in
//! `lib.rs` — roughly 1,200 lines of it. It was moved out whole (Rust refactor
//! W1) and then split into named phase functions, one per comment-delimited
//! phase the closure already carried. Nothing was reordered: `setup` below
//! calls the phases in exactly the sequence the closure ran them, and every
//! `StartupTimer` checkpoint fires at the same point it always did.
//!
//! **Boot order is an invariant.** A reorder here is a startup bug that no test
//! catches — it shows up as a machine behaving differently, weeks later. Add a
//! phase where it belongs in the sequence, never "at the end because that
//! compiles". The `tests` module at the foot of this file now catches the part
//! of that a source assertion can: which subsystem starts must follow
//! `app.manage(state_arc)`.
//!
//! ## Which `app.state::<Arc<AppState>>()` reads are safe, and why (2026-09-09)
//!
//! `grep -rn '[.]state::<' src-tauri/src/engine` returns eight bare reads. All
//! eight were audited against this sequence and **none is reachable before
//! `manage`** — do not "fix" them by reflex, and do not re-file them:
//!
//! - `background/lifecycle.rs:356,386` (subscription assembly) — every caller
//!   of `start_loops` runs after `manage`: `finalize::spawn_scheduler_autostart`
//!   (after a 2 s sleep), the `start_scheduler` command, the tray handler.
//! - `smee_relay.rs:518` — sole caller is `lifecycle.rs`, inside `start_loops`.
//! - `management_api.rs:4119` and `app_master_probation.rs:719,844` — the
//!   management router is merged only in the `Some(registry)` branch of
//!   `lifecycle.rs`, which exists only once a `try_state` poll has resolved
//!   `AppState`. No resolve, no route, so no handler to panic in.
//! - `build_session/runner.rs:505` and `build_session/oneshot.rs:94` — reachable
//!   only through `BuildSessionManager::start_session`, and the manager is a
//!   field *on* `AppState`; you cannot call it without already holding one.
//!
//! The reads that were genuinely exposed are the ones behind routers this file
//! registers **before** `manage` — `dev_tools_http` and the Athena `mcp`
//! handlers — and those now use `try_state` and degrade. That asymmetry is the
//! whole lesson: the danger is not the accessor, it is being mounted early.

mod data;
mod deep_link;
mod finalize;
mod migrations;
mod paths;
mod recovery;
mod seeds;
mod services;
mod test_bridge;
#[cfg(feature = "ml")]
mod vector_kb;
mod workers;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tauri::Manager;

use crate::process_registry::ActiveProcessRegistry;
use crate::{
    commands, engine, freeze_monitor, logging, startup_timing, test_automation, webbuild, AppState,
};

#[cfg(feature = "desktop")]
use crate::tray;

/// The Tauri `setup` hook. Wired as `.setup(boot::setup)` in `lib.rs`.
pub fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    // Always manage PendingResponses so __test_respond command doesn't panic
    let pending_default: test_automation::PendingResponses =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    app.manage(pending_default);

    let mut st = startup_timing::StartupTimer::new();

    let app_data_dir = paths::resolve_app_data_dir(app)?;

    paths::install_file_logging(&app_data_dir, &mut st);

    let (pool, user_db_pool, cdc_receiver, journal_receiver) =
        data::open_databases(&app_data_dir, &mut st)?;

    seeds::seed_builtin_data(&pool, &mut st)?;

    migrations::encrypt_legacy_secrets(&pool, &mut st);

    migrations::migrate_app_master_mandates(&pool);

    services::init_connector_registry(&pool, &mut st);

    // Install panic crash hook that writes to crash_logs/ before aborting
    logging::install_crash_hook(&app_data_dir);

    // File logging is installed near the top of setup now, before
    // `db_init` — see the note there. The crash hook stays here because
    // it writes its own file and does not depend on the tracing layer.

    let log_dir = app_data_dir.join("logs");

    recovery::recover_interrupted_work(&app_data_dir, &pool, &user_db_pool, &mut st);

    let scheduler = Arc::new(engine::background::SchedulerState::new());
    let engine = Arc::new(engine::ExecutionEngine::new(
        log_dir,
        scheduler.clone(),
        Some(Arc::new(pool.clone())),
    ));

    // The durable-queue re-admission is spawned further down, after the
    // engine handles are in Tauri's state map: a re-admitted execution reads
    // `AmbientContextHandle` through `app.state()` on the desktop path, and
    // spawning it here (before `manage`) made every restart with work in
    // flight panic that work with "state() called before manage()" and mark
    // it failed (measured 2026-09-08: two App Master wakes lost per restart).

    let auth = Arc::new(tokio::sync::RwLock::new(
        commands::infrastructure::auth::AuthStateInner::default(),
    ));

    let cloud_client_opt = services::restore_cloud_client(&mut st);

    let gitlab_client_opt = services::restore_gitlab_client(&mut st);

    services::init_browser_bridge_pairing_token(&pool);

    services::ensure_operator_api_key(&pool, &app_data_dir);

    services::start_local_http(app, &mut st);

    #[cfg(feature = "p2p")]
    let network_service = services::init_p2p_network_service(&pool);

    st.checkpoint("p2p_network_service");

    // Initialize vector knowledge base infrastructure
    #[cfg(feature = "ml")]
    let embedding_manager = Arc::new(engine::embedder::EmbeddingManager::new(
        app_data_dir.join("models").join("onnx"),
    ));
    #[cfg(feature = "ml")]
    let vector_store = Arc::new(engine::vector_store::SqliteVectorStore::new(
        user_db_pool.clone(),
    ));
    #[cfg(feature = "ml")]
    st.checkpoint("vector_kb_init");

    #[cfg(feature = "ml")]
    vector_kb::init_task_recall_runtime(&pool, &user_db_pool, &embedding_manager, &mut st);

    #[cfg(feature = "ml")]
    vector_kb::reconcile_orphaned_kb(&pool, &user_db_pool, &vector_store, &mut st);

    let smee_notifier = engine::smee_relay::SmeeRelayNotifier::new();

    let state_arc = Arc::new(AppState {
        db: pool.clone(),
        user_db: user_db_pool.clone(),
        engine: engine.clone(),
        scheduler: scheduler.clone(),
        process_registry: Arc::new(ActiveProcessRegistry::new()),
        auth: auth.clone(),
        refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        cloud_client: Arc::new(tokio::sync::Mutex::new(cloud_client_opt)),
        cloud_connecting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        cloud_exec_ids: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        gitlab_client: Arc::new(tokio::sync::Mutex::new(gitlab_client_opt)),
        gitlab_config_cache: Arc::new(tokio::sync::Mutex::new(None)),
        rate_limiter: Arc::new(engine::rate_limiter::RateLimiter::new()),
        session_key: Arc::new(engine::crypto::SessionKeyPair::generate()?),
        tier_config: Arc::new(Mutex::new(engine::tier::TierConfig::default())),
        tier_usage_cache: Arc::new(Mutex::new(None)),
        system_metrics: Mutex::new(
            commands::infrastructure::system_metrics::SystemMetricsSampler::new(),
        ),
        #[cfg(feature = "desktop")]
        desktop_approvals: Arc::new(engine::desktop_security::DesktopApprovalStore::new()),
        #[cfg(feature = "desktop")]
        desktop_runtime: Arc::new(engine::desktop_runtime::DesktopRuntime::new()),
        #[cfg(feature = "desktop")]
        ambient_context: engine::ambient_context::create_ambient_context(),
        #[cfg(feature = "desktop")]
        context_rule_engine: engine::context_rules::create_context_rule_engine(),
        auth_detect_cache: Arc::new(tokio::sync::Mutex::new(None)),
        #[cfg(feature = "p2p")]
        network: network_service.clone(),
        #[cfg(feature = "ml")]
        embedding_manager: Some(embedding_manager),
        #[cfg(feature = "ml")]
        vector_store: Some(vector_store),
        #[cfg(feature = "ml")]
        kb_ingest_jobs: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        cloud_webhook_relay_state: Arc::new(tokio::sync::Mutex::new(
            engine::cloud_webhook_relay::CloudWebhookRelayState::load_from_db(&pool),
        )),
        shared_event_relay_state: Arc::new(tokio::sync::Mutex::new(
            engine::shared_event_relay::SharedEventRelayState::new(),
        )),
        build_session_manager: Arc::new(engine::build_session::BuildSessionManager::new()),
        composite_state: engine::composite::CompositeState::new(),
        session_pool: Arc::new(engine::session_pool::SessionPool::new()),
        binary_probe_cache: Arc::new(commands::infrastructure::system::BinaryProbeCache::new(
            std::time::Duration::from_secs(60),
        )),
        smee_relay_notifier: smee_notifier,
        #[cfg(feature = "desktop")]
        clipboard_watcher_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        project_tracking: Arc::new(engine::project_tracking::ProjectTracker::new()),
        leadership: Arc::new(engine::leadership::EngineLeadership::new(
            app_data_dir.clone(),
        )),
        webbuild_servers: Arc::new(webbuild::DevServerRegistry::new(pool.clone())),
        // Cap local voice sidecars at one process per engine so chunked
        // TTS / TTS-while-STT can't stack unbounded piper/whisper procs
        // (combined-scan 2026-06-25 #3). Separate semaphores: one piper
        // and one whisper may still run concurrently.
        companion_tts_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        companion_stt_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
    });
    // Phase 1: spawn the project_tracking scheduler. The master
    // enable flag inside the tracker starts at false; the
    // scheduler ticks every hour but short-circuits each tick
    // when the flag is off. Phase 5 wires the master toggle
    // command that flips the flag.
    state_arc
        .project_tracking
        .start(state_arc.user_db.clone(), app.handle().clone());
    // Phase 3: initialize the push handle so the local_http
    // /project-tracking/cli-event route can resolve projects,
    // insert events, and fire out-of-cadence consolidator runs.
    engine::project_tracking::push::init(state_arc.user_db.clone(), app.handle().clone());
    app.manage(state_arc.clone());

    // Server control: re-adopt the dev servers that outlived the last session
    // (`dev_server_runs`), then the 3 s supervisor that keeps the Server
    // control view current. Stopped by the exit hook through the registry's
    // shutdown token; the servers themselves are left running on purpose.
    webbuild::server_control::start_supervisor(
        app.handle().clone(),
        pool.clone(),
        state_arc.webbuild_servers.clone(),
    );

    // Engine-owned handles get their own slots in Tauri's state map, in
    // addition to living on `AppState`. The engine reaches them through
    // these rather than through `AppState`, which is what let it stop
    // depending on the whole application struct (and transitively on
    // `commands`, `cloud` and `gitlab`). Same objects, same `Arc`s — the
    // only thing that changes is which type the engine asks for.
    app.manage(state_arc.engine.clone());
    app.manage(state_arc.scheduler.clone());
    app.manage(state_arc.session_pool.clone());
    app.manage(state_arc.ambient_context.clone());

    // Only now may persisted `queued` / mid-run executions be re-admitted:
    // `start_execution` reaches the handles managed just above through
    // `app.state()`, so this must follow every `manage` the engine reads.
    workers::spawn_requeue_persisted(app, &engine, &pool);

    // Persona chat replies owed across the restart. The hook that writes a
    // turn's reply lives in the process that started the turn, so a reply
    // whose run finished after (or just before) the last exit would be lost:
    // write those now, and re-arm the hook for the runs re-admitted just
    // above. `recovery` already classified the mid-run rows, so a run that
    // will not resume is `incomplete` and owed nothing. Needs the managed
    // engine (the hook waits on its completion signal), hence here.
    commands::core::chat_turn::spawn_reconcile_after_restart(&state_arc);

    // Build sessions a dead process left in flight: resume a kp hire's
    // one-shot build once, fail the rest with `interrupted_by_restart`, and
    // leave alone any session a live instance still holds a claim on. Needs
    // the managed AppState (the resumed runner reads it), hence here.
    workers::spawn_build_session_recovery(app, &state_arc);

    // Athena's proactive scheduler — the 5-min autonomy loop (fleet
    // reassess passes, execution review, message triage, stale-approval
    // GC). Started here, alongside the other always-on loops, because
    // it previously hung off `companion_init`, which the frontend calls
    // from a lazily-mounted footer icon: a chunk that never mounted (or
    // failed to) silently meant no autonomy at all, with no retry.
    // Idempotent (`OnceLock`) and still no-ops per tick while
    // autonomous mode is off, so this starts a loop, not autonomy.
    // Must follow `app.manage(state_arc)` — the tick reads
    // `Arc<AppState>` back out of Tauri's state map.
    commands::companion::start_proactive_scheduler(&state_arc, app.handle());

    workers::register_host_hooks();

    workers::start_engine_leadership(&state_arc);

    #[cfg(feature = "desktop")]
    workers::restore_cli_session_gate(&state_arc);

    #[cfg(feature = "desktop")]
    workers::restore_trace_redaction(&state_arc);

    workers::spawn_fix_loop_worker(app);

    workers::init_radio(app, &app_data_dir);

    workers::spawn_cdc_drain(app, cdc_receiver, &pool, &mut st);

    workers::spawn_journal_and_maintenance(&pool, &user_db_pool, journal_receiver);

    workers::spawn_persona_jobs_worker(app, &pool, &state_arc, &mut st);

    workers::spawn_cloud_sync(app, &state_arc, &mut st);

    workers::spawn_cloud_remote_commands(app, &state_arc, &mut st);

    workers::spawn_alert_evaluator(app, &state_arc, &mut st);

    workers::spawn_curation_scheduler(&pool, &state_arc, &mut st);

    workers::spawn_workspace_gc(&state_arc, &mut st);

    workers::spawn_webhook_notifier(app, &pool, &mut st);

    workers::spawn_discord_poller(app, &pool, &state_arc, &mut st);

    workers::spawn_slack_poller(app, &pool, &state_arc, &mut st);

    workers::spawn_team_slack_relay(app, &pool, &mut st);

    test_bridge::start_test_automation_server(app);

    // Load desktop connector approvals from database
    #[cfg(feature = "desktop")]
    if let Err(e) = state_arc.desktop_approvals.load_from_db(&state_arc.db) {
        tracing::warn!("Failed to load desktop connector approvals: {}", e);
    }

    // System tray
    #[cfg(feature = "desktop")]
    if let Err(e) = tray::setup_tray(app.handle()) {
        tracing::warn!("Failed to set up system tray: {}", e);
        // A tray-only launch must never leave the user with no way back in.
        if crate::eco::PROFILE.tray_only {
            tray::show_main(app.handle());
        }
    }

    deep_link::register_deep_link_handler(app);

    // Browser > Webview host (spark browser-control WP2): registers the embedded
    // webview backend with the bridge and hangs the main-window follow listener.
    // Creates no window; non-fatal. Must run after `app.manage(state_arc)`.
    crate::browser_bridge::webview::init(app.handle());

    st.checkpoint("app_state_and_handlers");

    finalize::log_startup_report(st, &app_data_dir);

    // Lightweight freeze/OOM monitor — uses Windows API, no external process spawn
    freeze_monitor::start(app.handle().clone(), app_data_dir.join("logs"));

    // Auto-start scheduler / session restore. `restore_handle` and
    // `restore_state` are shared by the p2p autostart and the auth-restore
    // phases below; the other startup_* clones moved into
    // `finalize::spawn_scheduler_autostart`, which is their only consumer.
    let restore_handle = app.handle().clone();
    let restore_state = state_arc.clone();
    finalize::bootstrap_system_api_key(&state_arc);

    finalize::spawn_scheduler_autostart(app, &state_arc, scheduler, pool, engine);

    #[cfg(feature = "p2p")]
    finalize::spawn_p2p_autostart(&state_arc, &restore_handle, network_service);

    finalize::spawn_auth_session_restore(restore_handle, restore_state);

    Ok(())
}

#[cfg(test)]
mod tests {
    //! The header of this module says boot order is an invariant and that "a
    //! reorder here is a startup bug that no test catches". These tests are
    //! the part of it a test CAN catch.
    //!
    //! They read `setup`'s source rather than running it: driving `setup`
    //! needs a real `tauri::App`, and this crate does not enable Tauri's
    //! `test` feature, so no `AppHandle` — with or without managed state —
    //! can be built in a unit test. Same shape as the source guards in
    //! `commands/core/use_cases.rs`, `commands/fleet/hooks.rs` and
    //! `commands/fleet/stale.rs`.

    /// `setup`'s body, with this test module cut off — otherwise the marker
    /// strings below would match their own literals here and a deleted call
    /// would still "pass".
    fn setup_src() -> &'static str {
        let full = include_str!("mod.rs");
        let cut = full
            .find("#[cfg(test)]")
            .expect("this test module is part of the file");
        &full[..cut]
    }

    /// Byte offset of a call in `setup`, or a failure naming what vanished.
    fn at(needle: &str) -> usize {
        setup_src().find(needle).unwrap_or_else(|| {
            panic!(
                "`{needle}` is gone from boot::setup — if it was renamed, rename it here too; \
                 this test is the only thing holding its position in the boot order"
            )
        })
    }

    const MANAGE: &str = "app.manage(state_arc.clone());";

    /// The invariant behind every `app.state::<Arc<AppState>>()` in the
    /// engine: each of these subsystems reads `Arc<AppState>` back out of
    /// Tauri's state map, so starting one before `manage` publishes it makes
    /// that read panic `state() called before manage()`.
    ///
    /// This is not hypothetical. The comment at the top of `setup` records
    /// that spawning the durable-queue re-admission before `manage` made
    /// every restart with work in flight fail that work — two App Master
    /// wakes lost per restart, measured 2026-09-08.
    #[test]
    fn subsystems_that_read_app_state_start_after_manage() {
        let manage = at(MANAGE);
        for start in [
            "workers::spawn_requeue_persisted(",
            "commands::companion::start_proactive_scheduler(",
            "test_bridge::start_test_automation_server(",
            "finalize::spawn_scheduler_autostart(",
        ] {
            assert!(
                at(start) > manage,
                "`{start}` reads Arc<AppState> out of Tauri's state map, but it now runs \
                 BEFORE `{MANAGE}` — every such read panics `state() called before manage()`"
            );
        }
    }

    /// `start_local_http` binds the port and begins accepting *before*
    /// `manage`, which is why the routers it registers may not read
    /// `Arc<AppState>` with the panicking accessor: a request can genuinely
    /// land in the gap. If the bind ever moves after `manage`, the window
    /// closes and this test steps aside rather than failing an improvement.
    #[test]
    fn routers_bound_before_manage_tolerate_absent_app_state() {
        if at("services::start_local_http(") > at(MANAGE) {
            return; // window closed — the guards below are now belt-and-braces
        }
        for (module, src) in [
            (
                "commands/infrastructure/dev_tools_http.rs",
                include_str!("../commands/infrastructure/dev_tools_http.rs"),
            ),
            (
                "companion/orchestration/mcp/handlers.rs",
                include_str!("../companion/orchestration/mcp/handlers.rs"),
            ),
        ] {
            let offenders: Vec<_> = src
                .lines()
                .enumerate()
                .filter(|(_, l)| l.contains(".state::<") && !l.contains(".try_state::<"))
                .filter(|(_, l)| !l.trim_start().starts_with("//"))
                .map(|(i, l)| format!("  line {}: {}", i + 1, l.trim()))
                .collect();
            assert!(
                offenders.is_empty(),
                "{module} is served by a router registered before `{MANAGE}`, so it must read \
                 AppState with `try_state` and degrade:\n{}",
                offenders.join("\n")
            );
        }
    }
}
