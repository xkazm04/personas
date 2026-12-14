use rusqlite::{params, OptionalExtension};

use crate::models::{
    CreateManualReviewInput, CreatePersonaMemoryInput, CreateReviewMessageInput,
    CreateTeamMemoryInput, Json, LearnedMemoryRef, ManualReviewCounts, ManualReviewStatus,
    PersonaManualReview, ReviewMessage,
};
use crate::repos::core::memories;
use crate::repos::resources::team_memories;
use crate::repos::utils::collect_rows;
use crate::DbPool;
use personas_core::error::AppError;

/// The columns [`row_to_review`] reads, in the order the flip's `RETURNING`
/// emits them.
const REVIEW_COLUMNS: &str = "id, execution_id, persona_id, title, description, severity,      context_data, suggested_actions, status, reviewer_notes, resolved_at, created_at,      updated_at, use_case_id, assignment_id, step_id";

fn row_to_review(row: &rusqlite::Row) -> rusqlite::Result<PersonaManualReview> {
    Ok(PersonaManualReview {
        id: row.get("id")?,
        execution_id: row.get("execution_id")?,
        persona_id: row.get("persona_id")?,
        title: row.get("title")?,
        description: row.get("description")?,
        severity: row.get("severity")?,
        context_data: row.get("context_data")?,
        suggested_actions: row.get("suggested_actions")?,
        status: ManualReviewStatus::from_db(&row.get::<_, String>("status")?),
        reviewer_notes: row.get("reviewer_notes")?,
        resolved_at: row.get("resolved_at")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        use_case_id: row.get::<_, Option<String>>("use_case_id").unwrap_or(None),
        assignment_id: row
            .get::<_, Option<String>>("assignment_id")
            .unwrap_or(None),
        step_id: row.get::<_, Option<String>>("step_id").unwrap_or(None),
    })
}

row_mapper!(row_to_message -> ReviewMessage {
    id, review_id, role, content, metadata, created_at,
});

crud_get_by_id!(
    PersonaManualReview,
    "persona_manual_reviews",
    "Manual review",
    row_to_review
);

pub fn create(
    pool: &DbPool,
    input: CreateManualReviewInput,
) -> Result<PersonaManualReview, AppError> {
    timed_query!("manual_reviews", "manual_reviews::create", {
        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let severity = input.severity.unwrap_or_else(|| "info".to_string());

        let conn = pool.get()?;
        conn.execute(
            "INSERT INTO persona_manual_reviews
             (id, execution_id, persona_id, title, description, severity, status,
              context_data, suggested_actions, created_at, updated_at, use_case_id,
              assignment_id, step_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8, ?9, ?9, ?10, ?11, ?12)",
            params![
                id,
                input.execution_id,
                input.persona_id,
                input.title,
                input.description,
                severity,
                input.context_data,
                input.suggested_actions,
                now,
                input.use_case_id,
                input.assignment_id,
                input.step_id,
            ],
        )?;

        get_by_id(pool, &id)
    })
}

/// A review raised OUTSIDE any run: no execution to hang it off, so none is
/// invented. The only caller today is the headless App Master's report door
/// (`POST /dev-tools/reports`), whose persona runs from a terminal and may never
/// have executed inside the app.
///
/// The doors that raise reviews FOR a persona's work (the attention asks, the
/// App master probation, the Director) still anchor to its latest execution and
/// keep using [`create`]; a NULL here means "no run raised this", never "we
/// lost the run".
#[derive(Debug, Clone, Copy)]
pub struct UnanchoredReviewInput<'a> {
    pub persona_id: &'a str,
    pub title: &'a str,
    pub description: Option<&'a str>,
    pub severity: &'a str,
    pub context_data: Option<&'a str>,
}

/// Insert a pending review with `execution_id` NULL. See
/// [`UnanchoredReviewInput`].
pub fn create_unanchored(
    pool: &DbPool,
    input: UnanchoredReviewInput<'_>,
) -> Result<PersonaManualReview, AppError> {
    timed_query!("manual_reviews", "manual_reviews::create_unanchored", {
        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let conn = pool.get()?;
        conn.execute(
            "INSERT INTO persona_manual_reviews
             (id, execution_id, persona_id, title, description, severity, status,
              context_data, created_at, updated_at)
             VALUES (?1, NULL, ?2, ?3, ?4, ?5, 'pending', ?6, ?7, ?7)",
            params![
                id,
                input.persona_id,
                input.title,
                input.description,
                input.severity,
                input.context_data,
                now,
            ],
        )?;
        drop(conn);
        get_by_id(pool, &id)
    })
}

/// Resolve the team step `(assignment_id, step_id)` an execution belongs to, if
/// any (Phase 1 resume loop). Returns `None` for standalone (non-team) runs.
pub fn get_team_step_by_execution(
    pool: &DbPool,
    execution_id: &str,
) -> Result<Option<(String, String)>, AppError> {
    let conn = pool.get()?;
    let row = conn
        .query_row(
            "SELECT assignment_id, id FROM team_assignment_steps
             WHERE execution_id = ?1 LIMIT 1",
            params![execution_id],
            |r| {
                Ok((
                    r.get::<_, String>("assignment_id")?,
                    r.get::<_, String>("id")?,
                ))
            },
        )
        .optional()?;
    Ok(row)
}

pub fn get_by_persona(
    pool: &DbPool,
    persona_id: &str,
    status: Option<&str>,
) -> Result<Vec<PersonaManualReview>, AppError> {
    timed_query!("manual_reviews", "manual_reviews::get_by_persona", {
        let conn = pool.get()?;

        if let Some(status_filter) = status {
            let mut stmt = conn.prepare(
                "SELECT * FROM persona_manual_reviews
                 WHERE persona_id = ?1 AND status = ?2
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![persona_id, status_filter], row_to_review)?;
            Ok(collect_rows(
                rows,
                "manual_reviews::get_by_persona(filtered)",
            ))
        } else {
            let mut stmt = conn.prepare(
                "SELECT * FROM persona_manual_reviews
                 WHERE persona_id = ?1
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![persona_id], row_to_review)?;
            Ok(collect_rows(rows, "manual_reviews::get_by_persona"))
        }
    })
}

pub fn get_all(pool: &DbPool, status: Option<&str>) -> Result<Vec<PersonaManualReview>, AppError> {
    timed_query!("manual_reviews", "manual_reviews::get_all", {
        let conn = pool.get()?;

        if let Some(status_filter) = status {
            let mut stmt = conn.prepare(
                "SELECT * FROM persona_manual_reviews
                 WHERE status = ?1
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![status_filter], row_to_review)?;
            Ok(collect_rows(rows, "manual_reviews::get_all(filtered)"))
        } else {
            let mut stmt = conn.prepare(
                "SELECT * FROM persona_manual_reviews
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map([], row_to_review)?;
            Ok(collect_rows(rows, "manual_reviews::get_all"))
        }
    })
}

/// Fetch recently resolved (approved/rejected/resolved) reviews for a persona.
///
/// Used by the runner to inject prior review decisions into the next execution
/// so the agent can learn from past human feedback.
///
/// The lookback window is measured against `resolved_at` — the moment the human
/// actually acted — not `created_at`. A review opened 30 days ago and approved
/// yesterday is *fresh* feedback and must reach the learning loop; windowing on
/// `created_at` would silently drop exactly the long-lived reviews a human
/// finally got around to. `COALESCE(resolved_at, created_at)` keeps any legacy
/// rows that were marked terminal before `resolved_at` was populated.
///
/// - `days`: lookback window in days
/// - `limit`: max number of reviews to return
pub fn get_recent_resolved(
    pool: &DbPool,
    persona_id: &str,
    days: i64,
    limit: i64,
) -> Result<Vec<PersonaManualReview>, AppError> {
    timed_query!("manual_reviews", "manual_reviews::get_recent_resolved", {
        let conn = pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM persona_manual_reviews
             WHERE persona_id = ?1
               AND status IN ('approved', 'rejected', 'resolved')
               AND (julianday('now') - julianday(COALESCE(resolved_at, created_at))) <= ?2
             ORDER BY COALESCE(resolved_at, created_at) DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![persona_id, days, limit], row_to_review)?;
        Ok(collect_rows(rows, "manual_reviews::get_recent_resolved"))
    })
}

/// Fetch reviews attributed to a specific capability (use case) on a persona.
/// Phase C5 — capability-scoped review queue.
pub fn get_by_use_case_id(
    pool: &DbPool,
    persona_id: &str,
    use_case_id: &str,
    status: Option<&str>,
) -> Result<Vec<PersonaManualReview>, AppError> {
    timed_query!("manual_reviews", "manual_reviews::get_by_use_case_id", {
        let conn = pool.get()?;

        if let Some(status_filter) = status {
            let mut stmt = conn.prepare(
                "SELECT * FROM persona_manual_reviews
                 WHERE persona_id = ?1 AND use_case_id = ?2 AND status = ?3
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(
                params![persona_id, use_case_id, status_filter],
                row_to_review,
            )?;
            Ok(collect_rows(
                rows,
                "manual_reviews::get_by_use_case_id(filtered)",
            ))
        } else {
            let mut stmt = conn.prepare(
                "SELECT * FROM persona_manual_reviews
                 WHERE persona_id = ?1 AND use_case_id = ?2
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![persona_id, use_case_id], row_to_review)?;
            Ok(collect_rows(rows, "manual_reviews::get_by_use_case_id"))
        }
    })
}

/// Delete every review attached to an execution. Phase C5b — used by the
/// engine to cleanse reviews that were emitted by the LLM before a technical
/// failure (auth/network/provider/timeout) cut the run short. Returns the
/// number of rows deleted.
pub fn delete_for_execution(pool: &DbPool, execution_id: &str) -> Result<usize, AppError> {
    timed_query!("manual_reviews", "manual_reviews::delete_for_execution", {
        let conn = pool.get()?;
        let count = conn.execute(
            "DELETE FROM persona_manual_reviews WHERE execution_id = ?1",
            params![execution_id],
        )? as usize;
        Ok(count)
    })
}

/// Hard-delete ALL manual reviews. FK child `review_messages` cascades.
/// Returns the number of rows deleted.
pub fn delete_all(pool: &DbPool) -> Result<usize, AppError> {
    timed_query!("manual_reviews", "manual_reviews::delete_all", {
        let conn = pool.get()?;
        let count = conn.execute("DELETE FROM persona_manual_reviews", [])? as usize;
        Ok(count)
    })
}

/// The predicate [`delete_all_except_held_gates`] keeps: a still-`pending`
/// review whose linked team assignment is HELD on it. That review is the only
/// thing that can resume the assignment (`react_to_review_decision` acts on a
/// decision for a review linked via `assignment_id`, and only while the
/// assignment is `awaiting_review`/`paused` — the same status set used here).
const HELD_GATE_PREDICATE: &str = "status = 'pending'
     AND assignment_id IS NOT NULL
     AND assignment_id IN (SELECT id FROM team_assignments
                           WHERE status IN ('awaiting_review','paused'))";

/// What [`delete_all_except_held_gates`] did: the rows it deleted (enough to
/// write one audit entry each) and how many it kept because they gate a held
/// team assignment.
pub struct BulkReviewDeletion {
    pub deleted: Vec<StaleReviewResolution>,
    pub kept_held_gates: usize,
}

/// Operator "Delete all": hard-delete every review EXCEPT a pending one that
/// gates a held team assignment (see [`HELD_GATE_PREDICATE`]). Deleting that
/// row would strand the assignment in `awaiting_review` forever, since nothing
/// else can decide it. Deletes a subset of what [`delete_all`] deletes, never
/// more. Single transaction: the SELECT that names the rows and the DELETE
/// that removes them see the same snapshot, and their counts are compared.
/// The caller writes the audit fan-out (the repo stays free of policy_events).
pub fn delete_all_except_held_gates(pool: &DbPool) -> Result<BulkReviewDeletion, AppError> {
    timed_query!(
        "manual_reviews",
        "manual_reviews::delete_all_except_held_gates",
        {
            let mut conn = pool.get()?;
            // Immediate: the SELECT decides what the DELETE removes.
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

            let deleted: Vec<StaleReviewResolution> = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT id, execution_id, persona_id, use_case_id, created_at
                 FROM persona_manual_reviews
                 WHERE NOT ({HELD_GATE_PREDICATE})"
                ))?;
                let rows = stmt.query_map([], |row| {
                    Ok(StaleReviewResolution {
                        id: row.get("id")?,
                        execution_id: row.get("execution_id")?,
                        persona_id: row.get("persona_id")?,
                        use_case_id: row.get("use_case_id")?,
                        created_at: row.get("created_at")?,
                    })
                })?;
                collect_rows(rows, "manual_reviews::delete_all_except_held_gates")
            };

            let removed = tx.execute(
                &format!("DELETE FROM persona_manual_reviews WHERE NOT ({HELD_GATE_PREDICATE})"),
                [],
            )?;
            if removed != deleted.len() {
                // Same transaction, so this only fires if a row failed to decode
                // above (collect_rows skips it) — refuse to delete rows the audit
                // fan-out would not name.
                return Err(AppError::Internal(format!(
                "manual_reviews::delete_all_except_held_gates: selected {} rows but would delete {removed}",
                deleted.len()
            )));
            }
            let kept_held_gates: usize = tx.query_row(
                "SELECT COUNT(*) AS n FROM persona_manual_reviews",
                [],
                |r| r.get::<_, i64>("n"),
            )? as usize;
            tx.commit()?;
            Ok(BulkReviewDeletion {
                deleted,
                kept_held_gates,
            })
        }
    )
}

pub fn get_by_execution(
    pool: &DbPool,
    execution_id: &str,
) -> Result<Vec<PersonaManualReview>, AppError> {
    timed_query!("manual_reviews", "manual_reviews::get_by_execution", {
        let conn = pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM persona_manual_reviews
             WHERE execution_id = ?1
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![execution_id], row_to_review)?;
        Ok(collect_rows(rows, "manual_reviews::get_by_execution"))
    })
}

/// The report a review's `context_data` points at (`{"reportId": "<id>"}`),
/// written by the headless App Master's report door. Free-text or foreign
/// context answers `None`: most reviews carry no such key.
pub fn linked_report_id(context_data: Option<&str>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(context_data?).ok()?;
    value
        .get("reportId")?
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// The newest review linked to a report, if any. Lets a replayed report post
/// find the approval its first attempt raised instead of raising a second.
pub fn find_by_report_id(
    pool: &DbPool,
    report_id: &str,
) -> Result<Option<PersonaManualReview>, AppError> {
    timed_query!("manual_reviews", "manual_reviews::find_by_report_id", {
        let conn = pool.get()?;
        // A coarse LIKE narrows the scan; the exact match is made on the
        // parsed JSON, so a context that merely MENTIONS the id never counts
        // and malformed JSON elsewhere in the table cannot fail the query.
        let mut stmt = conn.prepare(
            "SELECT id, execution_id, persona_id, title, description, severity,
                    context_data, suggested_actions, status, reviewer_notes,
                    resolved_at, created_at, updated_at, use_case_id,
                    assignment_id, step_id
             FROM persona_manual_reviews
             WHERE context_data LIKE '%reportId%'
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_review)?;
        Ok(collect_rows(rows, "manual_reviews::find_by_report_id")
            .into_iter()
            .find(|r| linked_report_id(r.context_data.as_deref()).as_deref() == Some(report_id)))
    })
}

/// A decided review releases the attachment copies of the report it was
/// raised for (`reports::release_headless_attachments`). Best-effort and
/// logged: the decision is the durable fact, and nothing here may fail it.
fn release_linked_report(pool: &DbPool, review_id: &str) {
    let review = match get_by_id(pool, review_id) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(review_id, error = %e,
                "review decided: could not re-read it to release a linked report");
            return;
        }
    };
    let Some(report_id) = linked_report_id(review.context_data.as_deref()) else {
        return;
    };
    match crate::repos::communication::reports::release_headless_attachments(pool, &report_id) {
        Ok(crate::repos::communication::reports::AttachmentRelease::Released { removed }) => {
            tracing::info!(review_id, report_id = %report_id, removed = ?removed,
                "review decided: released the report's attachment copies");
        }
        Ok(crate::repos::communication::reports::AttachmentRelease::Refused(why)) => {
            tracing::warn!(review_id, report_id = %report_id, why = %why,
                "review decided: the report's attachments were NOT released");
        }
        Ok(crate::repos::communication::reports::AttachmentRelease::Untouched) => {}
        Err(e) => {
            tracing::warn!(review_id, report_id = %report_id, error = %e,
                "review decided: releasing the report's attachments failed");
        }
    }
}

/// Resolve a review — the chokepoint every resolution path shares (the review
/// commands, Athena's approvals, auto-triage, the probation and ask doors).
///
/// After the status flip lands, a review that was raised for a headless App
/// Master report releases that report's attachment copies. That lives HERE
/// rather than in any one caller for the same reason the learning loop does:
/// a decision taken anywhere must have the same consequences.
pub fn update_status(
    pool: &DbPool,
    id: &str,
    status: ManualReviewStatus,
    reviewer_notes: Option<String>,
) -> Result<Option<LearnedMemoryRef>, AppError> {
    update_status_returning(pool, id, status, reviewer_notes).map(|(_, learned)| learned)
}

/// [`update_status`], also returning the review as the flip wrote it.
///
/// The row comes back from the flip's own `UPDATE ... RETURNING`, so a caller
/// that needs it does not read it a second time AFTER the decision committed:
/// a failed re-read there would report an error for a decision that was in
/// fact made. Nothing after the flip writes the review row (the learning loop
/// writes memories, the attachment release writes reports), so the returned
/// snapshot is the row as it stands.
pub fn update_status_returning(
    pool: &DbPool,
    id: &str,
    status: ManualReviewStatus,
    reviewer_notes: Option<String>,
) -> Result<(PersonaManualReview, Option<LearnedMemoryRef>), AppError> {
    let (review, learned) = flip_status(pool, id, status, reviewer_notes)?;
    if status != ManualReviewStatus::Pending {
        release_linked_report(pool, id);
    }
    Ok((review, learned))
}

/// The body of [`update_status_returning`]: the compare-and-swap flip and the
/// learning loop. Returns with every pooled connection it took released, so the
/// attachment release that follows checks out its own.
fn flip_status(
    pool: &DbPool,
    id: &str,
    status: ManualReviewStatus,
    reviewer_notes: Option<String>,
) -> Result<(PersonaManualReview, Option<LearnedMemoryRef>), AppError> {
    timed_query!("manual_reviews", "manual_reviews::update_status", {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = pool.get()?;

        // Fetch current status and validate the transition
        let current = get_by_id(pool, id)?;
        current
            .status
            .validate_transition(status)
            .map_err(AppError::Validation)?;

        let resolved_at = match status {
            ManualReviewStatus::Approved
            | ManualReviewStatus::Rejected
            | ManualReviewStatus::Resolved => Some(now.clone()),
            ManualReviewStatus::Pending => None,
        };

        // Atomic + idempotent flip: the `AND status = ?6` predicate makes the
        // transition a single-winner compare-and-swap. Two callers that both read
        // `Pending` (user vs. Athena, double-click, two windows) interleave between
        // the get_by_id above and this UPDATE; without the predicate both report 1
        // row affected and BOTH re-fire react_to_review_decision (re-resume the held
        // step, re-dispatch the follow-up run). With it only the first commits; the
        // loser gets 0 rows and its error short-circuits the duplicate side effects.
        //
        // CAS semantics (deliberate, differs from
        // triggers.rs::resolve_pending_fire): a LOST compare-and-swap here IS an
        // error, same as healing.rs::confirm_auto_fix. A 0-row result means a
        // DIFFERENT, possibly conflicting decision already won (e.g. Athena
        // approved while the user was mid-reject) -- not the caller's own
        // decision recorded by proxy -- so the caller's action was genuinely
        // dropped and must be surfaced as `Err`, not treated as a benign no-op.
        let expected = current.status.as_str();
        let flipped = conn
            .query_row(
                &format!(
                    "UPDATE persona_manual_reviews
                     SET status = ?1,
                         reviewer_notes = COALESCE(?2, reviewer_notes),
                         resolved_at = COALESCE(?3, resolved_at),
                         updated_at = ?4
                     WHERE id = ?5 AND status = ?6
                     RETURNING {REVIEW_COLUMNS}"
                ),
                params![
                    status.as_str(),
                    reviewer_notes,
                    resolved_at,
                    now,
                    id,
                    expected
                ],
                row_to_review,
            )
            .optional()?;

        let Some(review) = flipped else {
            // get_by_id above succeeded, so the row exists — a 0-row flip means a
            // concurrent caller already resolved it. Surface a benign error that the
            // command layer's `?` turns into "someone else won; don't re-fire".
            return Err(AppError::Validation(format!(
                "Manual review {id} was already resolved by a concurrent action"
            )));
        };

        // Surfaced reference to whatever the learning loop wrote (Phase 2).
        let mut learned: Option<LearnedMemoryRef> = None;

        // Learning loop: a resolved (approved/rejected) review IS human feedback.
        // Phase-1 structured shared memory (docs/tests/autonomy-eval/structured-shared-memory-design.md):
        // when the persona belongs to a team, route the feedback to the SHARED,
        // bounded, evictable team ledger (L2) as a typed decision/constraint —
        // approved → `decision`, rejected → `constraint` — so it's one shared record
        // the whole team reads, not N per-persona dupes (the measured bloat). Dedup
        // by (team_id, title) to avoid repeats. When the persona has no team, fall
        // back to the per-persona `learned` memory (L1). Best-effort throughout.
        if matches!(
            status,
            ManualReviewStatus::Approved | ManualReviewStatus::Rejected
        ) {
            let verdict = status.as_str();
            let notes = reviewer_notes
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty());
            let content = format!(
                "Human {verdict} the review \"{}\"{}.{} Apply this decision to future work.",
                current.title,
                current
                    .description
                    .as_deref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default(),
                notes
                    .map(|n| format!(" Reviewer notes: {n}."))
                    .unwrap_or_default(),
            );
            // Resolve the persona's team (home_team_id) for shared routing.
            let home_team_id: Option<String> = conn
                .query_row(
                    "SELECT home_team_id FROM personas WHERE id = ?1",
                    params![current.persona_id],
                    |r| r.get::<_, Option<String>>("home_team_id"),
                )
                .unwrap_or(None);

            if let Some(team_id) = home_team_id.filter(|s| !s.is_empty()) {
                let title = format!("Human {verdict}: {}", current.title);
                // Dedup by (team_id, title) — don't pile up repeats in the ledger.
                let exists: bool = conn
                    .query_row(
                        "SELECT 1 FROM team_memories WHERE team_id = ?1 AND title = ?2 LIMIT 1",
                        params![team_id, title],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                if !exists {
                    // approved → settled decision; rejected → guardrail constraint
                    let (category, importance) = match status {
                        ManualReviewStatus::Rejected => ("constraint", 8),
                        _ => ("decision", 7),
                    };
                    let learned_title = title.clone();
                    let learned_team_id = team_id.clone();
                    let tm = CreateTeamMemoryInput {
                        team_id,
                        run_id: None,
                        member_id: None,
                        persona_id: Some(current.persona_id.clone()),
                        title,
                        content,
                        category: Some(category.to_string()),
                        importance: Some(importance),
                        tags: Some(format!("human-review,{verdict}")),
                    };
                    match team_memories::create(pool, tm) {
                        Ok(m) => {
                            learned = Some(LearnedMemoryRef {
                                id: m.id,
                                scope: "team".into(),
                                category: category.to_string(),
                                title: learned_title,
                                team_id: Some(learned_team_id),
                                persona_id: current.persona_id.clone(),
                            });
                        }
                        Err(e) => {
                            tracing::warn!(review_id = %id, error = %e, "learning loop: failed to write shared team decision/constraint");
                        }
                    }
                }
            } else {
                // Solo persona (no team). Release the pooled connection this
                // function has held since the atomic status flip: the memory
                // writers below acquire their own, and create_synthesized needs
                // several at once — keeping this one pinned can exhaust a small
                // pool (and needlessly holds a connection across sub-calls under
                // production load). The team branch above still uses `conn`.
                drop(conn);
                //
                // Director coaching gets its own path. The Director's verdicts
                // ARE manual reviews tagged source="director" (see
                // engine::director::route_verdicts). For a solo persona these
                // used to dead-end in the Overview UI — approving one changed
                // nothing the persona could ever see. Route an APPROVED director
                // verdict through the sanctioned runtime memory writer
                // (`create_synthesized` — MEMORY CONTRACT (5)) so the persona's
                // next run injects it, tagged director-sourced. A REJECTED
                // director verdict writes NOTHING: the user said no, so the
                // persona must not internalize coaching it was told to drop.
                // (Re-approval is impossible — the atomic status CAS above
                // rejects an Approved→Approved transition — so this can't double.)
                let is_director = current
                    .context_data
                    .as_deref()
                    .map(|c| c.contains("\"source\":\"director\""))
                    .unwrap_or(false);

                if is_director {
                    if matches!(status, ManualReviewStatus::Approved) {
                        let learned_title = format!("Director coaching: {}", current.title);
                        let input = CreatePersonaMemoryInput {
                            persona_id: current.persona_id.clone(),
                            title: learned_title.clone(),
                            content,
                            category: Some("learned".to_string()),
                            source_execution_id: current.execution_id.clone(),
                            // MEMORY CONTRACT (4): importance is 1..=5. Approved
                            // director coaching is a deliberate, user-endorsed
                            // signal, so pin it at the top of the band.
                            importance: Some(5),
                            tags: Some(Json(vec![
                                "director".to_string(),
                                "coaching".to_string(),
                                "human-approved".to_string(),
                            ])),
                            use_case_id: current.use_case_id.clone(),
                        };
                        // Empty derived_from + no team ⇒ create_synthesized is the
                        // sanctioned entry point; director provenance rides in the
                        // tags/title (a review has no memory-id lineage to stamp).
                        match memories::create_synthesized(pool, input, &[], None) {
                            Ok(m) => {
                                learned = Some(LearnedMemoryRef {
                                    id: m.id,
                                    scope: "persona".into(),
                                    category: "learned".into(),
                                    title: learned_title,
                                    team_id: None,
                                    persona_id: current.persona_id.clone(),
                                });
                            }
                            Err(e) => {
                                tracing::warn!(review_id = %id, error = %e, "learning loop: failed to write director coaching memory");
                            }
                        }
                    }
                    // Rejected director coaching intentionally writes nothing.
                } else {
                    // Non-director review — keep the per-persona learned memory
                    // for BOTH approve and reject (unchanged behaviour).
                    let learned_title = format!("Human {verdict}: {}", current.title);
                    let mem = CreatePersonaMemoryInput {
                        persona_id: current.persona_id.clone(),
                        title: learned_title.clone(),
                        content,
                        category: Some("learned".to_string()),
                        source_execution_id: current.execution_id.clone(),
                        importance: Some(5),
                        tags: Some(Json(vec!["human-review".to_string(), verdict.to_string()])),
                        use_case_id: current.use_case_id.clone(),
                    };
                    match memories::create(pool, mem) {
                        Ok(m) => {
                            learned = Some(LearnedMemoryRef {
                                id: m.id,
                                scope: "persona".into(),
                                category: "learned".into(),
                                title: learned_title,
                                team_id: None,
                                persona_id: current.persona_id.clone(),
                            });
                        }
                        Err(e) => {
                            tracing::warn!(review_id = %id, error = %e, "learning loop: failed to synthesize learned memory from resolved review");
                        }
                    }
                }
            }
        }

        Ok((review, learned))
    })
}

/// Append a line to a review's `reviewer_notes`, leaving its status alone.
///
/// [`update_status`] cannot do this: it validates the transition, so a second
/// call on an already-`Approved` row is rejected by design. What needs saying
/// after a resolution — "the verdict you chose could not be applied to two of
/// these items, and here is why" — is not a status change, and losing it would
/// mean an operator's decision failing silently on the row that recorded it.
///
/// Returns whether a row was updated.
pub fn append_reviewer_note(pool: &DbPool, id: &str, note: &str) -> Result<bool, AppError> {
    timed_query!("manual_reviews", "manual_reviews::append_reviewer_note", {
        let note = note.trim();
        if note.is_empty() {
            return Ok(false);
        }
        let conn = pool.get()?;
        let updated = conn.execute(
            "UPDATE persona_manual_reviews
             SET reviewer_notes = CASE
                     WHEN COALESCE(reviewer_notes, '') = '' THEN ?1
                     ELSE reviewer_notes || char(10) || ?1
                 END,
                 updated_at = ?2
             WHERE id = ?3",
            params![note, chrono::Utc::now().to_rfc3339(), id],
        )?;
        Ok(updated > 0)
    })
}

/// A-grade Phase 8 (2026-05-04) — GC-resolved row representation.
///
/// Returned from [`gc_stale_pending`] so the caller can write one
/// `policy_events` audit row per resolution. Carries just enough fields
/// to build the audit entry; we don't use the full `PersonaManualReview`
/// to keep the SQL tight (SELECT id+execution_id+persona_id+use_case_id
/// only).
pub struct StaleReviewResolution {
    pub id: String,
    /// `None` for a review raised outside any run (e60).
    pub execution_id: Option<String>,
    pub persona_id: String,
    pub use_case_id: Option<String>,
    pub created_at: String,
}

/// The reviewer note [`gc_stale_pending`] writes onto a row nobody answered.
///
/// One constant for the writer and for [`is_gc_expired`], because the note is
/// the ONLY thing that tells an aged-out row from a decided one: both end
/// `status = 'resolved'`. Read without it, a question that expired unanswered
/// reached the next run as "Prior Human Feedback - Apply These Decisions ...
/// These decisions override your defaults" (71c28238, three App Master asks
/// on 2026-09-22/23).
pub const GC_AUTO_RESOLVED_NOTE: &str = "Auto-resolved: stale > GC threshold";

/// The same note as a suffix, for a row that already carried reviewer notes.
const GC_AUTO_RESOLVED_SUFFIX: &str = " (auto-resolved: stale > GC threshold)";

/// Whether a review was closed by [`gc_stale_pending`] rather than by anyone
/// reading it. Matches both spellings the writer uses (a whole note, or a
/// suffix on earlier notes), case-insensitively.
pub fn is_gc_expired(reviewer_notes: Option<&str>) -> bool {
    reviewer_notes.is_some_and(|n| {
        n.to_ascii_lowercase()
            .contains(&GC_AUTO_RESOLVED_NOTE.to_ascii_lowercase())
    })
}

/// A-grade Phase 8 — auto-resolve `pending` reviews older than `cutoff`.
///
/// Returns the rows that were resolved so callers can emit audit
/// entries. Idempotent: re-running with the same cutoff returns 0
/// rows the second time. Single-transaction: either every match is
/// flipped or none are. Caller is responsible for the audit-log fan-out
/// (we don't do it inline so the repo stays free of policy_events
/// dependency — that's a higher-level concern).
///
/// Reviewer notes are set to [`GC_AUTO_RESOLVED_NOTE`], which
/// [`is_gc_expired`] detects so no reader mistakes the row for a decision.
///
/// A pending review that gates a HELD team assignment ([`HELD_GATE_PREDICATE`])
/// is never aged out: this flip is raw SQL, not a decision, so nothing would
/// resume the assignment and it would sit in `awaiting_review` with nothing
/// left to decide. Once the assignment leaves the held set (done, aborted,
/// resumed) the old review ages out on the next sweep.
pub fn gc_stale_pending(
    pool: &DbPool,
    cutoff_iso: &str,
) -> Result<Vec<StaleReviewResolution>, AppError> {
    timed_query!("manual_reviews", "manual_reviews::gc_stale_pending", {
        let now = chrono::Utc::now().to_rfc3339();
        // Pending past the cutoff (`?1`), except a held assignment's gate. One
        // string, so the SELECT that names the rows and the UPDATE that flips
        // them cannot disagree.
        let stale =
            format!("status = 'pending' AND created_at < ?1 AND NOT ({HELD_GATE_PREDICATE})");
        let mut conn = pool.get()?;
        // Immediate: the SELECT decides what the UPDATE flips.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let resolved: Vec<StaleReviewResolution> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id, execution_id, persona_id, use_case_id, created_at
                 FROM persona_manual_reviews
                 WHERE {stale}"
            ))?;
            let rows = stmt.query_map(params![cutoff_iso], |row| {
                Ok(StaleReviewResolution {
                    id: row.get("id")?,
                    execution_id: row.get("execution_id")?,
                    persona_id: row.get("persona_id")?,
                    use_case_id: row.get::<_, Option<String>>("use_case_id").unwrap_or(None),
                    created_at: row.get("created_at")?,
                })
            })?;
            collect_rows(rows, "manual_reviews::gc_stale_pending")
        };

        if resolved.is_empty() {
            tx.commit()?;
            return Ok(resolved);
        }

        // Flip every match in a single statement so the count matches
        // the SELECT above (no concurrent writer can sneak in between).
        // The reviewer_notes sentinel is matched by the frontend to
        // tag the row visually as "auto-aged-out".
        // `?1` is the cutoff in both statements, so they share one predicate.
        let flipped = tx.execute(
            &format!(
                "UPDATE persona_manual_reviews
             SET status = 'resolved',
                 reviewer_notes = COALESCE(reviewer_notes, '') ||
                                  CASE WHEN COALESCE(reviewer_notes, '') = ''
                                       THEN ?3
                                       ELSE ?4
                                  END,
                 resolved_at = ?2,
                 updated_at = ?2
             WHERE {stale}"
            ),
            params![
                cutoff_iso,
                now,
                GC_AUTO_RESOLVED_NOTE,
                GC_AUTO_RESOLVED_SUFFIX
            ],
        )?;
        if flipped != resolved.len() {
            // Same transaction, so this only fires if a row failed to decode
            // above (collect_rows skips it): refuse to resolve rows the audit
            // fan-out would not name.
            return Err(AppError::Internal(format!(
                "manual_reviews::gc_stale_pending: selected {} rows but would resolve {flipped}",
                resolved.len()
            )));
        }

        tx.commit()?;
        drop(conn);
        tracing::info!(
            count = resolved.len(),
            cutoff = %cutoff_iso,
            "Auto-resolved stale pending reviews"
        );
        // Aged out is resolved too: an approval nobody answered must not
        // keep its report's attachment copies forever.
        for r in &resolved {
            release_linked_report(pool, &r.id);
        }
        Ok(resolved)
    })
}

pub fn get_pending_count(pool: &DbPool, persona_id: Option<&str>) -> Result<i64, AppError> {
    timed_query!("manual_reviews", "manual_reviews::get_pending_count", {
        let conn = pool.get()?;

        if let Some(pid) = persona_id {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) AS n FROM persona_manual_reviews
                 WHERE status = 'pending' AND persona_id = ?1",
                params![pid],
                |row| row.get("n"),
            )?;
            Ok(count)
        } else {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) AS n FROM persona_manual_reviews WHERE status = 'pending'",
                [],
                |row| row.get("n"),
            )?;
            Ok(count)
        }
    })
}

/// Keyset-paginated manual reviews, newest-first.
///
/// `cursor` is the `(created_at, id)` of the last row of the previous page.
/// Pages cost O(`limit`) regardless of scroll depth and stay stable under
/// concurrent inserts — the scalability backbone for the reviews queue,
/// replacing the unbounded `get_all` fetch. Returns the page rows plus
/// whether more rows exist beyond them.
pub fn list_page(
    pool: &DbPool,
    persona_id: Option<&str>,
    status: Option<&str>,
    cursor: Option<(&str, &str)>,
    limit: i64,
) -> Result<(Vec<PersonaManualReview>, bool), AppError> {
    timed_query!("manual_reviews", "manual_reviews::list_page", {
        let conn = pool.get()?;
        // Fetch one extra row to detect whether a further page exists.
        let fetch = limit.max(1) + 1;

        let mut sql = String::from("SELECT * FROM persona_manual_reviews WHERE 1 = 1");
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(pid) = persona_id {
            sql.push_str(" AND persona_id = ?");
            binds.push(Box::new(pid.to_string()));
        }
        if let Some(st) = status {
            sql.push_str(" AND status = ?");
            binds.push(Box::new(st.to_string()));
        }
        if let Some((c_created, c_id)) = cursor {
            // Newest-first keyset: rows strictly "older" than the cursor,
            // with `id` as the tie-break for rows sharing a `created_at`.
            sql.push_str(" AND (created_at < ? OR (created_at = ? AND id < ?))");
            binds.push(Box::new(c_created.to_string()));
            binds.push(Box::new(c_created.to_string()));
            binds.push(Box::new(c_id.to_string()));
        }
        sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ?");
        binds.push(Box::new(fetch));

        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> = binds.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(param_refs), row_to_review)?;
        let mut collected = collect_rows(rows, "manual_reviews::list_page");

        let has_more = collected.len() as i64 > limit;
        if has_more {
            collected.truncate(limit as usize);
        }
        Ok((collected, has_more))
    })
}

/// Status-bucketed review counts via a single `GROUP BY` query — the L0
/// (skeleton) layer. Cheap regardless of table size; never loads row data.
pub fn counts(pool: &DbPool, persona_id: Option<&str>) -> Result<ManualReviewCounts, AppError> {
    timed_query!("manual_reviews", "manual_reviews::counts", {
        let conn = pool.get()?;
        let mut counts = ManualReviewCounts {
            total: 0,
            pending: 0,
            approved: 0,
            rejected: 0,
            resolved: 0,
        };
        let mut apply = |status: &str, n: i64| {
            counts.total += n;
            match status {
                "pending" => counts.pending = n,
                "approved" => counts.approved = n,
                "rejected" => counts.rejected = n,
                "resolved" => counts.resolved = n,
                _ => {}
            }
        };
        if let Some(pid) = persona_id {
            let mut stmt = conn.prepare(
                "SELECT status, COUNT(*) AS n FROM persona_manual_reviews
                 WHERE persona_id = ?1 GROUP BY status",
            )?;
            let rows = stmt.query_map(params![pid], |r| {
                Ok((r.get::<_, String>("status")?, r.get::<_, i64>("n")?))
            })?;
            for row in rows {
                let (status, n) = row?;
                apply(&status, n);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT status, COUNT(*) AS n FROM persona_manual_reviews GROUP BY status",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>("status")?, r.get::<_, i64>("n")?))
            })?;
            for row in rows {
                let (status, n) = row?;
                apply(&status, n);
            }
        }
        drop(apply);
        Ok(counts)
    })
}

/// Per-persona pending-review counts, split by the raw severity token.
/// One `GROUP BY`; never loads row data. Activity-board badges.
pub fn pending_counts_by_persona(pool: &DbPool) -> Result<Vec<(String, String, i64)>, AppError> {
    timed_query!(
        "manual_reviews",
        "manual_reviews::pending_counts_by_persona",
        {
            let conn = pool.get()?;
            let mut stmt = conn.prepare(
                "SELECT COALESCE(persona_id, 'unassigned') AS persona_id,
                        COALESCE(severity, 'info') AS severity,
                        COUNT(*) AS n
                 FROM persona_manual_reviews
                 WHERE status = 'pending'
                 GROUP BY 1, 2",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>("persona_id")?,
                    row.get::<_, String>("severity")?,
                    row.get::<_, i64>("n")?,
                ))
            })?;
            Ok(collect_rows(
                rows,
                "manual_reviews::pending_counts_by_persona",
            ))
        }
    )
}

// -- Review Messages ---------------------------------------------

pub fn create_message(
    pool: &DbPool,
    input: CreateReviewMessageInput,
) -> Result<ReviewMessage, AppError> {
    timed_query!("manual_reviews", "manual_reviews::create_message", {
        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let conn = pool.get()?;
        conn.execute(
            "INSERT INTO review_messages (id, review_id, role, content, metadata, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                input.review_id,
                input.role,
                input.content,
                input.metadata,
                now
            ],
        )?;

        conn.query_row(
            "SELECT * FROM review_messages WHERE id = ?1",
            params![id],
            row_to_message,
        )
        .map_err(AppError::Database)
    })
}

pub fn list_messages(pool: &DbPool, review_id: &str) -> Result<Vec<ReviewMessage>, AppError> {
    timed_query!("manual_reviews", "manual_reviews::list_messages", {
        let conn = pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM review_messages WHERE review_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![review_id], row_to_message)?;
        Ok(collect_rows(rows, "review_messages::list"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init_test_db;
    use crate::models::CreatePersonaInput;
    use crate::repos::{core::personas, execution::executions};

    fn setup_persona_and_execution(pool: &DbPool) -> (String, String) {
        let persona = personas::create(
            pool,
            CreatePersonaInput {
                name: "Review Test Agent".into(),
                system_prompt: "You are a test agent.".into(),
                project_id: None,
                description: None,
                structured_prompt: None,
                icon: None,
                color: None,
                enabled: Some(true),
                max_concurrent: None,
                timeout_ms: None,
                model_profile: None,
                max_budget_usd: None,
                max_turns: None,
                design_context: None,
                notification_channels: None,
                lifecycle: None,
            },
        )
        .unwrap();

        let exec = executions::create(pool, &persona.id, None, None, None, None).unwrap();
        (persona.id, exec.id)
    }

    #[test]
    fn test_manual_review_crud() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);

        // Create review
        let review = create(
            &pool,
            CreateManualReviewInput {
                execution_id: execution_id.clone(),
                persona_id: persona_id.clone(),
                title: "Check output quality".into(),
                description: Some("Review the generated output".into()),
                severity: Some("warning".into()),
                context_data: Some(r#"{"key":"value"}"#.into()),
                suggested_actions: Some("Verify manually".into()),
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap();
        assert_eq!(review.status, ManualReviewStatus::Pending);
        assert_eq!(review.severity, "warning");
        assert_eq!(review.title, "Check output quality");
        assert_eq!(review.persona_id, persona_id);
        assert_eq!(review.execution_id, Some(execution_id.clone()));

        // Get by id
        let fetched = get_by_id(&pool, &review.id).unwrap();
        assert_eq!(fetched.id, review.id);

        // Get by persona
        let by_persona = get_by_persona(&pool, &persona_id, None).unwrap();
        assert_eq!(by_persona.len(), 1);

        // Get by persona with status filter
        let pending = get_by_persona(&pool, &persona_id, Some("pending")).unwrap();
        assert_eq!(pending.len(), 1);
        let resolved = get_by_persona(&pool, &persona_id, Some("resolved")).unwrap();
        assert_eq!(resolved.len(), 0);

        // Get by execution
        let by_exec = get_by_execution(&pool, &execution_id).unwrap();
        assert_eq!(by_exec.len(), 1);

        let pending_counts = pending_counts_by_persona(&pool).unwrap();
        assert_eq!(pending_counts.len(), 1);
        assert_eq!(pending_counts[0].0, persona_id);
        assert_eq!(pending_counts[0].1, "warning");
        assert_eq!(pending_counts[0].2, 1);

        // Get pending count
        let count = get_pending_count(&pool, Some(&persona_id)).unwrap();
        assert_eq!(count, 1);
        let count_all = get_pending_count(&pool, None).unwrap();
        assert_eq!(count_all, 1);

        // Update status
        update_status(
            &pool,
            &review.id,
            ManualReviewStatus::Approved,
            Some("Looks good".into()),
        )
        .unwrap();
        let updated = get_by_id(&pool, &review.id).unwrap();
        assert_eq!(updated.status, ManualReviewStatus::Approved);
        assert_eq!(updated.reviewer_notes, Some("Looks good".into()));
        assert!(
            updated.resolved_at.is_some(),
            "resolved_at should be set when status is resolved"
        );

        // Pending count should now be 0
        let count_after = get_pending_count(&pool, Some(&persona_id)).unwrap();
        assert_eq!(count_after, 0);
    }

    #[test]
    fn test_manual_review_default_severity() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);

        let review = create(
            &pool,
            CreateManualReviewInput {
                execution_id,
                persona_id,
                title: "Simple review".into(),
                description: None,
                severity: None,
                context_data: None,
                suggested_actions: None,
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap();
        assert_eq!(review.severity, "info");
    }

    #[test]
    fn test_manual_review_not_found() {
        let pool = init_test_db().unwrap();
        let result = get_by_id(&pool, "nonexistent");
        assert!(result.is_err());
    }

    /// Backdate a review's `created_at` (and optionally `resolved_at`) and mark
    /// it `approved` so it qualifies for `get_recent_resolved`. Lets us exercise
    /// the lookback window without waiting real days.
    fn set_review_timestamps(
        pool: &DbPool,
        review_id: &str,
        created_at: &str,
        resolved_at: Option<&str>,
    ) {
        let conn = pool.get().unwrap();
        conn.execute(
            "UPDATE persona_manual_reviews
             SET status = 'approved', created_at = ?1, resolved_at = ?2
             WHERE id = ?3",
            params![created_at, resolved_at, review_id],
        )
        .unwrap();
    }

    fn create_pending_review(pool: &DbPool, persona_id: &str, execution_id: &str) -> String {
        create(
            pool,
            CreateManualReviewInput {
                execution_id: execution_id.to_string(),
                persona_id: persona_id.to_string(),
                title: "Lookback review".into(),
                description: None,
                severity: None,
                context_data: None,
                suggested_actions: None,
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap()
        .id
    }

    /// An RFC3339 timestamp `days_ago` before the real current time. Relative to
    /// `now()` so the lookback assertions stay stable whenever the test is run
    /// (the query measures against `julianday('now')`).
    fn days_ago(days: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339()
    }

    /// A review opened long ago but resolved *recently* is fresh human feedback
    /// and must fall inside the lookback window. Before the fix the window keyed
    /// off `created_at`, so these long-lived-then-just-resolved reviews — exactly
    /// the ones a human finally acted on — never reached the learning loop.
    #[test]
    fn test_recent_resolved_windows_on_resolved_at() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);

        // Created 30 days ago, resolved 1 day ago.
        let id = create_pending_review(&pool, &persona_id, &execution_id);
        set_review_timestamps(&pool, &id, &days_ago(30), Some(&days_ago(1)));

        // 7-day window: excluded if filtering on created_at, included on resolved_at.
        let within = get_recent_resolved(&pool, &persona_id, 7, 5).unwrap();
        assert_eq!(
            within.len(),
            1,
            "review resolved yesterday must be inside a 7-day window even though it was created 30 days ago"
        );
        assert_eq!(within[0].id, id);
    }

    /// A review both created and resolved long ago stays outside the window.
    #[test]
    fn test_recent_resolved_excludes_old_resolution() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);

        let id = create_pending_review(&pool, &persona_id, &execution_id);
        set_review_timestamps(&pool, &id, &days_ago(60), Some(&days_ago(50)));

        let within = get_recent_resolved(&pool, &persona_id, 7, 5).unwrap();
        assert!(
            within.is_empty(),
            "review resolved 50 days ago must be outside a 7-day window"
        );
    }

    /// Legacy rows that reached a terminal status before `resolved_at` was
    /// populated fall back to `created_at` via COALESCE rather than vanishing.
    #[test]
    fn test_recent_resolved_coalesce_fallback_to_created_at() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);

        let id = create_pending_review(&pool, &persona_id, &execution_id);
        // Move to a terminal status, then null out resolved_at to simulate a
        // legacy row, keeping a recent created_at.
        update_status(&pool, &id, ManualReviewStatus::Resolved, None).unwrap();
        set_review_timestamps(&pool, &id, &days_ago(1), None);

        let within = get_recent_resolved(&pool, &persona_id, 7, 5).unwrap();
        assert_eq!(
            within.len(),
            1,
            "terminal row with NULL resolved_at should fall back to created_at"
        );
        assert_eq!(within[0].id, id);
    }

    /// Build a director-sourced review (context_data carries the
    /// `"source":"director"` marker route_verdicts stamps).
    fn create_director_review(pool: &DbPool, persona_id: &str, execution_id: &str) -> String {
        create(
            pool,
            CreateManualReviewInput {
                execution_id: execution_id.to_string(),
                persona_id: persona_id.to_string(),
                title: "Add a precondition check".into(),
                description: Some("Most runs report no_input_available.".into()),
                severity: Some("warning".into()),
                context_data: Some(r#"{"source":"director","category":"usefulness"}"#.into()),
                suggested_actions: None,
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap()
        .id
    }

    /// Direction 2: approving a Director review on a SOLO persona produces a
    /// persona-visible memory (via the sanctioned create_synthesized writer),
    /// marked director-sourced.
    #[test]
    fn director_solo_approval_writes_provenance_memory() {
        use crate::repos::core::memories;
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);
        let id = create_director_review(&pool, &persona_id, &execution_id);

        let learned = update_status(&pool, &id, ManualReviewStatus::Approved, None).unwrap();
        assert!(
            learned.is_some(),
            "approval must surface a learned-memory ref"
        );

        let mems = memories::get_by_persona(&pool, &persona_id, None).unwrap();
        assert_eq!(mems.len(), 1, "exactly one director coaching memory");
        let m = &mems[0];
        assert!(
            m.title.starts_with("Director coaching:"),
            "title must mark director provenance, got {:?}",
            m.title
        );
        let tags = m.tags.as_ref().map(|t| t.0.clone()).unwrap_or_default();
        assert!(
            tags.iter().any(|t| t == "director"),
            "memory must be tagged director-sourced, got {tags:?}"
        );
    }

    /// Direction 2: rejecting Director coaching on a solo persona writes NOTHING
    /// — the persona must not internalize coaching the user dismissed.
    #[test]
    fn director_solo_rejection_writes_no_memory() {
        use crate::repos::core::memories;
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);
        let id = create_director_review(&pool, &persona_id, &execution_id);

        let learned = update_status(&pool, &id, ManualReviewStatus::Rejected, None).unwrap();
        assert!(
            learned.is_none(),
            "rejected director coaching writes nothing"
        );

        let mems = memories::get_by_persona(&pool, &persona_id, None).unwrap();
        assert!(
            mems.is_empty(),
            "no memory may be written for rejected director coaching, got {}",
            mems.len()
        );
    }

    /// Direction 2 guard: a NON-director solo review still writes its learned
    /// memory for both approve and reject (the generic path is untouched).
    #[test]
    fn non_director_solo_approval_still_writes_learned_memory() {
        use crate::repos::core::memories;
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);
        let id = create_pending_review(&pool, &persona_id, &execution_id);

        update_status(&pool, &id, ManualReviewStatus::Approved, None).unwrap();

        let mems = memories::get_by_persona(&pool, &persona_id, None).unwrap();
        assert_eq!(mems.len(), 1, "generic learned-memory path must still fire");
        assert!(mems[0].title.starts_with("Human approved:"));
    }

    /// A note appended AFTER a resolution must land without touching the
    /// status — `update_status` cannot do it (it validates the transition, so
    /// an already-`Approved` row rejects a second call), and what needs saying
    /// then is exactly the thing that must not be lost: which part of the
    /// operator's decision could not be carried out.
    #[test]
    fn appending_a_reviewer_note_leaves_the_status_alone() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);
        let id = create_pending_review(&pool, &persona_id, &execution_id);

        // Appends onto an empty notes column without a leading separator.
        assert!(append_reviewer_note(&pool, &id, "first").unwrap());
        let r = get_by_id(&pool, &id).unwrap();
        assert_eq!(r.reviewer_notes.as_deref(), Some("first"));
        assert_eq!(r.status, ManualReviewStatus::Pending, "status untouched");

        // A second line is a NEW line, not a concatenation.
        assert!(append_reviewer_note(&pool, &id, "second").unwrap());
        assert_eq!(
            get_by_id(&pool, &id).unwrap().reviewer_notes.as_deref(),
            Some("first\nsecond")
        );

        // …and it still works after the row is terminal, which is the only
        // moment this function is actually called.
        update_status(&pool, &id, ManualReviewStatus::Approved, None).unwrap();
        assert!(append_reviewer_note(&pool, &id, "third").unwrap());
        let r = get_by_id(&pool, &id).unwrap();
        assert!(r.reviewer_notes.as_deref().unwrap().ends_with("third"));
        assert_eq!(r.status, ManualReviewStatus::Approved);

        // Nothing to say is not a write.
        assert!(!append_reviewer_note(&pool, &id, "   ").unwrap());
        assert!(!append_reviewer_note(&pool, "nonexistent", "x").unwrap());
    }

    /// 71c28238: a row the GC closed is recognisable as expired, never as a
    /// decision, in both spellings the writer uses - and a decided row is not.
    #[test]
    fn a_gc_closed_review_reads_as_expired_not_decided() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);
        let bare = create_pending_review(&pool, &persona_id, &execution_id);
        let noted = create_pending_review(&pool, &persona_id, &execution_id);
        assert!(append_reviewer_note(&pool, &noted, "looked at it once").unwrap());
        let decided = create_pending_review(&pool, &persona_id, &execution_id);
        update_status(
            &pool,
            &decided,
            ManualReviewStatus::Approved,
            Some("ship it".into()),
        )
        .unwrap();

        let cutoff = (chrono::Utc::now() + chrono::Duration::minutes(1)).to_rfc3339();
        let closed = gc_stale_pending(&pool, &cutoff).unwrap();
        assert_eq!(closed.len(), 2, "only the two pending rows age out");

        let bare = get_by_id(&pool, &bare).unwrap();
        assert_eq!(bare.status, ManualReviewStatus::Resolved);
        assert_eq!(bare.reviewer_notes.as_deref(), Some(GC_AUTO_RESOLVED_NOTE));
        assert!(is_gc_expired(bare.reviewer_notes.as_deref()));
        let noted = get_by_id(&pool, &noted).unwrap();
        assert!(noted
            .reviewer_notes
            .as_deref()
            .unwrap()
            .starts_with("looked at it once"));
        assert!(is_gc_expired(noted.reviewer_notes.as_deref()));
        let decided = get_by_id(&pool, &decided).unwrap();
        assert!(!is_gc_expired(decided.reviewer_notes.as_deref()));
        assert!(!is_gc_expired(None));
    }

    #[test]
    fn test_delete_all_reviews() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);

        for i in 0..2 {
            create(
                &pool,
                CreateManualReviewInput {
                    execution_id: execution_id.clone(),
                    persona_id: persona_id.clone(),
                    title: format!("Review {i}"),
                    description: None,
                    severity: None,
                    context_data: None,
                    suggested_actions: None,
                    use_case_id: None,
                    assignment_id: None,
                    step_id: None,
                },
            )
            .unwrap();
        }
        assert_eq!(get_pending_count(&pool, None).unwrap(), 2);

        let n = delete_all(&pool).unwrap();
        assert_eq!(n, 2);
        assert_eq!(get_pending_count(&pool, None).unwrap(), 0);
    }

    /// A review raised outside any run (e60) round-trips through every reader
    /// that used to assume a run: the typed read, the lists, the learning loop
    /// on resolution and the stale-review sweep.
    #[test]
    fn an_unanchored_review_reads_resolves_and_ages_out_with_no_run() {
        let pool = init_test_db().unwrap();
        let (persona_id, _execution_id) = setup_persona_and_execution(&pool);
        let review = create_unanchored(
            &pool,
            UnanchoredReviewInput {
                persona_id: &persona_id,
                title: "Ship the report?",
                description: Some("screenshots attached"),
                severity: "high",
                context_data: Some(r#"{"reportId":"rep-1"}"#),
            },
        )
        .unwrap();
        assert_eq!(review.execution_id, None);
        assert_eq!(review.severity, "high");
        assert_eq!(review.status, ManualReviewStatus::Pending);
        assert_eq!(
            review.context_data.as_deref(),
            Some(r#"{"reportId":"rep-1"}"#)
        );
        assert_eq!(get_by_persona(&pool, &persona_id, None).unwrap().len(), 1);
        assert_eq!(get_all(&pool, Some("pending")).unwrap().len(), 1);

        // Resolution writes the learned memory with no source run.
        update_status(&pool, &review.id, ManualReviewStatus::Approved, None).unwrap();
        assert_eq!(
            get_by_id(&pool, &review.id).unwrap().status,
            ManualReviewStatus::Approved
        );

        // A second one ages out through the sweep, which used to read
        // `execution_id` as a String and would have failed the whole batch.
        let stale = create_unanchored(
            &pool,
            UnanchoredReviewInput {
                persona_id: &persona_id,
                title: "Nobody answered",
                description: None,
                severity: "info",
                context_data: None,
            },
        )
        .unwrap();
        let resolved = gc_stale_pending(
            &pool,
            &(chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339(),
        )
        .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, stale.id);
        assert_eq!(resolved[0].execution_id, None);
    }
    #[test]
    fn a_linked_report_id_is_read_only_from_json_that_names_one() {
        assert_eq!(
            linked_report_id(Some(r#"{"reportId":"rep-1","other":2}"#)).as_deref(),
            Some("rep-1")
        );
        assert_eq!(
            linked_report_id(Some("free text mentioning reportId")),
            None
        );
        assert_eq!(linked_report_id(Some(r#"{"source":"director"}"#)), None);
        assert_eq!(linked_report_id(Some(r#"{"reportId":"  "}"#)), None);
        assert_eq!(linked_report_id(Some(r#"{"reportId":7}"#)), None);
        assert_eq!(linked_report_id(None), None);
    }

    #[test]
    fn a_review_is_found_by_the_report_it_links_to() {
        let pool = init_test_db().unwrap();
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);
        create_pending_review(&pool, &persona_id, &execution_id);
        let linked = create_unanchored(
            &pool,
            UnanchoredReviewInput {
                persona_id: &persona_id,
                title: "Ship?",
                description: None,
                severity: "info",
                context_data: Some(r#"{"reportId":"rep-9"}"#),
            },
        )
        .unwrap();
        assert_eq!(
            find_by_report_id(&pool, "rep-9").unwrap().map(|r| r.id),
            Some(linked.id)
        );
        assert!(find_by_report_id(&pool, "rep-1").unwrap().is_none());
    }

    fn pending_review(pool: &DbPool, notes_seed: Option<&str>) -> String {
        let (persona_id, execution_id) = setup_persona_and_execution(pool);
        let review = create(
            pool,
            CreateManualReviewInput {
                execution_id,
                persona_id,
                title: "Returning review".into(),
                description: None,
                severity: None,
                context_data: None,
                suggested_actions: None,
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            },
        )
        .unwrap();
        if let Some(n) = notes_seed {
            append_reviewer_note(pool, &review.id, n).unwrap();
        }
        review.id
    }

    #[test]
    fn update_status_returning_matches_a_later_read() {
        let pool = init_test_db().unwrap();
        let id = pending_review(&pool, None);

        let (review, _) = update_status_returning(
            &pool,
            &id,
            ManualReviewStatus::Approved,
            Some("ship it".into()),
        )
        .unwrap();
        assert_eq!(review.status, ManualReviewStatus::Approved);
        assert!(review.resolved_at.is_some());
        assert_eq!(review.reviewer_notes.as_deref(), Some("ship it"));

        let read = get_by_id(&pool, &id).unwrap();
        assert_eq!(
            serde_json::to_value(&review).unwrap(),
            serde_json::to_value(&read).unwrap()
        );
    }

    #[test]
    fn update_status_returning_none_notes_keep_existing_notes() {
        let pool = init_test_db().unwrap();
        let id = pending_review(&pool, Some("earlier note"));
        let before = get_by_id(&pool, &id).unwrap().reviewer_notes;
        assert!(before.is_some());

        let (review, _) =
            update_status_returning(&pool, &id, ManualReviewStatus::Rejected, None).unwrap();
        assert_eq!(review.reviewer_notes, before);
    }

    #[test]
    fn update_status_returning_lost_cas_is_err_without_a_review() {
        let pool = init_test_db().unwrap();
        let id = pending_review(&pool, None);
        update_status_returning(&pool, &id, ManualReviewStatus::Approved, None).unwrap();

        let second = update_status_returning(&pool, &id, ManualReviewStatus::Rejected, None);
        assert!(matches!(second, Err(AppError::Validation(_))));
        assert_eq!(
            get_by_id(&pool, &id).unwrap().status,
            ManualReviewStatus::Approved
        );
    }

    /// Seed a team assignment and park it in `status`.
    fn assignment_in_status(
        pool: &DbPool,
        persona_id: &str,
        status: &str,
    ) -> Result<String, AppError> {
        use crate::models::{
            CreateTeamAssignmentInput, CreateTeamAssignmentStepInput, CreateTeamInput,
        };
        use crate::repos::{orchestration::team_assignments, resources::teams};
        let team = teams::create(
            pool,
            CreateTeamInput {
                name: "Gate Squad".into(),
                project_id: None,
                parent_team_id: None,
                description: None,
                canvas_data: None,
                team_config: None,
                icon: None,
                color: None,
                enabled: Some(true),
            },
        )?;
        let assignment = team_assignments::create(
            pool,
            CreateTeamAssignmentInput {
                team_id: team.id,
                title: "Held on review".into(),
                goal: "Wait for a human".into(),
                match_strategy: None,
                max_parallel_steps: None,
                source: None,
                companion_op_id: None,
                goal_id: None,
                steps: vec![CreateTeamAssignmentStepInput {
                    title: "Implement".into(),
                    description: None,
                    assigned_persona_id: Some(persona_id.to_string()),
                    assigned_use_case_id: None,
                    depends_on_indices: None,
                }],
            },
        )?;
        let updated = pool.get()?.execute(
            "UPDATE team_assignments SET status = ?1 WHERE id = ?2",
            params![status, assignment.id],
        )?;
        if updated != 1 {
            return Err(AppError::Internal(format!(
                "seed: parked {updated} assignments, expected 1"
            )));
        }
        Ok(assignment.id)
    }

    fn review_linked_to(
        pool: &DbPool,
        persona_id: &str,
        execution_id: &str,
        assignment_id: Option<&str>,
    ) -> Result<String, AppError> {
        Ok(create(
            pool,
            CreateManualReviewInput {
                execution_id: execution_id.to_string(),
                persona_id: persona_id.to_string(),
                title: "Gate review".into(),
                description: None,
                severity: None,
                context_data: None,
                suggested_actions: None,
                use_case_id: None,
                assignment_id: assignment_id.map(str::to_string),
                step_id: None,
            },
        )?
        .id)
    }

    /// Operator "Delete all" must not delete the one row that can resume a
    /// held team assignment (a pending review linked to an `awaiting_review`
    /// assignment). Everything else still goes, so it deletes a subset of what
    /// `delete_all` did and names every deleted row for the audit fan-out.
    #[test]
    fn bulk_delete_keeps_pending_gate_of_held_assignment() -> Result<(), AppError> {
        let pool = init_test_db()?;
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);
        let held = assignment_in_status(&pool, &persona_id, "awaiting_review")?;
        let finished = assignment_in_status(&pool, &persona_id, "done")?;

        let gate = review_linked_to(&pool, &persona_id, &execution_id, Some(&held))?;
        let decided = review_linked_to(&pool, &persona_id, &execution_id, Some(&held))?;
        update_status(&pool, &decided, ManualReviewStatus::Approved, None)?;
        let stale_link = review_linked_to(&pool, &persona_id, &execution_id, Some(&finished))?;
        let advisory = review_linked_to(&pool, &persona_id, &execution_id, None)?;

        let outcome = delete_all_except_held_gates(&pool)?;

        assert_eq!(outcome.kept_held_gates, 1);
        let mut deleted: Vec<String> = outcome.deleted.iter().map(|r| r.id.clone()).collect();
        deleted.sort();
        let mut expected = vec![decided, stale_link, advisory];
        expected.sort();
        assert_eq!(deleted, expected);
        assert_eq!(get_by_id(&pool, &gate)?.status, ManualReviewStatus::Pending);
        assert_eq!(get_pending_count(&pool, None)?, 1);
        Ok(())
    }

    /// The stale-review sweep must not age out the gate of a held team
    /// assignment: the flip is raw SQL, so nothing would resume the assignment.
    /// An equally old advisory review (or one linked to a finished assignment)
    /// still ages out, and once the held assignment finishes, so does its gate.
    #[test]
    fn gc_sweep_keeps_pending_gate_of_held_assignment() -> Result<(), AppError> {
        let pool = init_test_db()?;
        let (persona_id, execution_id) = setup_persona_and_execution(&pool);
        let held = assignment_in_status(&pool, &persona_id, "awaiting_review")?;
        let paused = assignment_in_status(&pool, &persona_id, "paused")?;
        let finished = assignment_in_status(&pool, &persona_id, "done")?;

        let gate = review_linked_to(&pool, &persona_id, &execution_id, Some(&held))?;
        let paused_gate = review_linked_to(&pool, &persona_id, &execution_id, Some(&paused))?;
        let stale_link = review_linked_to(&pool, &persona_id, &execution_id, Some(&finished))?;
        let advisory = review_linked_to(&pool, &persona_id, &execution_id, None)?;

        let cutoff = (chrono::Utc::now() + chrono::Duration::minutes(1)).to_rfc3339();
        let mut swept: Vec<String> = gc_stale_pending(&pool, &cutoff)?
            .into_iter()
            .map(|r| r.id)
            .collect();
        swept.sort();
        let mut expected = vec![stale_link.clone(), advisory.clone()];
        expected.sort();
        assert_eq!(swept, expected, "the returned rows are the flipped rows");
        assert_eq!(get_by_id(&pool, &gate)?.status, ManualReviewStatus::Pending);
        assert_eq!(
            get_by_id(&pool, &paused_gate)?.status,
            ManualReviewStatus::Pending
        );
        assert_eq!(
            get_by_id(&pool, &advisory)?.status,
            ManualReviewStatus::Resolved
        );

        // The held assignment finishes: its old gate now ages out like any other.
        let moved = pool.get()?.execute(
            "UPDATE team_assignments SET status = 'done' WHERE id = ?1",
            params![held],
        )?;
        assert_eq!(moved, 1);
        let swept: Vec<String> = gc_stale_pending(&pool, &cutoff)?
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(swept, vec![gate.clone()]);
        assert_eq!(
            get_by_id(&pool, &gate)?.status,
            ManualReviewStatus::Resolved
        );
        Ok(())
    }
}
