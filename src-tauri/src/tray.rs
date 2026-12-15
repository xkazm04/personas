use std::sync::Arc;
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager};

use crate::db::repos::execution::executions as exec_repo;
use crate::engine::background;
use crate::AppState;

/// Set up the system tray. Called once from `lib.rs` setup.
pub fn setup_tray(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let menu = build_tray_menu(app)?;

    let mut builder = TrayIconBuilder::with_id("main");
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder
        .tooltip("Personas Desktop")
        .menu(&menu)
        .on_menu_event(|app, event| {
            handle_menu_event(app, event.id().as_ref());
        })
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click {
                button: tauri::tray::MouseButton::Left,
                button_state: tauri::tray::MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}

/// Rebuild the tray menu to reflect current state. Safe to call from any thread.
pub fn refresh_tray(app: &AppHandle) {
    if let Ok(menu) = build_tray_menu(app) {
        if let Some(tray) = app.tray_by_id("main") {
            let _ = tray.set_menu(Some(menu));
        }
    }
}

// ---------------------------------------------------------------------------
// Menu building
// ---------------------------------------------------------------------------

fn build_tray_menu(
    app: &AppHandle,
) -> Result<tauri::menu::Menu<tauri::Wry>, Box<dyn std::error::Error>> {
    let state: &Arc<AppState> = &app.state::<Arc<AppState>>();
    let scheduler_running = state.scheduler.is_running();

    let status_label = if scheduler_running {
        "Scheduler: Active"
    } else {
        "Scheduler: Paused"
    };

    let toggle_label = if scheduler_running {
        "Pause Scheduler"
    } else {
        "Resume Scheduler"
    };

    // Recent executions
    let recent_labels = recent_execution_labels(state, 3);

    let mut builder = MenuBuilder::new(app);

    // Clipboard watcher status
    let watcher_active = state
        .clipboard_watcher_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let watcher_status = if watcher_active {
        "Clipboard Watcher: Active"
    } else {
        "Clipboard Watcher: Paused"
    };
    let watcher_toggle = if watcher_active {
        "Pause Clipboard Watcher"
    } else {
        "Resume Clipboard Watcher"
    };

    builder = builder
        .item(&MenuItemBuilder::with_id("show_hide", "Show / Hide Window").build(app)?)
        .separator()
        .item(
            &MenuItemBuilder::with_id("scheduler_status", status_label)
                .enabled(false)
                .build(app)?,
        )
        .item(&MenuItemBuilder::with_id("toggle_scheduler", toggle_label).build(app)?)
        .separator()
        .item(
            &MenuItemBuilder::with_id("watcher_status", watcher_status)
                .enabled(false)
                .build(app)?,
        )
        .item(&MenuItemBuilder::with_id("toggle_watcher", watcher_toggle).build(app)?)
        .separator();

    if recent_labels.is_empty() {
        builder = builder.item(
            &MenuItemBuilder::with_id("no_recent", "No recent executions")
                .enabled(false)
                .build(app)?,
        );
    } else {
        for (i, label) in recent_labels.iter().enumerate() {
            builder = builder.item(
                &MenuItemBuilder::with_id(format!("recent_{i}"), label.as_str())
                    .enabled(false)
                    .build(app)?,
            );
        }
    }

    builder = builder
        .separator()
        .item(&MenuItemBuilder::with_id("quit", "Quit Personas").build(app)?);

    Ok(builder.build()?)
}

// ---------------------------------------------------------------------------
// Menu event handler
// ---------------------------------------------------------------------------

/// WebView2 construction must happen outside the synchronous window callback.
/// Serialize double clicks and recheck after waiting for the first creation.
pub(crate) fn show_main(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            open_main(&app);
        })) {
            tracing::error!(reason = %crate::utils::extract_panic_message(panic), "Opening main window panicked");
        }
    });
}

fn open_main(app: &AppHandle) {
    static OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    let win = match app.get_webview_window("main") {
        Some(win) => win,
        None if crate::eco::PROFILE.tray_only => {
            let Some(config) = app.config().app.windows.iter().find(|c| c.label == "main") else {
                tracing::error!("Missing main window configuration");
                return;
            };
            match tauri::WebviewWindowBuilder::from_config(app, config)
                .and_then(|builder| builder.build())
            {
                Ok(win) => {
                    crate::browser_bridge::webview::follow_main(app);
                    win
                }
                Err(error) => {
                    tracing::error!(%error, "Cannot open the main window from the tray");
                    return;
                }
            }
        }
        None => return,
    };
    let _ = win.show();
    let _ = win.unminimize();
    let _ = win.set_focus();
}

fn handle_menu_event(app: &AppHandle, id: &str) {
    match id {
        "show_hide" => {
            if let Some(win) = app
                .get_webview_window("main")
                .filter(|w| w.is_visible().unwrap_or(false))
            {
                let _ = win.hide();
            } else {
                show_main(app);
            }
        }
        "toggle_scheduler" => {
            let state: &Arc<AppState> = &app.state::<Arc<AppState>>();
            if state.scheduler.is_running() {
                background::stop_loops(&state.scheduler);
            } else {
                background::start_loops(
                    state.scheduler.clone(),
                    app.clone(),
                    state.db.clone(),
                    state.engine.clone(),
                    state.rate_limiter.clone(),
                    state.tier_config.clone(),
                    state.cloud_client.clone(),
                    state.cloud_webhook_relay_state.clone(),
                    state.shared_event_relay_state.clone(),
                    #[cfg(feature = "desktop")]
                    state.ambient_context.clone(),
                    #[cfg(feature = "desktop")]
                    state.context_rule_engine.clone(),
                    state.composite_state.clone(),
                    state.smee_relay_notifier.clone(),
                );
            }
            refresh_tray(app);
        }
        "toggle_watcher" => {
            let state: &Arc<AppState> = &app.state::<Arc<AppState>>();
            let current = state
                .clipboard_watcher_enabled
                .load(std::sync::atomic::Ordering::Relaxed);
            state
                .clipboard_watcher_enabled
                .store(!current, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                enabled = !current,
                "Clipboard watcher toggled from system tray"
            );
            refresh_tray(app);
        }
        "quit" => {
            app.exit(0);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn recent_execution_labels(state: &AppState, limit: usize) -> Vec<String> {
    let execs = match exec_repo::get_recent(&state.db, Some(limit as i64)) {
        Ok(e) => e,
        Err(_) => return vec![],
    };

    // Look up persona names
    let personas = crate::db::repos::core::personas::get_all_lean(&state.db).unwrap_or_default();
    let name_for = |pid: &str| -> &str {
        personas
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.name.as_str())
            .unwrap_or("Unknown")
    };

    execs
        .iter()
        .map(|e| {
            let icon = match e.state() {
                crate::engine::types::ExecutionState::Completed => "OK",
                crate::engine::types::ExecutionState::Failed => "FAIL",
                crate::engine::types::ExecutionState::Running => "RUN",
                crate::engine::types::ExecutionState::Cancelled => "STOP",
                crate::engine::types::ExecutionState::Queued => "WAIT",
                crate::engine::types::ExecutionState::Incomplete => "WARN",
            };
            let short_ts = if e.created_at.len() >= 16 {
                &e.created_at[..16]
            } else {
                &e.created_at
            };
            format!("[{}] {} - {}", icon, name_for(&e.persona_id), short_ts)
        })
        .collect()
}
