use rusqlite::{named_params, params};
use tracing::warn;

use crate::models::{
    CreateN8nSessionInput, N8nSessionSummary, N8nTransformSession, SessionStatus,
    UpdateN8nSessionInput,
};
use crate::DbPool;
use personas_core::error::AppError;

// -- Row mapper ------------------------------------------------

row_mapper!(row_to_session -> N8nTransformSession {
    id, workflow_name, status, raw_workflow_json,
    parser_result, draft_json, user_answers, step,
    error, persona_id, transform_id, questions_json,
    created_at, updated_at,
});

// -- CRUD ------------------------------------------------------

pub fn create(
    pool: &DbPool,
    input: &CreateN8nSessionInput,
) -> Result<N8nTransformSession, AppError> {
    timed_query!("n8n_sessions", "n8n_sessions::create", {
        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();

        let conn = pool.get()?;
        conn.execute(
            "INSERT INTO n8n_transform_sessions
                (id, workflow_name, status, raw_workflow_json, step, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                input.workflow_name,
                input.status,
                input.raw_workflow_json,
                input.step,
                now,
                now
            ],
        )?;
        get(pool, &id)
    })
}

pub fn get(pool: &DbPool, id: &str) -> Result<N8nTransformSession, AppError> {
    timed_query!("n8n_sessions", "n8n_sessions::get", {
        let conn = pool.get()?;
        conn.query_row(
            "SELECT * FROM n8n_transform_sessions WHERE id = ?1",
            params![id],
            row_to_session,
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                AppError::NotFound(format!("N8nTransformSession {id}"))
            }
            other => AppError::Database(other),
        })
    })
}

pub fn list(pool: &DbPool) -> Result<Vec<N8nTransformSession>, AppError> {
    timed_query!("n8n_sessions", "n8n_sessions::list", {
        let conn = pool.get()?;
        let mut stmt =
            conn.prepare("SELECT * FROM n8n_transform_sessions ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], row_to_session)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(AppError::Database)
    })
}

/// Lightweight list excluding heavy JSON columns (raw_workflow_json, parser_result, etc.).
///
/// Confirmed sessions are omitted — the previous-imports UI never shows them.
/// `limit` defaults to 50 and is clamped to 1..=200 so a cold upload step
/// cannot dump the whole table.
pub fn list_summaries(
    pool: &DbPool,
    limit: Option<u32>,
) -> Result<Vec<N8nSessionSummary>, AppError> {
    timed_query!("n8n_sessions", "n8n_sessions::list_summaries", {
        let conn = pool.get()?;
        let limit = i64::from(limit.unwrap_or(50).clamp(1, 200));
        let mut stmt = conn.prepare(
            "SELECT id, workflow_name, status, step, error, created_at, updated_at
             FROM n8n_transform_sessions
             WHERE status != 'confirmed'
             ORDER BY updated_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(N8nSessionSummary {
                id: row.get("id")?,
                workflow_name: row.get("workflow_name")?,
                status: row.get("status")?,
                step: row.get("step")?,
                error: row.get("error")?,
                created_at: row.get("created_at")?,
                updated_at: row.get("updated_at")?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(AppError::Database)
    })
}

pub fn update(
    pool: &DbPool,
    id: &str,
    input: &UpdateN8nSessionInput,
) -> Result<N8nTransformSession, AppError> {
    timed_query!("n8n_sessions", "n8n_sessions::update", {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = pool.get()?;

        // Static query: each column uses IIF(:flag, :value, existing) to conditionally update.
        // This avoids dynamic SQL with manual parameter index tracking.
        let rows_changed = conn.execute(
            "UPDATE n8n_transform_sessions SET
                updated_at      = :now,
                workflow_name    = IIF(:has_workflow_name,  :workflow_name,  workflow_name),
                status           = IIF(:has_status,         :status,         status),
                parser_result    = IIF(:has_parser_result,  :parser_result,  parser_result),
                draft_json       = IIF(:has_draft_json,     :draft_json,     draft_json),
                user_answers     = IIF(:has_user_answers,   :user_answers,   user_answers),
                step             = IIF(:has_step,           :step,           step),
                error            = IIF(:has_error,          :error,          error),
                persona_id       = IIF(:has_persona_id,     :persona_id,     persona_id),
                transform_id     = IIF(:has_transform_id,   :transform_id,   transform_id),
                questions_json   = IIF(:has_questions_json,  :questions_json,  questions_json)
             WHERE id = :id",
            named_params! {
                ":now":               now,
                ":id":                id,
                ":has_workflow_name":  input.workflow_name.is_some(),
                ":workflow_name":     input.workflow_name.as_deref(),
                ":has_status":        input.status.is_some(),
                ":status":            input.status.as_ref().map(|s| s.as_str()),
                ":has_parser_result": input.parser_result.is_some(),
                ":parser_result":     input.parser_result.as_ref().and_then(|v| v.as_deref()),
                ":has_draft_json":    input.draft_json.is_some(),
                ":draft_json":        input.draft_json.as_ref().and_then(|v| v.as_deref()),
                ":has_user_answers":  input.user_answers.is_some(),
                ":user_answers":      input.user_answers.as_ref().and_then(|v| v.as_deref()),
                ":has_step":          input.step.is_some(),
                ":step":              input.step.as_deref(),
                ":has_error":         input.error.is_some(),
                ":error":             input.error.as_ref().and_then(|v| v.as_deref()),
                ":has_persona_id":    input.persona_id.is_some(),
                ":persona_id":        input.persona_id.as_ref().and_then(|v| v.as_deref()),
                ":has_transform_id":  input.transform_id.is_some(),
                ":transform_id":      input.transform_id.as_ref().and_then(|v| v.as_deref()),
                ":has_questions_json": input.questions_json.is_some(),
                ":questions_json":    input.questions_json.as_ref().and_then(|v| v.as_deref()),
            },
        )?;

        if rows_changed == 0 {
            return Err(AppError::NotFound(format!("N8nTransformSession {id}")));
        }

        get(pool, id)
    })
}

/// Mark sessions stuck in 'transforming'/'analyzing' as 'failed' and return
/// the `transform_id`s of those and of 'interrupted' sessions so the caller can
/// clear in-memory job state (dead cancellation tokens, expired status
/// channels, etc.).
///
/// Sessions in 'interrupted' (a user cancel) keep their status and error.
/// Sessions in 'awaiting_answers' are preserved -- they have persisted questions
/// and can resume without re-running the transform.
/// Called at startup -- their CLI processes died when the app last exited.
pub fn recover_interrupted_sessions(pool: &DbPool) -> Result<Vec<String>, AppError> {
    timed_query!(
        "n8n_sessions",
        "n8n_sessions::recover_interrupted_sessions",
        {
            let conn = pool.get()?;

            // Collect transform_ids of sessions we're about to mark as failed
            let mut stmt = conn.prepare(
                "SELECT transform_id FROM n8n_transform_sessions
             WHERE status IN ('transforming', 'analyzing', 'interrupted')
               AND transform_id IS NOT NULL",
            )?;
            let transform_ids: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .filter_map(|r| match r {
                Ok(id) => Some(id),
                Err(e) => {
                    warn!("recover_interrupted_sessions: failed to read transform_id from row: {e}");
                    None
                }
            })
            .collect();

            // Only rows that were genuinely mid-flight when the app exited are
            // relabelled. An `interrupted` row is a deliberate stop: the cancel
            // path (`handle_transform_result`, the only production writer of
            // `Interrupted`) leaves it resumable, and the session list already
            // offers resume for it. Sweeping it too turned the user's own
            // cancel into "App closed during transform" after the next restart.
            // Its transform_id is still returned above: clearing a finished
            // job's in-memory state is harmless.
            let now = chrono::Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE n8n_transform_sessions
             SET status = ?1,
                 error = 'App closed during transform -- click Retry to resume',
                 updated_at = ?2
             WHERE status IN (?3, ?4)",
                params![
                    SessionStatus::Failed,
                    now,
                    SessionStatus::Transforming,
                    SessionStatus::Analyzing,
                ],
            )?;
            Ok(transform_ids)
        }
    )
}

pub fn delete(pool: &DbPool, id: &str) -> Result<bool, AppError> {
    timed_query!("n8n_sessions", "n8n_sessions::delete", {
        let conn = pool.get()?;
        let rows = conn.execute(
            "DELETE FROM n8n_transform_sessions WHERE id = ?1",
            params![id],
        )?;
        Ok(rows > 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init_test_db;
    use crate::models::SessionStatus;

    #[test]
    fn test_session_crud() {
        let pool = init_test_db().unwrap();

        // Create
        let session = create(
            &pool,
            &CreateN8nSessionInput {
                workflow_name: "Email Manager".into(),
                raw_workflow_json: r#"{"nodes":[]}"#.into(),
                step: "upload".into(),
                status: SessionStatus::Draft,
            },
        )
        .unwrap();
        assert_eq!(session.workflow_name, "Email Manager");
        assert_eq!(session.status, SessionStatus::Draft);
        assert_eq!(session.step, "upload");

        // Get
        let fetched = get(&pool, &session.id).unwrap();
        assert_eq!(fetched.id, session.id);

        // List
        let sessions = list(&pool).unwrap();
        assert_eq!(sessions.len(), 1);

        // Update
        let updated = update(
            &pool,
            &session.id,
            &UpdateN8nSessionInput {
                status: Some(SessionStatus::Analyzing),
                step: Some("analyze".into()),
                parser_result: Some(Some(r#"{"tools":[]}"#.into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(updated.status, SessionStatus::Analyzing);
        assert_eq!(updated.step, "analyze");
        assert!(updated.parser_result.is_some());

        // Delete
        let deleted = delete(&pool, &session.id).unwrap();
        assert!(deleted);
        assert!(get(&pool, &session.id).is_err());
    }

    #[test]
    fn list_summaries_caps_and_skips_confirmed() {
        let pool = init_test_db().unwrap();
        for name in ["A", "B", "C"] {
            create(
                &pool,
                &CreateN8nSessionInput {
                    workflow_name: name.into(),
                    raw_workflow_json: r#"{"nodes":[]}"#.into(),
                    step: "upload".into(),
                    status: SessionStatus::Draft,
                },
            )
            .unwrap();
        }
        let confirmed = create(
            &pool,
            &CreateN8nSessionInput {
                workflow_name: "Done".into(),
                raw_workflow_json: r#"{"nodes":[]}"#.into(),
                step: "confirm".into(),
                status: SessionStatus::Confirmed,
            },
        )
        .unwrap();
        let page = list_summaries(&pool, Some(2)).unwrap();
        assert_eq!(page.len(), 2);
        assert!(page.iter().all(|s| s.id != confirmed.id));
        assert!(page.iter().all(|s| s.status != SessionStatus::Confirmed));
        let rest = list_summaries(&pool, Some(50)).unwrap();
        assert_eq!(rest.len(), 3);
    }

    /// A transform the user cancelled is `Interrupted`; boot recovery must not
    /// relabel it as a crash. Genuinely mid-flight rows still are.
    #[test]
    fn boot_recovery_keeps_a_cancelled_session_and_fails_crashed_ones() -> Result<(), AppError> {
        let pool = init_test_db()?;
        let mk = |name: &str, status: SessionStatus, tid: &str| -> Result<String, AppError> {
            let s = create(
                &pool,
                &CreateN8nSessionInput {
                    workflow_name: name.into(),
                    raw_workflow_json: r#"{"nodes":[]}"#.into(),
                    step: "transform".into(),
                    status: SessionStatus::Draft,
                },
            )?;
            update(
                &pool,
                &s.id,
                &UpdateN8nSessionInput {
                    status: Some(status),
                    transform_id: Some(Some(tid.into())),
                    ..Default::default()
                },
            )?;
            Ok(s.id)
        };
        let cancelled = mk("Cancelled", SessionStatus::Interrupted, "t-cancel")?;
        let crashed = mk("Crashed", SessionStatus::Transforming, "t-crash")?;
        let analyzing = mk("Analyzing", SessionStatus::Analyzing, "t-analyze")?;

        let ids = recover_interrupted_sessions(&pool)?;

        let c = get(&pool, &cancelled)?;
        assert_eq!(
            c.status,
            SessionStatus::Interrupted,
            "a cancel stays resumable"
        );
        assert!(
            c.error
                .as_deref()
                .map_or(true, |e| !e.contains("App closed")),
            "a cancel must not read as an app crash: {:?}",
            c.error
        );
        for id in [&crashed, &analyzing] {
            let s = get(&pool, id)?;
            assert_eq!(s.status, SessionStatus::Failed);
            assert_eq!(
                s.error.as_deref(),
                Some("App closed during transform -- click Retry to resume")
            );
        }
        for tid in ["t-crash", "t-analyze", "t-cancel"] {
            assert!(ids.iter().any(|i| i == tid), "{tid} job state is cleared");
        }
        Ok(())
    }
}
