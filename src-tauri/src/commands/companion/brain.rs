//! Brain Viewer commands — read-only inspector for what Athena
//! remembers, plus targeted delete for episodes.
//!
//! Generic shape: `(kind, id?)` dispatches to the right backing store.
//! - episode      → `companion_node` rows + on-disk markdown body
//! - doctrine     → `companion_node` rows + on-disk source doc, re-extract
//!   the matching H2 section by anchor
//! - identity     → `~/.personas/companion-brain/identity.md`
//! - constitution → `~/.personas/companion-brain/constitution.md`
//!
//! Phase 5 will add `semantic`, `procedural`, and `reflection` kinds when
//! those tiers exist; until then the dispatch returns a clear error.

use std::sync::Arc;

use rusqlite::params;
use serde::Serialize;
use tauri::State;
use ts_rs::TS;

use crate::companion::brain::backlog;
use crate::companion::brain::cycle_report;
use crate::companion::brain::decisions;
use crate::companion::brain::doctrine;
use crate::companion::brain::episodic;
use crate::companion::brain::goals;
use crate::companion::brain::health;
use crate::companion::brain::identity;
use crate::companion::brain::identity_seed;
use crate::companion::brain::procedural::{self, ProceduralScope};
use crate::companion::brain::quarantine;
use crate::companion::brain::reflection;
use crate::companion::brain::rituals;
use crate::companion::brain::semantic::{self, FactScope};
use crate::companion::disk;
use crate::error::AppError;
use crate::ipc_auth;
use crate::AppState;

/// One row in the list view. Keep it small — the detail call fetches
/// full content lazily.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrainListItem {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub preview: String,
    pub meta: String,
    pub deletable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrainDetail {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub meta: String,
    pub deletable: bool,
}

#[tauri::command]
pub fn companion_list_brain_items(
    state: State<'_, Arc<AppState>>,
    kind: String,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    ipc_auth::require_auth_sync(&state)?;
    list_brain_items_impl(&state, &kind, limit, offset)
}

/// Per-kind `SELECT COUNT(*)` for the Brain Viewer type picker.
///
/// The picker used to fire 13 parallel list IPCs and discard every row; a
/// later count command still called `list_brain_items_impl` and took `.len()`,
/// which materialized those dumps (episodes: LIMIT 200 + a file-head read per
/// row on the IPC thread). Counts are now one SQL COUNT per kind — no row
/// hydration, no disk I/O except identity/constitution (a single exists()
/// check). Kinds that error count as 0, matching the picker's silent-catch.
#[tauri::command]
pub fn companion_count_brain_items(
    state: State<'_, Arc<AppState>>,
    kinds: Vec<String>,
) -> Result<std::collections::HashMap<String, i64>, AppError> {
    ipc_auth::require_auth_sync(&state)?;
    let mut out = std::collections::HashMap::with_capacity(kinds.len());
    for kind in kinds {
        let count = count_brain_kind(&state, &kind).unwrap_or(0);
        out.insert(kind, count);
    }
    Ok(out)
}

/// Hard cap on a single list page. Historical per-kind dumps (200/500) sit at
/// or below this; a caller that omits `limit` still gets that historical cap
/// rather than the whole table.
const LIST_MAX: u32 = 500;

fn resolve_page(limit: Option<u32>, offset: Option<u32>, default_cap: u32) -> (u32, u32) {
    (
        limit.unwrap_or(default_cap).clamp(1, LIST_MAX),
        offset.unwrap_or(0),
    )
}

fn count_nodes(state: &State<'_, Arc<AppState>>, kind: &str) -> Result<i64, AppError> {
    let conn = state.user_db.get()?;
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM companion_node WHERE kind = ?1",
        params![kind],
        |r| r.get(0),
    )?)
}

fn count_brain_kind(state: &State<'_, Arc<AppState>>, kind: &str) -> Result<i64, AppError> {
    if let Some(rest) = kind.strip_prefix("fact") {
        let scope = match rest {
            "" => None,
            ":user" => Some(FactScope::User),
            ":project" => Some(FactScope::Project),
            ":world" => Some(FactScope::World),
            _ => return Ok(0),
        };
        return count_facts(state, scope);
    }
    if let Some(rest) = kind.strip_prefix("procedural") {
        let scope = match rest {
            "" => None,
            ":chat" => Some(ProceduralScope::Chat),
            ":action" => Some(ProceduralScope::Action),
            ":memory" => Some(ProceduralScope::Memory),
            ":build" => Some(ProceduralScope::Build),
            _ => return Ok(0),
        };
        return count_procedurals(state, scope);
    }
    if kind == "goal" || kind.starts_with("goal:") {
        return count_goals(state, kind.strip_prefix("goal:"));
    }
    if kind == "ritual" || kind.starts_with("ritual:") {
        return count_rituals(state, kind.strip_prefix("ritual:"));
    }
    if kind == "backlog" || kind.starts_with("backlog:") {
        return count_backlog(state, kind.strip_prefix("backlog:"));
    }
    match kind {
        "episode" => count_nodes(state, "episode"),
        "doctrine" => count_nodes(state, "doctrine"),
        "reflection" => count_nodes(state, "reflection"),
        "design_decision" => {
            let conn = state.user_db.get()?;
            Ok(
                conn.query_row("SELECT COUNT(*) FROM companion_design_decision", [], |r| {
                    r.get(0)
                })?,
            )
        }
        "identity" => Ok(single_file_count("identity.md")),
        "constitution" => Ok(single_file_count("constitution.md")),
        _ => Ok(0),
    }
}

fn single_file_count(filename: &str) -> i64 {
    i64::from(
        disk::brain_root()
            .ok()
            .map(|r| r.join(filename).exists())
            .unwrap_or(false),
    )
}

fn count_facts(
    state: &State<'_, Arc<AppState>>,
    scope: Option<FactScope>,
) -> Result<i64, AppError> {
    let conn = state.user_db.get()?;
    // Matches `list_facts(..., include_superseded=true)`: no importance filter.
    Ok(match scope {
        Some(s) => conn.query_row(
            "SELECT COUNT(*) FROM companion_fact f
             JOIN companion_node n ON n.id = f.id
             WHERE n.kind = 'fact' AND f.scope = ?1",
            params![s.as_str()],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM companion_fact f
             JOIN companion_node n ON n.id = f.id
             WHERE n.kind = 'fact'",
            [],
            |r| r.get(0),
        )?,
    })
}

fn count_procedurals(
    state: &State<'_, Arc<AppState>>,
    scope: Option<ProceduralScope>,
) -> Result<i64, AppError> {
    let conn = state.user_db.get()?;
    Ok(match scope {
        Some(s) => conn.query_row(
            "SELECT COUNT(*) FROM companion_procedural p
             JOIN companion_node n ON n.id = p.id
             WHERE n.kind = 'procedural' AND p.scope = ?1",
            params![s.as_str()],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM companion_procedural p
             JOIN companion_node n ON n.id = p.id
             WHERE n.kind = 'procedural'",
            [],
            |r| r.get(0),
        )?,
    })
}

fn count_goals(
    state: &State<'_, Arc<AppState>>,
    status_filter: Option<&str>,
) -> Result<i64, AppError> {
    let status = match status_filter {
        Some(s) => Some(goals::GoalStatus::parse(s)?),
        None => None,
    };
    let conn = state.user_db.get()?;
    Ok(match status {
        Some(s) => conn.query_row(
            "SELECT COUNT(*) FROM companion_goal g
             JOIN companion_node n ON n.id = g.id
             WHERE g.status = ?1",
            params![s.as_str()],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM companion_goal g
             JOIN companion_node n ON n.id = g.id",
            [],
            |r| r.get(0),
        )?,
    })
}

fn count_rituals(
    state: &State<'_, Arc<AppState>>,
    kind_filter: Option<&str>,
) -> Result<i64, AppError> {
    let kind = match kind_filter {
        Some(s) => Some(rituals::RitualKind::parse(s)?),
        None => None,
    };
    let conn = state.user_db.get()?;
    // Matches `list_rituals(..., active_only=false)`.
    Ok(match kind {
        Some(k) => conn.query_row(
            "SELECT COUNT(*) FROM companion_ritual r
             JOIN companion_node n ON n.id = r.id
             WHERE r.kind = ?1",
            params![k.as_str()],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM companion_ritual r
             JOIN companion_node n ON n.id = r.id",
            [],
            |r| r.get(0),
        )?,
    })
}

fn count_backlog(
    state: &State<'_, Arc<AppState>>,
    kind_filter: Option<&str>,
) -> Result<i64, AppError> {
    let kind = match kind_filter {
        Some(s) => Some(backlog::BacklogKind::parse(s)?),
        None => None,
    };
    let conn = state.user_db.get()?;
    // Matches `list_items(..., pending_only=false)`.
    Ok(match kind {
        Some(k) => conn.query_row(
            "SELECT COUNT(*) FROM companion_backlog_item WHERE kind = ?1",
            params![k.as_str()],
            |r| r.get(0),
        )?,
        None => conn.query_row("SELECT COUNT(*) FROM companion_backlog_item", [], |r| {
            r.get(0)
        })?,
    })
}

fn list_brain_items_impl(
    state: &State<'_, Arc<AppState>>,
    kind: &str,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    // Recognize scoped fact kinds: `fact:user`, `fact:project`, `fact:world`,
    // and bare `fact` (= all scopes flattened). The viewer renders one
    // scope per row group, so we keep the dispatch shape generic.
    if let Some(rest) = kind.strip_prefix("fact") {
        let scope = match rest {
            "" => None,
            ":user" => Some(FactScope::User),
            ":project" => Some(FactScope::Project),
            ":world" => Some(FactScope::World),
            other => {
                return Err(AppError::Internal(format!(
                    "brain kind `fact{other}` — unknown scope (use fact, fact:user, fact:project, fact:world)"
                )))
            }
        };
        return list_facts(state, scope, limit, offset);
    }
    // Phase D scoped kinds.
    if let Some(rest) = kind.strip_prefix("procedural") {
        let scope = match rest {
            "" => None,
            ":chat" => Some(ProceduralScope::Chat),
            ":action" => Some(ProceduralScope::Action),
            ":memory" => Some(ProceduralScope::Memory),
            ":build" => Some(ProceduralScope::Build),
            other => {
                return Err(AppError::Internal(format!(
                    "brain kind `procedural{other}` — unknown scope"
                )))
            }
        };
        return list_procedurals(state, scope, limit, offset);
    }
    if kind == "goal" || kind.starts_with("goal:") {
        let status_filter = kind.strip_prefix("goal:");
        return list_goals(state, status_filter, limit, offset);
    }
    if kind == "ritual" || kind.starts_with("ritual:") {
        let kind_filter = kind.strip_prefix("ritual:");
        return list_rituals(state, kind_filter, limit, offset);
    }
    if kind == "backlog" || kind.starts_with("backlog:") {
        let kind_filter = kind.strip_prefix("backlog:");
        return list_backlog(state, kind_filter, limit, offset);
    }
    match kind {
        "episode" => list_episodes(state, limit, offset),
        "doctrine" => list_doctrine(state, limit, offset),
        "reflection" => list_reflections(state, limit, offset),
        "design_decision" => list_design_decisions(state, limit, offset),
        "identity" => Ok(single_file_list(
            "identity",
            "Identity",
            "Live self-model — evolves over time",
            disk::brain_root().ok().map(|r| r.join("identity.md")),
        )),
        "constitution" => Ok(single_file_list(
            "constitution",
            "Constitution",
            "Static character — Athena's voice + provenance contract",
            disk::brain_root().ok().map(|r| r.join("constitution.md")),
        )),
        other => Err(AppError::Internal(format!(
            "brain kind `{other}` not yet supported"
        ))),
    }
}

#[tauri::command]
pub fn companion_get_brain_item(
    state: State<'_, Arc<AppState>>,
    kind: String,
    id: String,
) -> Result<BrainDetail, AppError> {
    ipc_auth::require_auth_sync(&state)?;
    if kind == "fact" || kind.starts_with("fact:") {
        return get_fact_detail(&state, &id);
    }
    if kind == "procedural" || kind.starts_with("procedural:") {
        return get_procedural_detail(&state, &id);
    }
    if kind == "goal" || kind.starts_with("goal:") {
        return get_goal_detail(&state, &id);
    }
    if kind == "ritual" || kind.starts_with("ritual:") {
        return get_ritual_detail(&state, &id);
    }
    if kind == "backlog" || kind.starts_with("backlog:") {
        return get_backlog_detail(&state, &id);
    }
    match kind.as_str() {
        "episode" => get_episode(&state, &id),
        "cycle_report" => get_cycle_report(&state, &id),
        "doctrine" => get_doctrine(&state, &id),
        "reflection" => get_reflection(&state, &id),
        "design_decision" => get_design_decision(&state, &id),
        "identity" => read_brain_file("identity", "Identity", "identity.md"),
        "constitution" => read_brain_file("constitution", "Constitution", "constitution.md"),
        other => Err(AppError::Internal(format!(
            "brain kind `{other}` not yet supported"
        ))),
    }
}

/// Index every episode markdown file that has no `companion_node` row.
///
/// The manual door onto [`episodic::reconcile_orphaned_episodes`]. The sleep
/// cycle calls the same function on every run, so this exists for the operator
/// who wants the recovery NOW rather than at the next cycle -- and for the one
/// who wants to see the count.
///
/// Async over `spawn_blocking`: the pass walks the whole episode tree (14,816
/// files when this was written) and a sync command doing that would block the
/// IPC worker for the length of the walk.
#[tauri::command]
pub async fn companion_reconcile_episodes(
    state: State<'_, Arc<AppState>>,
) -> Result<episodic::ReconcileReport, AppError> {
    ipc_auth::require_auth_sync(&state)?;
    let pool = state.user_db.clone();
    // The handle is BOUND, not discarded: a panic inside the walk arrives as
    // `JoinError` and is reported to the caller as a failed reconcile, rather
    // than as a task that vanished while the command waited on nothing.
    let handle =
        tauri::async_runtime::spawn_blocking(move || episodic::reconcile_orphaned_episodes(&pool));
    handle
        .await
        .map_err(|e| AppError::Internal(format!("reconcile task join: {e}")))?
}

/// Move test-fixture residue out of the brain folder (never deletes).
///
/// `dry_run = true` only reports what would move: paths, the index rows that
/// point at them, the reason each matched, counts per reason. `false` moves the
/// files into `<brain>/_quarantine-<date>/` with a manifest and removes their
/// index and search rows in one transaction. The matchers are exact fixture
/// strings from this repo's own tests; see `brain::quarantine`.
#[tauri::command]
pub async fn companion_quarantine_brain_residue(
    state: State<'_, Arc<AppState>>,
    dry_run: bool,
) -> Result<quarantine::QuarantineReport, AppError> {
    ipc_auth::require_auth_sync(&state)?;
    let pool = state.user_db.clone();
    let handle =
        tauri::async_runtime::spawn_blocking(move || quarantine::quarantine(&pool, dry_run));
    handle
        .await
        .map_err(|e| AppError::Internal(format!("quarantine task join: {e}")))?
}

/// Draft an identity update from the facts Athena has stored about the operator
/// and file it as ONE pending `update_identity` approval. On demand only; it
/// writes nothing to identity.md (the approval executor does, on approval) and
/// files nothing when a pending update already exists or nothing is supported.
#[tauri::command]
pub async fn companion_seed_identity(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
) -> Result<identity_seed::IdentitySeedReport, AppError> {
    use tauri::Emitter;
    ipc_auth::require_auth_sync(&state)?;
    let pool = state.user_db.clone();
    let llm = crate::companion::brain::sleep_cycle::MeteredLegs { pool: &pool };
    let (report, created) = identity_seed::seed_identity(&pool, &llm).await?;
    if let Some(created) = created {
        if let Err(e) = app.emit(
            crate::engine::event_registry::event_name::COMPANION_APPROVALS,
            vec![created],
        ) {
            tracing::warn!(error = %e, "identity seed: approvals event emit failed");
        }
    }
    Ok(report)
}

#[tauri::command]
pub fn companion_delete_brain_item(
    state: State<'_, Arc<AppState>>,
    kind: String,
    id: String,
) -> Result<(), AppError> {
    ipc_auth::require_auth_sync(&state)?;
    if kind == "fact" || kind.starts_with("fact:") {
        return semantic::delete_fact(&state.user_db, &id);
    }
    if kind == "procedural" || kind.starts_with("procedural:") {
        return procedural::delete_rule(&state.user_db, &id);
    }
    if kind == "goal" || kind.starts_with("goal:") {
        return goals::delete_goal(&state.user_db, &id);
    }
    if kind == "ritual" || kind.starts_with("ritual:") {
        return rituals::delete_ritual(&state.user_db, &id);
    }
    // Backlog items are append-only — `done`/`dropped` is the resolution path.
    // Surface a clear error rather than silently failing on an unsupported kind.
    if kind == "backlog" || kind.starts_with("backlog:") {
        return Err(AppError::Internal(
            "backlog items are append-only — resolve them via `resolve_backlog_item` instead"
                .into(),
        ));
    }
    match kind.as_str() {
        "episode" => delete_episode(&state, &id),
        "doctrine" | "identity" | "constitution" | "design_decision" => Err(AppError::Internal(
            format!("`{kind}` items are not deletable from the viewer"),
        )),
        other => Err(AppError::Internal(format!(
            "brain kind `{other}` not yet supported"
        ))),
    }
}

/// User-as-editor-of-record (F1): overwrite identity.md with the user's directly
/// edited markdown (BrainViewer Edit affordance). Backs up the prior version and
/// returns the backup file name. Deliberately bypasses the anchored-diff
/// machinery — the user owns this file and may rewrite it wholesale.
#[tauri::command]
pub fn companion_save_identity(
    state: State<'_, Arc<AppState>>,
    content: String,
) -> Result<String, AppError> {
    ipc_auth::require_auth_sync(&state)?;
    identity::write_full(&content)
}

/// "That's wrong" correction loop (F4): the user marks one identity bullet as
/// wrong. Records a correction episode (the highest-value profile signal — it
/// feeds Athena's "What I've gotten wrong" self-model) and proposes a one-click
/// `RemoveBullet` `update_identity` approval to drop the claim.
#[tauri::command]
pub fn companion_correct_identity_claim(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    section: String,
    bullet: String,
) -> Result<(), AppError> {
    ipc_auth::require_auth_sync(&state)?;
    let section = section.trim();
    let bullet = bullet.trim();
    if section.is_empty() || bullet.is_empty() {
        return Err(AppError::Validation(
            "correct_identity_claim: `section` and `bullet` are required".into(),
        ));
    }
    // 1. Correction episode — durable record of what Athena got wrong.
    let note = format!(
        "[identity correction] Michal marked a claim wrong and asked to remove it from \"{section}\": \"{bullet}\""
    );
    if let Err(e) = crate::companion::brain::episodic::append_episode(
        &state.user_db,
        crate::companion::session::DEFAULT_SESSION_ID,
        crate::companion::brain::episodic::EpisodeRole::System,
        &note,
    ) {
        tracing::warn!(error = %e, "correct_identity_claim: episode append failed");
    }
    // 2. Propose the one-click removal (approval-gated like any identity write).
    let diff = serde_json::json!({
        "section": section,
        "op": "remove",
        "anchor_text": bullet,
        "rationale": "Michal marked this claim about himself as wrong"
    });
    crate::companion::brain::profile_synthesis::propose_identity_update(
        &state.user_db,
        &app,
        &[diff],
        "You marked a claim about you as wrong — approve to remove it from your profile.",
    )
}

// ── episodes ────────────────────────────────────────────────────────────

fn list_episodes(
    state: &State<'_, Arc<AppState>>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    let (limit, offset) = resolve_page(limit, offset, 200);
    let conn = state.user_db.get()?;
    let mut stmt = conn.prepare(
        "SELECT id, file_path, body_excerpt, created_at
         FROM companion_node
         WHERE kind = 'episode'
         ORDER BY created_at DESC
         LIMIT ?1 OFFSET ?2",
    )?;
    let rows = stmt
        .query_map(params![limit, offset], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let root = disk::brain_root().ok();
    let mut out = Vec::with_capacity(rows.len());
    for (id, rel_path, excerpt, created_at) in rows {
        // Pull the role from disk frontmatter so the row label is
        // accurate even if older rows pre-date a body_excerpt write.
        // Head-only read: this loop used to read_to_string up to 200 FULL
        // episode bodies (long chat turns) inside a sync IPC command on
        // every viewer open — hundreds of ms of blocking I/O for one
        // frontmatter line that always sits in the first few bytes.
        let role = root
            .as_ref()
            .and_then(|r| read_file_head(&r.join(&rel_path), 512))
            .as_deref()
            .map(role_from_frontmatter)
            .unwrap_or_else(|| "episode".to_string());
        out.push(BrainListItem {
            id,
            kind: "episode".into(),
            title: role.clone(),
            preview: excerpt.lines().take(2).collect::<Vec<_>>().join(" "),
            meta: created_at,
            deletable: true,
        });
    }
    Ok(out)
}

/// Read at most `max_bytes` from the start of a file (lossy UTF-8). Enough
/// for frontmatter extraction without materializing whole episode bodies.
fn read_file_head(path: &std::path::Path, max_bytes: usize) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; max_bytes];
    let n = file.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn get_episode(state: &State<'_, Arc<AppState>>, id: &str) -> Result<BrainDetail, AppError> {
    let conn = state.user_db.get()?;
    let (file_path, created_at): (String, String) = conn.query_row(
        "SELECT file_path, created_at FROM companion_node
         WHERE kind = 'episode' AND id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let root = disk::brain_root()?;
    let full = std::fs::read_to_string(root.join(&file_path))
        .unwrap_or_else(|_| format!("(file unreadable: {file_path})"));
    let role = role_from_frontmatter(&full);
    let body = body_after_frontmatter(&full);
    Ok(BrainDetail {
        id: id.to_string(),
        kind: "episode".into(),
        title: role,
        content: body,
        meta: created_at,
        deletable: true,
    })
}

fn delete_episode(state: &State<'_, Arc<AppState>>, id: &str) -> Result<(), AppError> {
    let conn = state.user_db.get()?;
    // Pull file_path so we can also remove the disk markdown — keeps the
    // user's mental model clean ("delete means delete").
    let file_path: Option<String> = conn
        .query_row(
            "SELECT file_path FROM companion_node WHERE kind = 'episode' AND id = ?1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .ok();

    // Remove the on-disk markdown FIRST. That file holds the full episode body —
    // potentially sensitive conversation content — and erasing it is the entire
    // reason a user deletes an episode. If the file is locked or unwritable we
    // bail *before* touching the DB, so the episode stays fully intact and
    // retryable rather than vanishing from the viewer while an orphaned copy
    // lingers on disk (silently breaking the "delete means delete" contract).
    if let Some(rel) = &file_path {
        let root = disk::brain_root()?;
        match std::fs::remove_file(root.join(rel)) {
            Ok(()) => {}
            // Already gone — the user's goal (no on-disk copy) is satisfied, so
            // treat a missing file as success and continue to drop the DB rows.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                // Sentry/log breadcrumb so a surviving copy is debuggable. The
                // returned error surfaces to the Brain Viewer so the user learns
                // the episode was NOT deleted (instead of a false success).
                tracing::error!(
                    episode = %id,
                    file = %rel,
                    error = %e,
                    "delete_episode: on-disk markdown could not be removed; aborting delete to avoid orphaning sensitive content"
                );
                return Err(AppError::Internal(format!(
                    "Couldn't delete this episode — its saved file is locked or unwritable ({e}). \
                     Nothing was removed; close anything using it and try again."
                )));
            }
        }
    }

    // Vector, keyword and node rows go together or not at all. The keyword row
    // used to be skipped, leaving the deleted episode's full text searchable
    // in the index.
    episodic::purge_nodes(&conn, &[id.to_string()])?;
    Ok(())
}

// ── doctrine ────────────────────────────────────────────────────────────

fn list_doctrine(
    state: &State<'_, Arc<AppState>>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    let (limit, offset) = resolve_page(limit, offset, LIST_MAX);
    let conn = state.user_db.get()?;
    let mut stmt = conn.prepare(
        "SELECT id, file_path, body_excerpt, created_at
         FROM companion_node
         WHERE kind = 'doctrine'
         ORDER BY file_path
         LIMIT ?1 OFFSET ?2",
    )?;
    let rows = stmt
        .query_map(params![limit, offset], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (id, file_path, excerpt, created_at) in rows {
        let (path_part, anchor) = file_path
            .split_once('#')
            .map(|(p, a)| (p.to_string(), a.to_string()))
            .unwrap_or_else(|| (file_path.clone(), "intro".into()));
        out.push(BrainListItem {
            id,
            kind: "doctrine".into(),
            title: format!("{path_part}#{anchor}"),
            preview: excerpt.lines().take(2).collect::<Vec<_>>().join(" "),
            meta: created_at,
            deletable: false,
        });
    }
    Ok(out)
}

/// A sleep cycle's narrative report — the markdown a cycle writes about what
/// it did, stored as a `companion_node` of kind `cycle_report`.
///
/// Every cycle has written one since `finish_cycle` shipped, and `CycleSummary`
/// has carried its `report_node_id` all along, but no registered command
/// returned the body — so the prose was stored, indexed into `companion_fts`,
/// and unreadable from the app.
///
/// Accepts **either** id the caller has to hand: the report node's own
/// `cyr_…` id, or the `cyc_…` id of the cycle that wrote it (resolved through
/// `cycle_report::get`). The cycle list carries both, and making the caller
/// pick would be a trap for no gain.
///
/// The body comes off disk — the same source of truth `get_episode` reads —
/// falling back to the stored 500-char excerpt when the file is gone, so a
/// pruned brain still answers with what it has rather than an error.
fn get_cycle_report(state: &State<'_, Arc<AppState>>, id: &str) -> Result<BrainDetail, AppError> {
    let node_id = match cycle_report::get(&state.user_db, id)? {
        Some(summary) => summary.report_node_id.ok_or_else(|| {
            AppError::NotFound(format!("cycle {id} completed without a narrative report"))
        })?,
        // Not a cycle id — treat it as the report node's own id.
        None => id.to_string(),
    };

    let conn = state.user_db.get()?;
    let (file_path, body_excerpt, created_at): (String, Option<String>, String) = conn
        .query_row(
            "SELECT file_path, body_excerpt, created_at FROM companion_node
              WHERE kind = ?1 AND id = ?2",
            params![cycle_report::CYCLE_REPORT_KIND, node_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| AppError::NotFound(format!("no cycle report `{node_id}`")))?;

    let content = disk::brain_root()
        .ok()
        .and_then(|root| std::fs::read_to_string(root.join(&file_path)).ok())
        .map(|full| body_after_frontmatter(&full))
        .filter(|body| !body.trim().is_empty())
        .or(body_excerpt)
        .unwrap_or_default();

    Ok(BrainDetail {
        id: node_id,
        kind: cycle_report::CYCLE_REPORT_KIND.into(),
        title: "Sleep cycle report".into(),
        content,
        meta: created_at,
        deletable: false,
    })
}

fn get_doctrine(state: &State<'_, Arc<AppState>>, id: &str) -> Result<BrainDetail, AppError> {
    let conn = state.user_db.get()?;
    let (file_path, body_excerpt, created_at): (String, Option<String>, String) = conn.query_row(
        "SELECT file_path, body_excerpt, created_at FROM companion_node
             WHERE kind = 'doctrine' AND id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;

    // file_path is `<rel>#<anchor>` — re-extract the section content from
    // disk (or from the embedded fallback) so we render the actual chunk
    // content, not just the 500-char excerpt.
    let (rel_path, anchor) = file_path
        .split_once('#')
        .unwrap_or((file_path.as_str(), "intro"));

    let docs_root = doctrine::find_docs_root();
    let content = doctrine::read_curated_doc(rel_path, docs_root.as_deref())
        .and_then(|md| extract_section(&md, anchor))
        .unwrap_or_else(|| body_excerpt.unwrap_or_default());

    Ok(BrainDetail {
        id: id.to_string(),
        kind: "doctrine".into(),
        title: file_path,
        content,
        meta: created_at,
        deletable: false,
    })
}

// ── facts ───────────────────────────────────────────────────────────────

fn list_facts(
    state: &State<'_, Arc<AppState>>,
    scope: Option<FactScope>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    // Include superseded so the user can see history, but the row meta
    // marks them clearly. Cap is generous — facts are small.
    let (limit, offset) = resolve_page(limit, offset, 500);
    let facts = semantic::list_facts_page(&state.user_db, scope, true, limit, offset)?;
    let mut out = Vec::with_capacity(facts.len());
    for f in facts {
        let superseded = f.importance == 0;
        let conf_pct = (f.confidence * 100.0).round() as i32;
        let meta = if superseded {
            format!(
                "{scope}/{key} · superseded · conf {conf}% · updated {updated}",
                scope = f.scope,
                key = f.key,
                conf = conf_pct,
                updated = f.updated_at,
            )
        } else {
            format!(
                "{scope}/{key} · imp {imp} · conf {conf}% · {n} source(s) · updated {updated}",
                scope = f.scope,
                key = f.key,
                imp = f.importance,
                conf = conf_pct,
                n = f.sources.len(),
                updated = f.updated_at,
            )
        };
        out.push(BrainListItem {
            id: f.id,
            kind: format!("fact:{}", f.scope),
            title: f.key,
            preview: f.value.lines().take(2).collect::<Vec<_>>().join(" "),
            meta,
            deletable: true,
        });
    }
    Ok(out)
}

fn get_fact_detail(state: &State<'_, Arc<AppState>>, id: &str) -> Result<BrainDetail, AppError> {
    let f = semantic::get_fact(&state.user_db, id)?
        .ok_or_else(|| AppError::Internal(format!("fact `{id}` not found")))?;
    // Render the body to include the typed metadata above the value, so
    // the detail view doubles as an explanation surface — the user sees
    // *why* this fact exists (sources, importance, supersedes-chain).
    let conf_pct = (f.confidence * 100.0).round() as i32;
    let mut content = String::new();
    content.push_str(&format!(
        "**Scope:** {scope} &nbsp;·&nbsp; **Key:** `{key}`\n\n",
        scope = f.scope,
        key = f.key,
    ));
    if f.importance == 0 {
        content.push_str(
            "> _Superseded — kept for historical record but no longer wins retrieval._\n\n",
        );
    }
    content.push_str(&format!(
        "**Importance:** {imp}/5 &nbsp;·&nbsp; **Confidence:** {conf}%\n\n",
        imp = f.importance,
        conf = conf_pct,
    ));
    if !f.sources.is_empty() {
        content.push_str("**Sources:** ");
        let pairs: Vec<String> = f.sources.iter().map(|s| format!("`{s}`")).collect();
        content.push_str(&pairs.join(", "));
        content.push_str("\n\n");
    }
    if let Some(s) = &f.supersedes_id {
        content.push_str(&format!("**Supersedes:** `{s}`\n\n"));
    }
    if let Some(c) = &f.contradicts_id {
        content.push_str(&format!("**Contradicts:** `{c}`\n\n"));
    }
    content.push_str("---\n\n");
    content.push_str(&f.value);
    let conf_pct_meta = (f.confidence * 100.0).round() as i32;
    let meta = format!(
        "{scope}/{key} · imp {imp} · conf {conf}% · {n} source(s)",
        scope = f.scope,
        key = f.key,
        imp = f.importance,
        conf = conf_pct_meta,
        n = f.sources.len(),
    );
    Ok(BrainDetail {
        id: f.id,
        kind: format!("fact:{}", f.scope),
        title: f.key,
        content,
        meta,
        deletable: true,
    })
}

// ── Phase D: procedurals / goals / rituals / backlog ───────────────────

fn list_procedurals(
    state: &State<'_, Arc<AppState>>,
    scope: Option<ProceduralScope>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    let (limit, offset) = resolve_page(limit, offset, 500);
    let rules = procedural::list_rules_page(&state.user_db, scope, true, limit, offset)?;
    Ok(rules
        .into_iter()
        .map(|r| {
            let superseded = r.importance == 0;
            let conf_pct = (r.confidence * 100.0).round() as i32;
            let meta = if superseded {
                format!(
                    "{scope}/{trigger} · superseded · conf {conf}% · updated {updated}",
                    scope = r.scope,
                    trigger = r.trigger,
                    conf = conf_pct,
                    updated = r.updated_at,
                )
            } else {
                format!(
                    "{scope} · imp {imp} · conf {conf}% · {n} source(s) · updated {updated}",
                    scope = r.scope,
                    imp = r.importance,
                    conf = conf_pct,
                    n = r.sources.len(),
                    updated = r.updated_at,
                )
            };
            BrainListItem {
                id: r.id,
                kind: format!("procedural:{}", r.scope),
                title: r.trigger,
                preview: r.behavior.lines().take(2).collect::<Vec<_>>().join(" "),
                meta,
                deletable: true,
            }
        })
        .collect())
}

fn get_procedural_detail(
    state: &State<'_, Arc<AppState>>,
    id: &str,
) -> Result<BrainDetail, AppError> {
    let r = procedural::get_rule(&state.user_db, id)?
        .ok_or_else(|| AppError::Internal(format!("procedural `{id}` not found")))?;
    let conf_pct = (r.confidence * 100.0).round() as i32;
    let mut content = String::new();
    content.push_str(&format!(
        "**Scope:** {scope} &nbsp;·&nbsp; **Importance:** {imp}/5 &nbsp;·&nbsp; **Confidence:** {conf}%\n\n",
        scope = r.scope,
        imp = r.importance,
        conf = conf_pct,
    ));
    if r.importance == 0 {
        content.push_str("> _Superseded — kept for historical record._\n\n");
    }
    if !r.sources.is_empty() {
        content.push_str("**Sources:** ");
        let pairs: Vec<String> = r.sources.iter().map(|s| format!("`{s}`")).collect();
        content.push_str(&pairs.join(", "));
        content.push_str("\n\n");
    }
    if let Some(s) = &r.supersedes_id {
        content.push_str(&format!("**Supersedes:** `{s}`\n\n"));
    }
    content.push_str("---\n\n");
    content.push_str("**When:** ");
    content.push_str(&r.trigger);
    content.push_str("\n\n**Then:**\n\n");
    content.push_str(&r.behavior);
    Ok(BrainDetail {
        id: r.id,
        kind: format!("procedural:{}", r.scope),
        title: r.trigger,
        content,
        meta: format!(
            "{scope} · imp {imp} · conf {conf}%",
            scope = r.scope,
            imp = r.importance,
            conf = conf_pct
        ),
        deletable: true,
    })
}

fn list_goals(
    state: &State<'_, Arc<AppState>>,
    status_filter: Option<&str>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    let status = match status_filter {
        Some(s) => Some(goals::GoalStatus::parse(s)?),
        None => None,
    };
    let (limit, offset) = resolve_page(limit, offset, 200);
    let rows = goals::list_goals_page(&state.user_db, status, limit, offset)?;
    Ok(rows
        .into_iter()
        .map(|g| BrainListItem {
            id: g.id,
            kind: format!("goal:{}", g.status),
            title: g.title,
            preview: g.description.lines().take(2).collect::<Vec<_>>().join(" "),
            meta: format!(
                "{status} · priority {p}{target} · updated {updated}",
                status = g.status,
                p = g.priority,
                target = g
                    .target_date
                    .map(|d| format!(" · target {d}"))
                    .unwrap_or_default(),
                updated = g.updated_at,
            ),
            deletable: true,
        })
        .collect())
}

fn get_goal_detail(state: &State<'_, Arc<AppState>>, id: &str) -> Result<BrainDetail, AppError> {
    let g = goals::get_goal(&state.user_db, id)?
        .ok_or_else(|| AppError::Internal(format!("goal `{id}` not found")))?;
    let mut content = String::new();
    content.push_str(&format!(
        "**Status:** {status} &nbsp;·&nbsp; **Priority:** {p}/5",
        status = g.status,
        p = g.priority,
    ));
    if let Some(td) = &g.target_date {
        content.push_str(&format!(" &nbsp;·&nbsp; **Target:** {td}"));
    }
    content.push_str("\n\n");
    if let Some(c) = &g.completed_at {
        content.push_str(&format!("**Completed:** {c}\n\n"));
    }
    if !g.sources.is_empty() {
        content.push_str("**Sources:** ");
        let pairs: Vec<String> = g.sources.iter().map(|s| format!("`{s}`")).collect();
        content.push_str(&pairs.join(", "));
        content.push_str("\n\n");
    }
    content.push_str("---\n\n");
    content.push_str(&g.description);
    Ok(BrainDetail {
        id: g.id,
        kind: format!("goal:{}", g.status),
        title: g.title,
        content,
        meta: format!("{} · priority {}", g.status, g.priority),
        deletable: true,
    })
}

fn list_rituals(
    state: &State<'_, Arc<AppState>>,
    kind_filter: Option<&str>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    let kind = match kind_filter {
        Some(s) => Some(rituals::RitualKind::parse(s)?),
        None => None,
    };
    let (limit, offset) = resolve_page(limit, offset, LIST_MAX);
    let rows = rituals::list_rituals_page(&state.user_db, kind, false, Some(limit), offset)?;
    Ok(rows
        .into_iter()
        .map(|r| BrainListItem {
            id: r.id,
            kind: format!("ritual:{}", r.kind),
            title: r.description.lines().next().unwrap_or("Ritual").to_string(),
            preview: r.schedule_json.chars().take(120).collect(),
            meta: format!(
                "{kind} · {state} · updated {updated}",
                kind = r.kind,
                state = if r.active { "active" } else { "paused" },
                updated = r.updated_at,
            ),
            deletable: true,
        })
        .collect())
}

fn get_ritual_detail(state: &State<'_, Arc<AppState>>, id: &str) -> Result<BrainDetail, AppError> {
    let r = rituals::get_ritual(&state.user_db, id)?
        .ok_or_else(|| AppError::Internal(format!("ritual `{id}` not found")))?;
    let mut content = String::new();
    content.push_str(&format!(
        "**Kind:** {kind} &nbsp;·&nbsp; **State:** {state}\n\n",
        kind = r.kind,
        state = if r.active { "active" } else { "paused" },
    ));
    if !r.sources.is_empty() {
        content.push_str("**Sources:** ");
        let pairs: Vec<String> = r.sources.iter().map(|s| format!("`{s}`")).collect();
        content.push_str(&pairs.join(", "));
        content.push_str("\n\n");
    }
    content.push_str("---\n\n");
    content.push_str(&r.description);
    content.push_str("\n\n## Schedule\n\n```json\n");
    content.push_str(&r.schedule_json);
    content.push_str("\n```\n");
    Ok(BrainDetail {
        id: r.id.clone(),
        kind: format!("ritual:{}", r.kind),
        title: r.description.lines().next().unwrap_or("Ritual").to_string(),
        content,
        meta: format!(
            "{} · {}",
            r.kind,
            if r.active { "active" } else { "paused" }
        ),
        deletable: true,
    })
}

fn list_backlog(
    state: &State<'_, Arc<AppState>>,
    kind_filter: Option<&str>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    let kind = match kind_filter {
        Some(s) => Some(backlog::BacklogKind::parse(s)?),
        None => None,
    };
    // Show resolved + pending; the viewer can sort, and the user wants
    // to audit "what did I drop / what did I finish".
    let (limit, offset) = resolve_page(limit, offset, 200);
    let rows = backlog::list_items_page(&state.user_db, kind, false, limit, offset)?;
    Ok(rows
        .into_iter()
        .map(|b| BrainListItem {
            id: b.id,
            kind: format!("backlog:{}", b.kind),
            title: b.summary.lines().next().unwrap_or("Backlog").to_string(),
            preview: b.summary.lines().take(2).collect::<Vec<_>>().join(" "),
            meta: format!(
                "{kind} · {status}{src} · created {created}",
                kind = b.kind,
                status = b.status,
                src = b
                    .source_episode_id
                    .map(|x| format!(" · from {x}"))
                    .unwrap_or_default(),
                created = b.created_at,
            ),
            // Deletion is via resolve_backlog_item, not the generic delete.
            deletable: false,
        })
        .collect())
}

fn get_backlog_detail(state: &State<'_, Arc<AppState>>, id: &str) -> Result<BrainDetail, AppError> {
    let b = backlog::get_item(&state.user_db, id)?
        .ok_or_else(|| AppError::Internal(format!("backlog `{id}` not found")))?;
    let mut content = String::new();
    content.push_str(&format!(
        "**Kind:** {kind} &nbsp;·&nbsp; **Status:** {status}\n\n",
        kind = b.kind,
        status = b.status,
    ));
    if let Some(src) = &b.source_episode_id {
        content.push_str(&format!("**From episode:** `{src}`\n\n"));
    }
    if let Some(resolved) = &b.resolved_at {
        content.push_str(&format!("**Resolved:** {resolved}\n\n"));
    }
    content.push_str("---\n\n");
    content.push_str(&b.summary);
    Ok(BrainDetail {
        id: b.id.clone(),
        kind: format!("backlog:{}", b.kind),
        title: b.summary.lines().next().unwrap_or("Backlog").to_string(),
        content,
        meta: format!("{} · {}", b.kind, b.status),
        deletable: false,
    })
}

// ── reflections ─────────────────────────────────────────────────────────

fn list_reflections(
    state: &State<'_, Arc<AppState>>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    let (limit, offset) = resolve_page(limit, offset, 100);
    let rows = reflection::list_reflections_page(&state.user_db, limit, offset)?;
    Ok(rows
        .into_iter()
        .map(|r| BrainListItem {
            id: r.id,
            kind: "reflection".into(),
            title: r
                .preview
                .lines()
                .next()
                .unwrap_or("Reflection")
                .chars()
                .take(80)
                .collect(),
            preview: r.preview.lines().take(3).collect::<Vec<_>>().join(" "),
            meta: r.created_at,
            // Reflections are append-only — they're a journal. Editing
            // would amount to rewriting history. Keep them immutable.
            deletable: false,
        })
        .collect())
}

fn get_reflection(state: &State<'_, Arc<AppState>>, id: &str) -> Result<BrainDetail, AppError> {
    let r = reflection::read_reflection(&state.user_db, id)?;
    Ok(BrainDetail {
        id: r.id,
        kind: "reflection".into(),
        title: r
            .body
            .lines()
            .next()
            .unwrap_or("Reflection")
            .chars()
            .take(80)
            .collect(),
        content: r.body,
        meta: r.created_at,
        deletable: false,
    })
}

// ── identity / constitution (single-file kinds) ─────────────────────────

fn single_file_list(
    kind: &str,
    title: &str,
    preview: &str,
    path: Option<std::path::PathBuf>,
) -> Vec<BrainListItem> {
    let exists = path.as_ref().map(|p| p.exists()).unwrap_or(false);
    if !exists {
        return Vec::new();
    }
    let meta = path
        .as_ref()
        .and_then(|p| p.metadata().ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| chrono::DateTime::from_timestamp(d.as_secs() as i64, 0))
        })
        .flatten()
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default();
    vec![BrainListItem {
        id: kind.to_string(),
        kind: kind.to_string(),
        title: title.to_string(),
        preview: preview.to_string(),
        meta,
        deletable: false,
    }]
}

fn read_brain_file(kind: &str, title: &str, filename: &str) -> Result<BrainDetail, AppError> {
    let root = disk::brain_root()?;
    let path = root.join(filename);
    let content = std::fs::read_to_string(&path)
        .map_err(|e| AppError::Internal(format!("read {filename}: {e}")))?;
    let modified = path
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| chrono::DateTime::from_timestamp(d.as_secs() as i64, 0))
        })
        .flatten()
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default();
    Ok(BrainDetail {
        id: kind.to_string(),
        kind: kind.to_string(),
        title: title.to_string(),
        content,
        meta: modified,
        deletable: false,
    })
}

// ── helpers ─────────────────────────────────────────────────────────────

fn role_from_frontmatter(md: &str) -> String {
    if let Some(after) = md.strip_prefix("---\n") {
        if let Some(end) = after.find("\n---") {
            for line in after[..end].lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("role:") {
                    return rest.trim().to_string();
                }
            }
        }
    }
    "episode".to_string()
}

fn body_after_frontmatter(md: &str) -> String {
    if let Some(after) = md.strip_prefix("---\n") {
        if let Some(end) = after.find("\n---") {
            return after[end + 4..].trim_start().to_string();
        }
    }
    md.to_string()
}

fn extract_section(md: &str, anchor: &str) -> Option<String> {
    let mut current_anchor = "intro".to_string();
    let mut buf: Vec<&str> = Vec::new();

    for line in md.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            if current_anchor == anchor {
                return Some(buf.join("\n"));
            }
            current_anchor = slugify(rest.trim());
            buf.clear();
            buf.push(line);
        } else {
            buf.push(line);
        }
    }
    if current_anchor == anchor {
        return Some(buf.join("\n"));
    }
    None
}

// ── design decisions ────────────────────────────────────────────────────

fn list_design_decisions(
    state: &State<'_, Arc<AppState>>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<Vec<BrainListItem>, AppError> {
    // Reuse the brain::decisions list path — same caps as the
    // standalone Decisions panel (cap-200 for the viewer pane).
    let (limit, offset) = resolve_page(limit, offset, 200);
    let rows = decisions::list_recent_page(&state.user_db, limit, offset)?;
    Ok(rows
        .into_iter()
        .map(|d| {
            let preview = if d.choice.chars().count() > 80 {
                let trimmed: String = d.choice.chars().take(79).collect();
                format!("{trimmed}\u{2026}")
            } else {
                d.choice.clone()
            };
            let meta = match (
                d.persona_context.as_deref(),
                d.decision_timestamp.as_deref(),
            ) {
                (Some(ctx), Some(ts)) => format!("{ctx} · {ts}"),
                (Some(ctx), None) => ctx.to_string(),
                (None, Some(ts)) => ts.to_string(),
                (None, None) => d.created_at.clone(),
            };
            BrainListItem {
                id: d.id,
                kind: "design_decision".into(),
                title: d.label,
                preview,
                meta,
                deletable: false,
            }
        })
        .collect())
}

fn get_design_decision(
    state: &State<'_, Arc<AppState>>,
    id: &str,
) -> Result<BrainDetail, AppError> {
    let conn = state.user_db.get()?;
    let row = conn
        .query_row(
            "SELECT id, session_id, persona_context, label, choice, rationale,
                    decision_timestamp, created_at
             FROM companion_design_decision WHERE id = ?1",
            params![id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                ))
            },
        )
        .map_err(|e| AppError::Internal(format!("design decision `{id}` not found — {e}")))?;
    let (
        row_id,
        session_id,
        persona_context,
        label,
        choice,
        rationale,
        decision_timestamp,
        created_at,
    ) = row;
    let meta = match (persona_context.as_deref(), decision_timestamp.as_deref()) {
        (Some(ctx), Some(ts)) => format!("{ctx} · {ts} · session {session_id}"),
        (Some(ctx), None) => format!("{ctx} · session {session_id}"),
        (None, Some(ts)) => format!("{ts} · session {session_id}"),
        (None, None) => format!("{created_at} · session {session_id}"),
    };
    let content = format!("## Choice\n\n{choice}\n\n## Rationale\n\n{rationale}\n");
    Ok(BrainDetail {
        id: row_id,
        kind: "design_decision".into(),
        title: label,
        content,
        meta,
        deletable: false,
    })
}

// ============================================================================
// Vector backfill
// ============================================================================

/// Outcome of one [`companion_reembed_missing`] pass.
#[derive(Debug, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct ReembedResult {
    /// Nodes that now hold a vector under the currently loaded model.
    pub embedded: u32,
    /// Nodes that needed one and could not get one (no readable body, no
    /// excerpt, or the embedder refused the text).
    pub skipped: u32,
    /// `false` when this build has no embedder (the `ml` feature is off) or
    /// the embedding manager failed to initialise. The call is a clean no-op
    /// in that case — never an error, so the UI can render an honest
    /// "unavailable on this build" instead of a failure toast.
    pub available: bool,
}

/// Re-embed every brain node that has no vector or whose vector was recorded
/// under a different embedding model.
///
/// Semantic recall only ever indexed memory at write time, so anything that
/// arrived another way — a portability import, a restored brain directory, a
/// write made while the embedder was unavailable — carried text and no vector
/// forever. On top of that, a change of embedding model made
/// `apply_model_guard` discard the old vectors from every recall while telling
/// the log to "re-embed the brain", which nothing could do. This command is
/// that missing repair, and it is safe to run at any time: it clears each
/// node's prior vector before writing the new one, so a second run finds
/// nothing left to do.
#[tauri::command]
pub async fn companion_reembed_missing(
    state: State<'_, Arc<AppState>>,
) -> Result<ReembedResult, AppError> {
    ipc_auth::require_auth(&state).await?;
    reembed_missing_internal(&state).await
}

/// Body of [`companion_reembed_missing`], split out so the portability import
/// can fire the same backfill in the background without going through IPC.
pub async fn reembed_missing_internal(state: &Arc<AppState>) -> Result<ReembedResult, AppError> {
    #[cfg(feature = "ml")]
    {
        let Some(embedder) = state.embedding_manager.as_ref() else {
            return Ok(ReembedResult {
                embedded: 0,
                skipped: 0,
                available: false,
            });
        };
        let counts =
            crate::companion::brain::embeddings::reembed_missing(&state.user_db, embedder).await?;
        Ok(ReembedResult {
            embedded: counts.embedded,
            skipped: counts.skipped,
            available: true,
        })
    }
    #[cfg(not(feature = "ml"))]
    {
        let _ = state;
        Ok(ReembedResult {
            embedded: 0,
            skipped: 0,
            available: false,
        })
    }
}

fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "section".into()
    } else {
        out
    }
}

/// One-shot diagnostic for the brain's recall pipeline.
///
/// Answers the question the Brain Viewer could never answer: recall came back
/// empty — is the brain cold, is the embedder dark, did consolidation never
/// run, or is this simply a `lite` build with no vector lane? Every one of
/// those looked identical from the UI, and each has a different fix.
///
/// Async over `spawn_blocking` because the report runs eight counting queries;
/// a sync command would run them on the IPC worker thread.
#[tauri::command]
pub async fn companion_brain_health(
    state: State<'_, Arc<AppState>>,
) -> Result<health::BrainHealth, AppError> {
    ipc_auth::require_auth_sync(&state)?;
    let pool = state.user_db.clone();
    // The embedder is the one input the report cannot probe for itself, and it
    // only exists on an `ml` build.
    #[cfg(feature = "ml")]
    let embedder_loaded = state.embedding_manager.is_some();
    #[cfg(not(feature = "ml"))]
    let embedder_loaded = false;

    tauri::async_runtime::spawn_blocking(move || health::run(&pool, embedder_loaded))
        .await
        .map_err(|e| AppError::Internal(format!("brain health task join failed: {e}")))
}
