//! The standup's app-facing operations: one function per verb, each taking the
//! `AppHandle`, so the Tauri commands (`commands/companion/standup.rs`) and the
//! terminal client's HTTP doors (`local_http::standup`) are both one-call
//! adapters over the same code. Database work runs on a blocking thread; every
//! write emits `standup://updated` (`StandupUpdatedPayload`).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use personas_core::events::{event_name, StandupUpdatedPayload};
use tauri::{AppHandle, Emitter, Manager};

use crate::db::{DbPool, UserDbPool};
use crate::error::AppError;
use crate::AppState;

use super::model::{AwayRules, Standup, StandupEvent, StandupItemPatch};
use super::plan::{self, ProjectSeed};
use super::{arm, plan_import, report};

/// Tell every listener a revision moved. They re-read it with
/// `standup_current`; the standup never rides on the event.
pub fn emit_updated(app: &AppHandle, standup_id: &str) {
    let payload = StandupUpdatedPayload {
        standup_id: standup_id.to_string(),
    };
    if let Err(e) = app.emit(event_name::STANDUP_UPDATED, payload) {
        tracing::warn!(standup_id, error = %e, "standup: updated event not emitted");
    }
}

fn pools(app: &AppHandle) -> (DbPool, UserDbPool) {
    let state = app.state::<Arc<AppState>>();
    (state.db.clone(), state.user_db.clone())
}

/// Run `f` over the two pools on a blocking thread (rusqlite never runs on
/// the IPC worker).
async fn blocking<T, F>(app: &AppHandle, what: &'static str, f: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: FnOnce(DbPool, UserDbPool) -> Result<T, AppError> + Send + 'static,
{
    let (db, user_db) = pools(app);
    tauri::async_runtime::spawn_blocking(move || f(db, user_db))
        .await
        .map_err(|e| AppError::Internal(format!("standup {what}: worker join failed: {e}")))?
}

/// The registered, switched-on projects a standup plans over.
pub fn project_seeds(db: &DbPool) -> Result<Vec<ProjectSeed>, AppError> {
    Ok(
        crate::db::repos::dev_tools::list_projects(db, Some("active"))?
            .into_iter()
            .filter(|p| p.enabled)
            .map(|p| ProjectSeed {
                id: p.id,
                name: p.name,
                root: p.root_path,
            })
            .collect(),
    )
}

/// Every registered project id, whatever its status or switch: the set a card
/// must name to stay on the plan (a switched-off project still exists).
fn existing_project_ids(db: &DbPool) -> Result<HashSet<String>, AppError> {
    Ok(crate::db::repos::dev_tools::list_projects(db, None)?
        .into_iter()
        .map(|p| p.id)
        .collect())
}

/// Drop the live draft's cards whose project was deleted. Returns the draft's
/// id when something was removed (the caller emits `standup://updated`).
fn prune_live_draft(db: &DbPool, user_db: &UserDbPool) -> Result<Option<String>, AppError> {
    let existing = existing_project_ids(db)?;
    Ok(plan::prune_live_draft(user_db, &existing)?.map(|s| s.id))
}

/// After a project is deleted: drop its card from the live draft and tell an
/// open Standup page, so the row leaves without a reload. Best-effort: the
/// delete already succeeded, so a failure here is logged, never returned.
pub async fn prune_deleted_projects(app: &AppHandle) {
    match blocking(app, "prune_deleted_projects", |db, user_db| {
        prune_live_draft(&db, &user_db)
    })
    .await
    {
        Ok(Some(id)) => emit_updated(app, &id),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(error = %e, "standup: deleted project's card not pruned from the live draft")
        }
    }
}

/// This device's id (v1 always plans for this device).
fn device_id(db: &DbPool) -> String {
    crate::cloud::sync::cursor::resolve_device_id(db)
}

static IMPORT_TRIED: AtomicBool = AtomicBool::new(false);

/// Import the terminal standup's newest `PLAN.json` as a draft revision, at
/// most once per process: on the first standup read after boot (current or
/// open, from the page or a door). An isolated instance (`PERSONAS_DATA_DIR`)
/// never imports the operator's terminal plan. Failures are logged; the read
/// goes on.
fn import_terminal_plan_once(db: &DbPool, user_db: &UserDbPool) -> Option<String> {
    if IMPORT_TRIED.swap(true, Ordering::SeqCst) {
        return None;
    }
    if crate::local_http::isolated_handshake_path().is_some() {
        return None;
    }
    let root = plan_import::default_root()?;
    let (file, mtime) = plan_import::newest_plan_file(&root)?;
    let result = project_seeds(db).and_then(|projects| {
        plan_import::import_file(
            user_db,
            &file,
            mtime,
            &device_id(db),
            chrono::Utc::now().timestamp_millis(),
            &projects,
        )
    });
    match result {
        Ok(Some(s)) => {
            tracing::info!(standup_id = %s.id, file = %file.display(), "standup: imported the terminal plan as a draft");
            Some(s.id)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(file = %file.display(), error = %e, "standup: terminal plan not imported");
            None
        }
    }
}

/// The revision whose ledger a live standup reports: an armed revision its
/// own, a draft amendment its ARMED parent's (the parent keeps running and
/// writing events until the draft is armed, so "since last" survives Amend).
fn reported_revision(user_db: &UserDbPool, s: &Standup) -> Result<Option<String>, AppError> {
    use super::model::StandupStatus;
    match s.status {
        StandupStatus::Armed => Ok(Some(s.id.clone())),
        StandupStatus::Draft => match s.parent_id.as_deref() {
            Some(parent) => Ok(plan::get(user_db, parent)?
                .filter(|p| p.status == StandupStatus::Armed)
                .map(|p| p.id)),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

/// Attach the live report (`report::build_live`) to a live revision. Only an
/// ended revision stores one; a live one is composed on read from the ledger,
/// the fleet and git. A failed build is logged and the standup is returned
/// without a report: the read never fails on it.
fn with_live_report(db: &DbPool, user_db: &UserDbPool, mut s: Standup) -> Standup {
    if s.report.is_some() {
        return s;
    }
    let built = reported_revision(user_db, &s).and_then(|id| {
        id.map(|id| report::build_live(user_db, db, &id))
            .transpose()
    });
    match built {
        Ok(report) => s.report = report,
        Err(e) => {
            tracing::warn!(standup_id = %s.id, error = %e, "standup: live report not built; read goes on without one")
        }
    }
    s
}

/// The live standup with its live report: the read behind `current`.
fn live_view(db: &DbPool, user_db: &UserDbPool) -> Result<Option<Standup>, AppError> {
    Ok(plan::current(user_db)?.map(|s| with_live_report(db, user_db, s)))
}

/// What the Standup page shows: the live standup, else the last ENDED
/// revision with its stored final report until the next open (operator
/// decision 2026-12-08), else nothing.
fn page_view(db: &DbPool, user_db: &UserDbPool) -> Result<Option<Standup>, AppError> {
    match live_view(db, user_db)? {
        Some(s) => Ok(Some(s)),
        None => plan::last_ended(user_db),
    }
}

/// The live standup (newest draft or armed revision), if any, carrying its
/// live report (see [`with_live_report`]). The terminal client's door: a
/// non-null answer is a standup it can still act on.
pub async fn current(app: &AppHandle) -> Result<Option<Standup>, AppError> {
    read_current(app, live_view).await
}

/// [`current`] for the Standup page (`standup_current`): when nothing is
/// live, the last ended revision with its final report, so ending a standup
/// leaves its report on the page until the next open.
pub async fn current_or_last_ended(app: &AppHandle) -> Result<Option<Standup>, AppError> {
    read_current(app, page_view).await
}

async fn read_current(
    app: &AppHandle,
    view: fn(&DbPool, &UserDbPool) -> Result<Option<Standup>, AppError>,
) -> Result<Option<Standup>, AppError> {
    let (imported, pruned, current) = blocking(app, "current", move |db, user_db| {
        let imported = import_terminal_plan_once(&db, &user_db);
        let pruned = prune_live_draft(&db, &user_db)?;
        Ok((imported, pruned, view(&db, &user_db)?))
    })
    .await?;
    if let Some(id) = imported.filter(|id| pruned.as_deref() != Some(id.as_str())) {
        emit_updated(app, &id);
    }
    if let Some(id) = pruned {
        emit_updated(app, &id);
    }
    Ok(current)
}

/// Open a standup: revision 1, the live draft, or revision n+1 of the armed
/// plan (`plan::open`). Cards of deleted projects leave either way: pruned
/// from a live draft, never carried into revision n+1.
pub async fn open(app: &AppHandle) -> Result<Standup, AppError> {
    let (imported, pruned, (s, created)) = blocking(app, "open", |db, user_db| {
        let imported = import_terminal_plan_once(&db, &user_db);
        let projects = project_seeds(&db)?;
        let existing = existing_project_ids(&db)?;
        let pruned = plan::prune_live_draft(&user_db, &existing)?.map(|s| s.id);
        let opened = plan::open(
            &user_db,
            &device_id(&db),
            chrono::Utc::now().timestamp_millis(),
            &projects,
            Some(&existing),
        )?;
        Ok((imported, pruned, opened))
    })
    .await?;
    if let Some(id) = imported.filter(|id| *id != s.id) {
        emit_updated(app, &id);
    }
    if created || pruned.as_deref() == Some(s.id.as_str()) {
        emit_updated(app, &s.id);
    }
    Ok(s)
}

/// Apply one item patch to a draft.
pub async fn update_item(
    app: &AppHandle,
    standup_id: &str,
    patch: StandupItemPatch,
) -> Result<Standup, AppError> {
    let id = standup_id.to_string();
    let s = blocking(app, "update_item", move |_db, user_db| {
        plan::patch_item(&user_db, &id, &patch)
    })
    .await?;
    emit_updated(app, &s.id);
    Ok(s)
}

/// Replace a draft's away rules.
pub async fn set_away_rules(
    app: &AppHandle,
    standup_id: &str,
    rules: AwayRules,
) -> Result<Standup, AppError> {
    let id = standup_id.to_string();
    let s = blocking(app, "set_away_rules", move |_db, user_db| {
        plan::set_away_rules(&user_db, &id, &rules)
    })
    .await?;
    emit_updated(app, &s.id);
    Ok(s)
}

/// Pass the go-gate (idempotent per revision). Refused items stay on the plan;
/// their reasons are `stop` events of the revision (`standup_events`).
pub async fn arm(app: &AppHandle, standup_id: &str) -> Result<Standup, AppError> {
    let out = arm::arm(app, standup_id).await?;
    if out.newly_armed {
        if !out.refused.is_empty() || !out.failed.is_empty() {
            tracing::info!(
                standup_id,
                refused = ?out.refused,
                failed = ?out.failed,
                "standup: armed with items not carried out"
            );
        }
        if let Some(parent) = out.standup.parent_id.as_deref() {
            emit_updated(app, parent);
        }
        emit_updated(app, &out.standup.id);
    }
    Ok(out.standup)
}

/// The body of [`end`]: end `id` (and, for a draft amendment, the armed
/// revision it amends), storing each one's final report. A draft amendment
/// writes no ledger of its own, so it stores its ARMED parent's report: the
/// ended draft is the newest ended revision, the one the page goes on showing
/// (`last_ended`), and it must carry what the standup produced. Returns the
/// ended `id` and every revision this call ended.
fn end_in(
    db: &DbPool,
    user_db: &UserDbPool,
    id: &str,
    now: i64,
) -> Result<(Standup, Vec<String>), AppError> {
    use super::model::StandupStatus;
    let s = plan::require(user_db, id)?;
    let mut targets = vec![s.clone()];
    if s.status == StandupStatus::Draft {
        if let Some(parent) = s
            .parent_id
            .as_deref()
            .map(|p| plan::get(user_db, p))
            .transpose()?
            .flatten()
        {
            if parent.status == StandupStatus::Armed {
                targets.push(parent);
            }
        }
    }
    let mut built: std::collections::HashMap<String, Option<super::model::StandupReport>> =
        std::collections::HashMap::new();
    let mut ended = Vec::new();
    for t in targets {
        if t.status == StandupStatus::Ended {
            continue;
        }
        let reported = reported_revision(user_db, &t)?.unwrap_or_else(|| t.id.clone());
        let report = built
            .entry(reported.clone())
            .or_insert_with(|| match report::build_with(user_db, db, &reported) {
                Ok(r) => Some(r),
                Err(e) => {
                    tracing::warn!(standup_id = %t.id, error = %e, "standup: report not built; ending without one");
                    None
                }
            });
        if plan::mark_ended(user_db, &t.id, now, report.as_ref())? {
            ended.push(t.id);
        }
    }
    Ok((plan::require(user_db, id)?, ended))
}

/// End a revision and store its final report. Ending a draft amendment also
/// ends the armed revision it amends: the standup as a whole is over.
pub async fn end(app: &AppHandle, standup_id: &str) -> Result<Standup, AppError> {
    let id = standup_id.to_string();
    let (s, ended) = blocking(app, "end", move |db, user_db| {
        end_in(&db, &user_db, &id, chrono::Utc::now().timestamp_millis())
    })
    .await?;
    for id in ended {
        emit_updated(app, &id);
    }
    Ok(s)
}

/// A revision's away acts, newest first.
pub async fn events(
    app: &AppHandle,
    standup_id: &str,
    limit: i32,
) -> Result<Vec<StandupEvent>, AppError> {
    let id = standup_id.to_string();
    blocking(app, "events", move |_db, user_db| {
        plan::list_events(&user_db, &id, limit)
    })
    .await
}

/// The title of an item's "Talk it through" conversation. Deterministic, so a
/// second click reuses the thread instead of opening another.
fn discuss_title(project_name: &str, item_id: &str) -> String {
    let short: String = item_id.trim_start_matches("sti_").chars().take(6).collect();
    format!("Standup: {project_name} ({short})")
}

/// The seed Athena's thread opens with: the project, what moved and the
/// directions on the card, as one self-contained assistant turn. The last line
/// names the card and its standup, which is what `standup_decide` takes to
/// write the agreed direction back.
fn discuss_seed(standup_id: &str, project_name: &str, item: &super::model::StandupItem) -> String {
    let mut text = format!("Let's talk through {project_name} for this standup.");
    if !item.evidence.trim().is_empty() {
        text.push_str(&format!("\n\nWhat moved: {}", item.evidence.trim()));
    }
    if !item.proposals.is_empty() {
        text.push_str("\n\nThe directions I proposed:");
        for p in &item.proposals {
            let mark = if p.recommended { " (my pick)" } else { "" };
            text.push_str(&format!("\n- {}{mark}: {}", p.text, p.rationale));
        }
    }
    if let Some(c) = item.chosen.as_deref() {
        text.push_str(&format!("\n\nOn the card now: {c}"));
    }
    text.push_str("\n\nTell me what you want this project to reach, and I'll put the agreed direction back on the card.");
    text.push_str(&format!("\n\n(card {} of standup {standup_id})", item.id));
    text
}

/// Open (or reuse) the Athena conversation bound to one item, the way the
/// forward-to-Athena flow opens a context-bound thread: its own `forwarded`
/// conversation (never the current one), seeded with the item's project,
/// evidence and proposals as an assistant turn. Returns the conversation id.
pub async fn discuss(app: &AppHandle, standup_id: &str, item_id: &str) -> Result<String, AppError> {
    let (sid, iid) = (standup_id.to_string(), item_id.to_string());
    blocking(app, "discuss", move |db, user_db| {
        let s = plan::require(&user_db, &sid)?;
        let item = s
            .plan
            .items
            .iter()
            .find(|i| i.id == iid)
            .ok_or_else(|| AppError::NotFound(format!("Standup item {iid} in {sid}")))?;
        let project_name = match item.project_id.as_deref() {
            Some(pid) => crate::db::repos::dev_tools::get_project_by_id(&db, pid)
                .map(|p| p.name)
                .unwrap_or_else(|_| pid.to_string()),
            None => "an agent change".to_string(),
        };
        let title = discuss_title(&project_name, &item.id);
        let existing = crate::companion::conversation::list(&user_db, false)?
            .into_iter()
            .find(|c| c.title.as_deref() == Some(title.as_str()));
        if let Some(c) = existing {
            return Ok(c.id);
        }
        let conv = crate::companion::conversation::create(&user_db, Some(&title), "forwarded")?;
        crate::companion::brain::episodic::append_episode(
            &user_db,
            &conv.id,
            crate::companion::brain::episodic::EpisodeRole::Assistant,
            &discuss_seed(&s.id, &project_name, item),
        )?;
        Ok(conv.id)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::model::{StandupEventKind, StandupItemState};

    fn seeds() -> Vec<ProjectSeed> {
        vec![ProjectSeed {
            id: "p1".into(),
            name: "alpha".into(),
            root: "C:/w/alpha".into(),
        }]
    }

    /// Open, accept the one card, arm, and park one ask on the armed revision.
    fn armed_with_a_parked_ask(user_db: &UserDbPool) -> Result<Standup, AppError> {
        let (s, _) = plan::open(user_db, "dev-1", 1_000, &seeds(), None)?;
        let s = plan::mutate_draft(user_db, &s.id, |s| {
            for i in s.plan.items.iter_mut() {
                i.state = StandupItemState::Accepted;
                i.chosen = Some("ship".into());
            }
            Ok(())
        })?;
        assert!(plan::claim_armed(user_db, &s.id, 2_000)?);
        report::append_event(
            user_db,
            &StandupEvent {
                id: report::new_event_id(),
                standup_id: s.id.clone(),
                at: 3_000,
                kind: StandupEventKind::AskParked,
                project_id: Some("p1".into()),
                summary: "Parked for you: drop_table (schema)".into(),
                detail: Some(serde_json::json!({
                    "options": ["Approve", "Reject"],
                    "resolve": { "kind": super::super::away_rules::RESOLVE_STANDUP },
                })),
            },
        )?;
        plan::require(user_db, &s.id)
    }

    fn parked_summaries(s: &Standup) -> Vec<String> {
        s.report
            .as_ref()
            .map(|r| {
                r.projects
                    .iter()
                    .flat_map(|p| p.parked.iter().map(|a| a.summary.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn the_live_read_of_an_armed_standup_carries_its_report() -> Result<(), AppError> {
        let (db, user_db) = (crate::db::init_test_db()?, crate::db::init_test_user_db()?);
        let armed = armed_with_a_parked_ask(&user_db)?;
        assert!(armed.report.is_none(), "nothing is stored while armed");

        let live = live_view(&db, &user_db)?.expect("armed standup is live");
        assert_eq!(live.id, armed.id);
        let report = live
            .report
            .as_ref()
            .expect("the live read builds the report");
        assert_eq!(report.since_ms, 2_000, "since the arm");
        assert_eq!(
            parked_summaries(&live),
            vec!["Parked for you: drop_table (schema)"]
        );
        Ok(())
    }

    #[test]
    fn a_draft_amendment_shows_its_armed_parents_report() -> Result<(), AppError> {
        let (db, user_db) = (crate::db::init_test_db()?, crate::db::init_test_user_db()?);
        let armed = armed_with_a_parked_ask(&user_db)?;
        let (draft, created) = plan::open(&user_db, "dev-1", 4_000, &seeds(), None)?;
        assert!(created);

        let live = live_view(&db, &user_db)?.expect("the draft is live");
        assert_eq!(live.id, draft.id);
        assert_eq!(live.parent_id.as_deref(), Some(armed.id.as_str()));
        assert_eq!(live.report.as_ref().map(|r| r.since_ms), Some(2_000));
        assert_eq!(
            parked_summaries(&live).len(),
            1,
            "the parent's ask still waits"
        );
        Ok(())
    }

    #[test]
    fn a_fresh_draft_has_no_report_and_a_failed_build_never_fails_the_read() -> Result<(), AppError>
    {
        let (db, user_db) = (crate::db::init_test_db()?, crate::db::init_test_user_db()?);
        let (draft, _) = plan::open(&user_db, "dev-1", 1_000, &seeds(), None)?;
        assert!(live_view(&db, &user_db)?.expect("live").report.is_none());

        // An armed revision whose ledger holds an unreadable row: the build
        // fails, the read still answers, without a report.
        assert!(plan::claim_armed(&user_db, &draft.id, 2_000)?);
        let changed = user_db.get()?.execute(
            "INSERT INTO companion_standup_event (id, standup_id, at, kind, project_id, summary, detail_json)
             VALUES ('sev_bad', ?1, 5, 'sweep', NULL, 's', 'not json')",
            rusqlite::params![draft.id],
        )?;
        assert_eq!(changed, 1);
        let live = live_view(&db, &user_db)?.expect("still live");
        assert_eq!(live.id, draft.id);
        assert!(live.report.is_none());
        Ok(())
    }

    #[test]
    fn an_ended_standup_stays_on_the_page_with_its_report_until_the_next_open(
    ) -> Result<(), AppError> {
        let (db, user_db) = (crate::db::init_test_db()?, crate::db::init_test_user_db()?);
        let armed = armed_with_a_parked_ask(&user_db)?;

        let (ended, which) = end_in(&db, &user_db, &armed.id, 5_000)?;
        assert_eq!(which, vec![armed.id.clone()]);
        assert_eq!(ended.status, super::super::model::StandupStatus::Ended);

        // The re-read after `standup://updated`: nothing is live, the page
        // still gets the ended revision with its final report.
        assert!(
            live_view(&db, &user_db)?.is_none(),
            "the terminal door: none live"
        );
        let shown = page_view(&db, &user_db)?.expect("the ended standup stays readable");
        assert_eq!(shown.id, armed.id);
        assert_eq!(shown.ended_at, Some(5_000));
        assert_eq!(
            parked_summaries(&shown),
            vec!["Parked for you: drop_table (schema)"]
        );

        // Opening a new standup replaces it.
        let (fresh, created) = plan::open(&user_db, "dev-1", 6_000, &seeds(), None)?;
        assert!(created);
        assert_eq!(fresh.revision, 1);
        assert_eq!(page_view(&db, &user_db)?.map(|s| s.id), Some(fresh.id));
        Ok(())
    }

    #[test]
    fn ending_a_draft_amendment_stores_the_armed_parents_report_on_both() -> Result<(), AppError> {
        let (db, user_db) = (crate::db::init_test_db()?, crate::db::init_test_user_db()?);
        let armed = armed_with_a_parked_ask(&user_db)?;
        let (draft, _) = plan::open(&user_db, "dev-1", 4_000, &seeds(), None)?;

        let (_, which) = end_in(&db, &user_db, &draft.id, 5_000)?;
        assert_eq!(which, vec![draft.id.clone(), armed.id.clone()]);
        let shown = page_view(&db, &user_db)?.expect("ended");
        assert_eq!(shown.id, draft.id, "the newest revision is the one shown");
        assert_eq!(shown.report.as_ref().map(|r| r.since_ms), Some(2_000));
        assert_eq!(parked_summaries(&shown).len(), 1);
        assert_eq!(
            plan::require(&user_db, &armed.id)?.report,
            shown.report,
            "one report for the standup"
        );
        Ok(())
    }

    #[test]
    fn discuss_title_is_stable_per_item() {
        assert_eq!(
            discuss_title("alpha", "sti_abcdef1234"),
            "Standup: alpha (abcdef)"
        );
        assert_eq!(
            discuss_title("alpha", "sti_abcdef1234"),
            discuss_title("alpha", "sti_abcdef1234")
        );
    }

    #[test]
    fn discuss_seed_carries_evidence_proposals_and_choice() {
        let mut item = plan::seed_item("p1", "d", 0);
        item.evidence = "last: a1 fix".into();
        item.proposals = vec![super::super::model::DirectionProposal {
            id: "a".into(),
            text: "Ship it".into(),
            rationale: "ready".into(),
            recommended: true,
        }];
        item.chosen = Some("Ship it".into());
        let seed = discuss_seed("stu_1", "alpha", &item);
        assert!(seed.contains("What moved: last: a1 fix"));
        assert!(seed.contains("- Ship it (my pick): ready"));
        assert!(seed.contains("On the card now: Ship it"));
        assert!(
            seed.ends_with(&format!("(card {} of standup stu_1)", item.id)),
            "the ids `standup_decide` writes back with close the seed: {seed}"
        );
    }
}
