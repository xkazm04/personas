use std::sync::Arc;

use chrono::DateTime;
use tauri::State;

// AppHandle kept on commands for forward-compatibility but no longer used
// for manual event-bus emits — CDC handles those automatically.
#[allow(unused_imports)]
use tauri::AppHandle;

use crate::db::models::{
    CreateEventSubscriptionInput, CreatePersonaEventInput, CreateTriggerInput, EventFilterInput,
    PaginatedEvents, PersonaEvent, PersonaEventStatus, PersonaEventSubscription,
    UpdateEventSubscriptionInput,
};
use crate::db::repos::communication::events as repo;
// NOTE: emit_event_bus calls removed — CDC update_hook auto-emits on persona_events INSERT/UPDATE
use crate::engine::rate_limiter::EVENT_SOURCE_WINDOW;
use crate::error::AppError;
use crate::ipc_auth::require_auth_sync;
use crate::AppState;

#[tauri::command]
pub fn list_events(
    state: State<'_, Arc<AppState>>,
    limit: Option<i64>,
    project_id: Option<String>,
) -> Result<Vec<PersonaEvent>, AppError> {
    require_auth_sync(&state)?;
    repo::get_recent(&state.db, limit, project_id.as_deref())
}

#[tauri::command]
pub fn list_events_in_range(
    state: State<'_, Arc<AppState>>,
    since: String,
    until: String,
    limit: Option<i64>,
) -> Result<PaginatedEvents, AppError> {
    require_auth_sync(&state)?;
    DateTime::parse_from_rfc3339(&since)
        .map_err(|e| AppError::Validation(format!("'since' is not a valid RFC3339 date: {e}")))?;
    DateTime::parse_from_rfc3339(&until)
        .map_err(|e| AppError::Validation(format!("'until' is not a valid RFC3339 date: {e}")))?;
    let (events, has_more) = repo::get_in_range(&state.db, &since, &until, limit)?;
    Ok(PaginatedEvents { events, has_more })
}

#[tauri::command]
pub fn search_events(
    state: State<'_, Arc<AppState>>,
    filter: EventFilterInput,
) -> Result<PaginatedEvents, AppError> {
    require_auth_sync(&state)?;
    let (events, has_more) = repo::search(&state.db, &filter)?;
    Ok(PaginatedEvents { events, has_more })
}

/// List the known event-type vocabulary: the curated builtin seed merged with
/// every distinct type actually observed in `persona_events`. Feeds the events
/// UI type filter and trigger/listener creation so discovery isn't limited to
/// the handful of types in the currently-loaded rows.
#[tauri::command]
pub fn list_known_event_types(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<crate::engine::event_vocabulary::EventVocabularyEntry>, AppError> {
    require_auth_sync(&state)?;
    crate::engine::event_vocabulary::list_vocabulary(&state.db)
}

/// Aggregated no-subscriber ("skipped") signal for the events page. A high
/// skipped rate for a type means events are firing that nothing listens to —
/// a dead or misrouted trigger contract. `sinceDays` bounds the window
/// (defaults to 7).
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct EventSkippedStats {
    /// Total events in the window (all statuses).
    pub total: i64,
    /// How many were skipped (no subscriber matched).
    pub skipped: i64,
    /// Per-type breakdown, only types with ≥1 skip, most-skipped first.
    pub by_event_type: Vec<repo::SkippedRateRow>,
}

#[tauri::command]
pub fn get_event_skipped_stats(
    state: State<'_, Arc<AppState>>,
    since_days: Option<i64>,
) -> Result<EventSkippedStats, AppError> {
    require_auth_sync(&state)?;
    let since_days = since_days.unwrap_or(7);
    let (total, skipped) = repo::skipped_totals(&state.db, since_days)?;
    let by_event_type = repo::skipped_rate_by_type(&state.db, since_days)?;
    Ok(EventSkippedStats {
        total,
        skipped,
        by_event_type,
    })
}

#[tauri::command]
pub fn list_subscriptions(
    state: State<'_, Arc<AppState>>,
    persona_id: String,
) -> Result<Vec<PersonaEventSubscription>, AppError> {
    require_auth_sync(&state)?;
    repo::get_subscriptions_by_persona(&state.db, &persona_id)
}

#[tauri::command]
pub fn list_all_subscriptions(
    state: State<'_, Arc<AppState>>,
    limit: Option<i64>,
) -> Result<Vec<PersonaEventSubscription>, AppError> {
    require_auth_sync(&state)?;
    repo::get_all_subscriptions(&state.db, limit)
}

#[tauri::command]
pub fn create_subscription(
    state: State<'_, Arc<AppState>>,
    input: CreateEventSubscriptionInput,
) -> Result<PersonaEventSubscription, AppError> {
    require_auth_sync(&state)?;

    let config = serde_json::json!({
        "listen_event_type": input.event_type,
        "source_filter": input.source_filter,
    });

    let trigger_input = CreateTriggerInput {
        persona_id: input.persona_id.clone(),
        trigger_type: "event_listener".into(),
        config: Some(serde_json::to_string(&config)?),
        enabled: input.enabled,
        use_case_id: input.use_case_id.clone(),
    };

    repo::create_subscription_with_trigger(&state.db, input, trigger_input)
}

#[tauri::command]
pub fn update_subscription(
    state: State<'_, Arc<AppState>>,
    id: String,
    input: UpdateEventSubscriptionInput,
) -> Result<PersonaEventSubscription, AppError> {
    require_auth_sync(&state)?;
    repo::update_subscription(&state.db, &id, input)
}

#[tauri::command]
pub fn delete_subscription(state: State<'_, Arc<AppState>>, id: String) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    repo::delete_subscription(&state.db, &id)
}

#[tauri::command]
pub fn test_event_flow(
    _app: AppHandle,
    state: State<'_, Arc<AppState>>,
    event_type: String,
    payload: Option<String>,
    source_id: Option<String>,
) -> Result<PersonaEvent, AppError> {
    require_auth_sync(&state)?;
    let event_source_max = state
        .tier_config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .event_source_max;
    if let Err(retry_after) =
        state
            .rate_limiter
            .check("event:test", event_source_max, EVENT_SOURCE_WINDOW)
    {
        return Err(AppError::RateLimited(format!(
            "Test event flow exceeded {} events/minute. Retry after {}s",
            event_source_max, retry_after
        )));
    }

    let event = repo::publish(&state.db, test_event_input(event_type, payload, source_id))?;
    // CDC auto-emits on persona_events INSERT
    Ok(event)
}

/// The event a Test-tab fire publishes. `source_id` is the persona the tab
/// names as the publisher, so a listener with a source filter can be reached;
/// `source_type` stays "test" so the fire is never mistaken for a real emission.
/// An empty id (no persona chosen) is no source at all.
fn test_event_input(
    event_type: String,
    payload: Option<String>,
    source_id: Option<String>,
) -> CreatePersonaEventInput {
    CreatePersonaEventInput {
        event_type,
        source_type: "test".into(),
        project_id: None,
        source_id: source_id.filter(|s| !s.trim().is_empty()),
        target_persona_id: None,
        payload,
        use_case_id: None,
    }
}

// -- Dead Letter Queue commands --------------------------------------------------

#[tauri::command]
pub fn list_dead_letter_events(
    state: State<'_, Arc<AppState>>,
    limit: Option<i64>,
) -> Result<Vec<PersonaEvent>, AppError> {
    require_auth_sync(&state)?;
    repo::get_dead_letter_events(&state.db, limit)
}

#[tauri::command]
pub fn count_dead_letter_events(state: State<'_, Arc<AppState>>) -> Result<i64, AppError> {
    require_auth_sync(&state)?;
    repo::count_dead_letter(&state.db)
}

#[tauri::command]
pub fn retry_dead_letter_event(
    _app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<PersonaEvent, AppError> {
    require_auth_sync(&state)?;
    let event = repo::retry_dead_letter(&state.db, &id)?;
    // CDC auto-emits on persona_events UPDATE
    Ok(event)
}

#[tauri::command]
pub fn discard_dead_letter_event(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    repo::discard_dead_letter(&state.db, &id)?;
    Ok(true)
}

/// Upper bound on a single bulk DLQ batch — protects the IPC payload, the
/// SQLite transaction size, and the CDC event burst. Operators rarely select
/// more than this from a 100-event window; if they do, they can chunk.
const MAX_BULK_DLQ_BATCH: usize = 200;

#[tauri::command]
pub fn bulk_retry_dead_letter_events(
    _app: AppHandle,
    state: State<'_, Arc<AppState>>,
    ids: Vec<String>,
) -> Result<repo::BulkDeadLetterOutcome, AppError> {
    require_auth_sync(&state)?;
    if ids.len() > MAX_BULK_DLQ_BATCH {
        return Err(AppError::Validation(format!(
            "Bulk retry exceeds {MAX_BULK_DLQ_BATCH} events per call"
        )));
    }
    repo::bulk_retry_dead_letter(&state.db, &ids)
}

#[tauri::command]
pub fn bulk_discard_dead_letter_events(
    state: State<'_, Arc<AppState>>,
    ids: Vec<String>,
) -> Result<repo::BulkDeadLetterOutcome, AppError> {
    require_auth_sync(&state)?;
    if ids.len() > MAX_BULK_DLQ_BATCH {
        return Err(AppError::Validation(format!(
            "Bulk discard exceeds {MAX_BULK_DLQ_BATCH} events per call"
        )));
    }
    repo::bulk_discard_dead_letter(&state.db, &ids)
}

/// Configuration values the dead-letter UI needs to mirror exactly.
///
/// Exposed as a runtime ts-rs binding so the frontend never hardcodes a
/// number that can drift from the Rust source of truth — drift previously
/// caused either "Retry" buttons that lied (UI says exhausted while
/// backend still allows) or buttons that produced `RetryExhausted`
/// errors after click. Add fields here as more dead-letter knobs become
/// frontend-visible.
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct DeadLetterConfig {
    /// Maximum number of *manual* retries from the DLQ. Mirrors
    /// `repo::MAX_MANUAL_RETRIES`.
    pub max_manual_retries: i32,
}

#[tauri::command]
pub fn get_dead_letter_config(
    state: State<'_, Arc<AppState>>,
) -> Result<DeadLetterConfig, AppError> {
    require_auth_sync(&state)?;
    Ok(DeadLetterConfig {
        max_manual_retries: repo::MAX_MANUAL_RETRIES,
    })
}

// -- Dev seed: mock event -------------------------------------------------------

/// Dev seeds write mock rows into the live event bus, so release builds refuse
/// them (same stance as `seed_mock_message`).
fn ensure_dev_seed_allowed(debug_build: bool, command: &str) -> Result<(), AppError> {
    if debug_build {
        Ok(())
    } else {
        Err(AppError::Validation(format!(
            "{command} is only available in debug builds"
        )))
    }
}

#[cfg(test)]
mod dev_seed_guard_tests {
    use super::*;

    #[test]
    fn release_builds_refuse_dev_seeds() {
        assert!(ensure_dev_seed_allowed(false, "seed_mock_event").is_err());
        assert!(ensure_dev_seed_allowed(true, "seed_mock_event").is_ok());
    }
}

#[cfg(test)]
mod test_event_input_tests {
    use super::*;

    /// Before: the Test tab's chosen persona was never sent and the fire went
    /// out with `source_id: None`, so a source-filtered listener was unreachable.
    #[test]
    fn a_test_fire_carries_the_chosen_persona_as_its_source() {
        let input = test_event_input("deal.won".into(), None, Some("p1".into()));
        assert_eq!(input.source_id.as_deref(), Some("p1"));
        assert_eq!(input.source_type, "test");
        assert_eq!(input.target_persona_id, None);
        assert!(engine_source_filter_matches(
            "p1",
            input.source_id.as_deref()
        ));
    }

    #[test]
    fn no_persona_is_no_source() {
        assert_eq!(test_event_input("x".into(), None, None).source_id, None);
        assert_eq!(
            test_event_input("x".into(), None, Some("  ".into())).source_id,
            None
        );
    }

    fn engine_source_filter_matches(filter: &str, source_id: Option<&str>) -> bool {
        personas_engine::bus::source_filter_matches(filter, source_id)
    }
}

#[tauri::command]
pub fn seed_mock_event(
    _app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<PersonaEvent, AppError> {
    require_auth_sync(&state)?;
    ensure_dev_seed_allowed(cfg!(debug_assertions), "seed_mock_event")?;

    use super::mock_seed::{self, MOCK_EVENT_TEMPLATES};

    let t = mock_seed::seed_index();
    let target_persona_id = mock_seed::pick_persona_id(&state.db, t)?;
    let tpl = &MOCK_EVENT_TEMPLATES[t % MOCK_EVENT_TEMPLATES.len()];

    let now = chrono::Utc::now().to_rfc3339();
    let payload = serde_json::json!({
        "mock": true,
        "timestamp": now,
        "detail": format!("Mock {} event from {}", tpl.event_type, tpl.source),
    })
    .to_string();

    // Route through publish() to ensure validation and encryption are applied,
    // keeping mock events structurally identical to production events.
    let input = CreatePersonaEventInput {
        event_type: tpl.event_type.to_string(),
        source_type: tpl.source.to_string(),
        project_id: Some("mock".into()),
        source_id: None,
        target_persona_id,
        payload: Some(payload),
        use_case_id: None,
    };
    let mut event = repo::publish(&state.db, input)?;

    // Update status to the mock's chosen status (publish() always sets 'pending').
    if tpl.status != PersonaEventStatus::Pending {
        repo::update_status(&state.db, &event.id, tpl.status.clone(), None)?;
        event.status = tpl.status.clone();
    }

    // CDC auto-emits on persona_events INSERT + UPDATE

    Ok(event)
}
