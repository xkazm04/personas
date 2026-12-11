//! Quarantine for test-fixture residue in the real brain folder.
//!
//! Before the `PERSONAS_HOME` lock was shared (ce70473b51) and before
//! `disk::brain_root` refused the real home under test, Rust test runs wrote
//! their fixtures into the operator's own brain: `semantic/` facts whose whole
//! body is "something new", backlog items "check the deploy after lunch", an
//! `identity.md` reading "# Michal / - Ships on Fridays", a `dashboard.md` that
//! is the dashboard test's spec, and thousands of user episodes made of
//! nothing but the letter x.
//!
//! This module finds that residue and moves it aside. It is deliberately two
//! steps and deliberately conservative:
//!
//! * [`quarantine`] with `dry_run = true` only REPORTS: every path, the index
//!   rows that point at it, why it matched, and counts per reason.
//! * With `dry_run = false` it MOVES the matched files into
//!   `<brain_root>/_quarantine-<YYYYMMDD>/` (relative paths preserved, a
//!   manifest beside them) and removes the matching index and search rows in
//!   ONE transaction. It never deletes a file.
//!
//! ## What matches (and nothing else)
//!
//! Exact, whole-body fixture strings, each cited to the test that writes it:
//!
//! | Matcher | Where | Source |
//! |---|---|---|
//! | body is exactly `something new` | `semantic/**` | `sleep_cycle/tests.rs` (compress canned reply, key `new`) |
//! | body is exactly `a fact worth remembering for a while` | `semantic/**` | `consolidation.rs` tests, `seed_fact` |
//! | body is exactly `check the deploy after lunch` | `backlog/**` | `backlog.rs` tests, `a_promise` |
//! | whole file is `# Michal\n\n- Ships on Fridays` | `identity.md` | `commands/core/data_portability/tests.rs` (identity fixture) |
//! | whole file is `# Someone else\n\n- Prior beliefs` | `identity.md` | same file, the replace-prior-identity test |
//! | whole file is the `Ops` dashboard spec | `dashboard.md` | `dashboard.rs` tests, `spec(...)` with one empty `kpi_tile` |
//! | user episode whose body is 3+ of the letter `x` and nothing else | `episodes/**` | `sleep_cycle/tests.rs`, `append_episode(.. &"x".repeat(n))` |
//!
//! "Whole body" means after the frontmatter, trimmed: a real memory that merely
//! CONTAINS one of these strings does not match. The all-x rule needs three
//! characters so a user who typed one or two is never swept.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::params;
use serde::Serialize;
use ts_rs::TS;

use crate::companion::brain::{episodic, util};
use crate::companion::disk;
use crate::db::UserDbPool;
use crate::error::AppError;

/// Bodies the fact writers' tests leave in `semantic/`.
const FACT_FIXTURE_BODIES: &[&str] = &["something new", "a fact worth remembering for a while"];
/// Bodies the backlog tests leave in `backlog/`.
const BACKLOG_FIXTURE_BODIES: &[&str] = &["check the deploy after lunch"];
/// Whole-file `identity.md` fixtures.
const IDENTITY_FIXTURES: &[&str] = &[
    "# Michal\n\n- Ships on Fridays",
    "# Someone else\n\n- Prior beliefs",
];
/// Whole-file `dashboard.md` fixture (`dashboard.rs` tests: title Ops, one
/// empty kpi_tile).
const DASHBOARD_FIXTURE: &str = r#"{"title":"Ops","widgets":[{"kind":"kpi_tile","config":{}}]}"#;
/// Fewest x characters that count as the test's filler rather than a person.
const MIN_X_RUN: usize = 3;

/// Why a path matched.
pub const REASON_FACT_BODY: &str = "fixture fact body";
pub const REASON_BACKLOG_BODY: &str = "fixture backlog body";
pub const REASON_IDENTITY: &str = "fixture identity.md";
pub const REASON_DASHBOARD: &str = "fixture dashboard.md";
pub const REASON_ALL_X: &str = "user episode that is only the letter x";

/// One file that matched, with the index rows that point at it.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineMatch {
    /// Path relative to the brain root, forward slashes.
    pub path: String,
    pub reason: String,
    /// `companion_node` ids whose `file_path` is this file.
    pub index_row_ids: Vec<String>,
}

/// What a dry run found, or what an apply did.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineReport {
    pub dry_run: bool,
    pub matches: Vec<QuarantineMatch>,
    /// Matches per reason.
    #[ts(type = "Record<string, number>")]
    pub counts_by_reason: BTreeMap<String, u32>,
    #[ts(type = "number")]
    pub files_matched: u32,
    #[ts(type = "number")]
    pub index_rows_matched: u32,
    /// Apply only: files actually moved.
    #[ts(type = "number")]
    pub files_moved: u32,
    /// Apply only: `companion_node` rows removed (their search, vector and
    /// side-table rows go with them).
    #[ts(type = "number")]
    pub index_rows_removed: u32,
    /// Apply only: the folder the files went to, relative to the brain root.
    pub quarantine_dir: Option<String>,
    /// Apply only: the manifest file, relative to the brain root.
    pub manifest: Option<String>,
}

/// The one door. `dry_run = true` reports; `false` moves and un-indexes.
pub fn quarantine(pool: &UserDbPool, dry_run: bool) -> Result<QuarantineReport, AppError> {
    let root = checked_root()?;
    let found = scan(&root)?;
    let mut report = build_report(pool, found, dry_run)?;
    if dry_run || report.matches.is_empty() {
        return Ok(report);
    }
    apply(pool, &root, &mut report)?;
    Ok(report)
}

/// The brain root, canonicalised, refused unless it is plainly the brain folder.
///
/// A move is only as safe as the root it is rooted at: refuse an empty or
/// drive-root path, the home directory, and anything not named
/// `companion-brain`.
fn checked_root() -> Result<PathBuf, AppError> {
    let raw = disk::brain_root()?;
    let root = raw
        .canonicalize()
        .map_err(|e| AppError::Validation(format!("quarantine: brain root unreadable: {e}")))?;
    if root.parent().is_none() {
        return Err(AppError::Validation(
            "quarantine: refusing a drive root".into(),
        ));
    }
    if let Some(home) = dirs::home_dir().and_then(|h| h.canonicalize().ok()) {
        if root == home {
            return Err(AppError::Validation(
                "quarantine: refusing the home directory".into(),
            ));
        }
    }
    if root.file_name().and_then(|n| n.to_str()) != Some("companion-brain") {
        return Err(AppError::Validation(format!(
            "quarantine: {} is not a companion-brain folder",
            root.display()
        )));
    }
    Ok(root)
}

/// A file match before the index is consulted.
struct Found {
    rel: String,
    reason: &'static str,
}

fn rel_of(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// Walk the brain and classify every candidate file. Read-only.
fn scan(root: &Path) -> Result<Vec<Found>, AppError> {
    let mut out = Vec::new();

    for (name, fixtures, reason) in [
        ("identity.md", IDENTITY_FIXTURES, REASON_IDENTITY),
        ("dashboard.md", &[DASHBOARD_FIXTURE][..], REASON_DASHBOARD),
    ] {
        let path = root.join(name);
        if let Ok(text) = fs::read_to_string(&path) {
            if matches_whole_file(&text, fixtures) {
                out.push(Found {
                    rel: name.to_string(),
                    reason,
                });
            }
        }
    }

    for (dir, bodies, reason) in [
        ("semantic", FACT_FIXTURE_BODIES, REASON_FACT_BODY),
        ("backlog", BACKLOG_FIXTURE_BODIES, REASON_BACKLOG_BODY),
    ] {
        for path in md_files(&root.join(dir)) {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if matches_body(&text, bodies) {
                if let Some(rel) = rel_of(root, &path) {
                    out.push(Found { rel, reason });
                }
            }
        }
    }

    for path in md_files(&root.join("episodes")) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if is_all_x_user_episode(&text) {
            if let Some(rel) = rel_of(root, &path) {
                out.push(Found {
                    rel,
                    reason: REASON_ALL_X,
                });
            }
        }
    }

    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

/// Every `.md` file under `dir`, skipping soft-delete and quarantine folders.
fn md_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if name == "_deleted" || name.starts_with("_quarantine-") {
                    continue;
                }
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                out.push(path);
            }
        }
    }
    out
}

fn matches_whole_file(text: &str, fixtures: &[&str]) -> bool {
    let t = text.replace("\r\n", "\n");
    fixtures.iter().any(|f| t.trim() == *f)
}

fn matches_body(text: &str, bodies: &[&str]) -> bool {
    let body = util::body_after_frontmatter(&text.replace("\r\n", "\n"));
    let body = body.trim();
    bodies.iter().any(|b| body == *b)
}

fn is_all_x_user_episode(text: &str) -> bool {
    let Some((role, body)) = episodic::read_episode_role_and_body(text) else {
        return false;
    };
    if role != "user" {
        return false;
    }
    let body = body.trim();
    body.len() >= MIN_X_RUN && body.chars().all(|c| c == 'x')
}

fn build_report(
    pool: &UserDbPool,
    found: Vec<Found>,
    dry_run: bool,
) -> Result<QuarantineReport, AppError> {
    let conn = pool.get()?;
    let mut stmt = conn.prepare("SELECT id FROM companion_node WHERE file_path = ?1")?;
    let mut matches = Vec::with_capacity(found.len());
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut rows_total = 0u32;
    for f in found {
        let ids = stmt
            .query_map(params![f.rel], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows_total += ids.len() as u32;
        *counts.entry(f.reason.to_string()).or_insert(0) += 1;
        matches.push(QuarantineMatch {
            path: f.rel,
            reason: f.reason.to_string(),
            index_row_ids: ids,
        });
    }
    Ok(QuarantineReport {
        dry_run,
        files_matched: matches.len() as u32,
        index_rows_matched: rows_total,
        matches,
        counts_by_reason: counts,
        files_moved: 0,
        index_rows_removed: 0,
        quarantine_dir: None,
        manifest: None,
    })
}

/// The destination for `rel`, never overwriting an existing file.
fn free_destination(dest_dir: &Path, rel: &str) -> PathBuf {
    let base = dest_dir.join(rel);
    if !base.exists() {
        return base;
    }
    for n in 1.. {
        let mut name = base.as_os_str().to_os_string();
        name.push(format!(".{n}"));
        let cand = PathBuf::from(name);
        if !cand.exists() {
            return cand;
        }
    }
    base
}

fn apply(pool: &UserDbPool, root: &Path, report: &mut QuarantineReport) -> Result<(), AppError> {
    let now = chrono::Utc::now();
    let dir_name = format!("_quarantine-{}", now.format("%Y%m%d"));
    let dest_dir = root.join(&dir_name);
    fs::create_dir_all(&dest_dir)?;

    let mut moved: Vec<(&QuarantineMatch, PathBuf)> = Vec::new();
    for m in &report.matches {
        let src = root.join(&m.path);
        // Containment, checked on the real path: inside the root, and not the
        // root itself. A symlink or `..` that escapes is refused, not followed.
        let Ok(canon) = src.canonicalize() else {
            continue;
        };
        if canon == *root || !canon.starts_with(root) {
            return Err(AppError::Validation(format!(
                "quarantine: refusing {} - not inside the brain folder",
                m.path
            )));
        }
        let dest = free_destination(&dest_dir, &m.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&canon, &dest)?;
        moved.push((m, dest));
    }

    // Manifest first, so a crash after the moves still leaves the record.
    let manifest_name = format!("manifest-{}.json", now.format("%H%M%S"));
    let manifest = serde_json::json!({
        "movedAt": now.to_rfc3339(),
        "files": moved.iter().map(|(m, dest)| serde_json::json!({
            "from": m.path,
            "to": rel_of(root, dest),
            "reason": m.reason,
            "indexRowIds": m.index_row_ids,
        })).collect::<Vec<_>>(),
    });
    let manifest_path = dest_dir.join(&manifest_name);
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest)
            .map_err(|e| AppError::Internal(format!("quarantine manifest: {e}")))?,
    )?;

    let ids: Vec<String> = moved
        .iter()
        .flat_map(|(m, _)| m.index_row_ids.iter().cloned())
        .collect();
    let removed = if ids.is_empty() {
        0
    } else {
        let conn = pool.get()?;
        episodic::purge_nodes_and_side_rows(&conn, &ids)?
    };

    report.files_moved = moved.len() as u32;
    report.index_rows_removed = removed as u32;
    report.quarantine_dir = Some(dir_name.clone());
    report.manifest = Some(format!("{dir_name}/{manifest_name}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::brain::episodic::{append_episode, EpisodeRole};
    use crate::companion::brain::test_home::TestHome;
    use personas_db::PoolExt;

    fn write(rel: &str, text: &str) {
        let p = disk::brain_root().unwrap().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn fact_file(id: &str, body: &str) -> String {
        format!("---\nid: \"{id}\"\ntype: fact\nscope: world\nkey: \"k\"\n---\n\n{body}\n")
    }

    fn home() -> TestHome {
        let h = TestHome::new("quarantine");
        // `checked_root` insists on the production folder name.
        let _ = fs::create_dir_all(disk::brain_root().unwrap());
        h
    }

    fn scalar(pool: &UserDbPool, sql: &str) -> i64 {
        pool.conn("quarantine_test::scalar")
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn fixture_bodies_match_exactly_and_lookalikes_do_not() {
        let fact = |b: &str| matches_body(&fact_file("fact_1", b), FACT_FIXTURE_BODIES);
        assert!(fact("something new"));
        assert!(fact("a fact worth remembering for a while"));
        // A real-looking memory that merely contains the words is NOT matched.
        assert!(!fact("Michal has something new to say about the deploy"));
        assert!(!fact("something new in the release pipeline"));
        assert!(!fact("a fact worth remembering for a while longer"));
        assert!(!fact("new"));
        assert!(!fact("Prefers Zed over VS Code"));
    }

    #[test]
    fn whole_file_fixtures_do_not_match_a_real_identity() {
        assert!(matches_whole_file(
            "# Michal\n\n- Ships on Fridays\n",
            IDENTITY_FIXTURES
        ));
        assert!(matches_whole_file(
            "# Someone else\r\n\r\n- Prior beliefs\r\n",
            IDENTITY_FIXTURES
        ));
        // A real identity that happens to include the fixture line.
        assert!(!matches_whole_file(
            "# About Michal\n\n## How he works\n- Ships on Fridays\n- Likes Zed\n",
            IDENTITY_FIXTURES
        ));
        assert!(matches_whole_file(
            "{\"title\":\"Ops\",\"widgets\":[{\"kind\":\"kpi_tile\",\"config\":{}}]}",
            &[DASHBOARD_FIXTURE]
        ));
        assert!(!matches_whole_file(
            "{\"title\":\"Ops\",\"widgets\":[{\"kind\":\"kpi_tile\",\"config\":{\"m\":\"cost\"}}]}",
            &[DASHBOARD_FIXTURE]
        ));
    }

    #[test]
    fn only_user_episodes_of_three_or_more_x_match() {
        let ep = |role: &str, body: &str| {
            format!("---\nid: \"ep_1\"\nsession: \"default\"\nrole: {role}\ncreated: \"2026-08-01T10:00:00+00:00\"\n---\n\n{body}\n")
        };
        assert!(is_all_x_user_episode(&ep("user", &"x".repeat(1000))));
        assert!(is_all_x_user_episode(&ep("user", "xxx")));
        assert!(
            !is_all_x_user_episode(&ep("user", "xx")),
            "too short to be filler"
        );
        assert!(!is_all_x_user_episode(&ep("assistant", "xxxxxx")));
        assert!(!is_all_x_user_episode(&ep(
            "user",
            "xxxx and then a sentence"
        )));
        assert!(!is_all_x_user_episode(&ep("user", "xxxxyxxxx")));
        assert!(!is_all_x_user_episode(&ep("user", "XXXX")));
    }

    #[test]
    fn dry_run_reports_and_touches_nothing_and_apply_moves_and_unindexes() {
        let _home = home();
        let pool = crate::db::init_test_user_db().unwrap();

        // Residue: an all-x user episode (indexed through the real writer).
        let x_id = append_episode(&pool, "default", EpisodeRole::User, &"x".repeat(50)).unwrap();
        // Keepers: a real episode and a real-looking fact file.
        let keep_id =
            append_episode(&pool, "default", EpisodeRole::User, "deploy on Friday?").unwrap();
        write(
            "semantic/world/fact_real_k.md",
            &fact_file("fact_real", "something new about Fridays"),
        );
        // Residue with no index row: a fixture fact file and the fixture dashboard.
        write(
            "semantic/world/fact_fix_new.md",
            &fact_file("fact_fix", "something new"),
        );
        write(
            "backlog/self_promise/blog_fix.md",
            &fact_file("blog_fix", "check the deploy after lunch"),
        );
        write("dashboard.md", DASHBOARD_FIXTURE);
        write(
            "identity.md",
            "# About Michal\n\n- Ships on Fridays\n- real line\n",
        );

        let dry = quarantine(&pool, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.files_matched, 4, "{:?}", dry.matches);
        assert_eq!(dry.index_rows_matched, 1);
        assert_eq!(dry.counts_by_reason[REASON_ALL_X], 1);
        assert_eq!(dry.counts_by_reason[REASON_FACT_BODY], 1);
        assert_eq!(dry.counts_by_reason[REASON_BACKLOG_BODY], 1);
        assert_eq!(dry.counts_by_reason[REASON_DASHBOARD], 1);
        assert!(
            !dry.counts_by_reason.contains_key(REASON_IDENTITY),
            "real identity untouched"
        );
        let root = disk::brain_root().unwrap();
        assert!(root.join("dashboard.md").exists(), "dry run moves nothing");
        assert_eq!(
            scalar(
                &pool,
                &format!("SELECT COUNT(*) FROM companion_node WHERE id = '{x_id}'")
            ),
            1
        );

        let done = quarantine(&pool, false).unwrap();
        assert_eq!(done.files_moved, 4);
        assert_eq!(done.index_rows_removed, 1);
        let qdir = root.join(done.quarantine_dir.clone().unwrap());
        assert!(qdir.join("dashboard.md").is_file(), "moved, not deleted");
        assert!(
            qdir.join("semantic/world/fact_fix_new.md").is_file(),
            "relative path kept"
        );
        assert!(root.join(done.manifest.clone().unwrap()).is_file());
        assert!(!root.join("dashboard.md").exists());
        assert!(
            root.join("semantic/world/fact_real_k.md").is_file(),
            "lookalike stays"
        );
        assert!(root.join("identity.md").is_file());

        assert_eq!(
            scalar(
                &pool,
                &format!("SELECT COUNT(*) FROM companion_node WHERE id = '{x_id}'")
            ),
            0
        );
        assert_eq!(
            scalar(
                &pool,
                &format!("SELECT COUNT(*) FROM companion_fts WHERE node_id = '{x_id}'")
            ),
            0
        );
        assert_eq!(
            scalar(
                &pool,
                &format!("SELECT COUNT(*) FROM companion_node WHERE id = '{keep_id}'")
            ),
            1
        );
        assert_eq!(
            scalar(
                &pool,
                &format!("SELECT COUNT(*) FROM companion_fts WHERE node_id = '{keep_id}'")
            ),
            1
        );

        // Idempotent: the quarantine folder itself is never rescanned.
        let again = quarantine(&pool, true).unwrap();
        assert_eq!(again.files_matched, 0);
    }

    #[test]
    fn a_root_that_is_not_the_brain_folder_is_refused() {
        let h = TestHome::new("quarantine_root");
        // PERSONAS_HOME is a temp dir, so brain_root is `<tmp>/companion-brain`;
        // without creating it, canonicalising must fail rather than move anything.
        let pool = crate::db::init_test_user_db().unwrap();
        let _ = h.path();
        let root = disk::brain_root().unwrap();
        assert!(!root.exists());
        assert!(quarantine(&pool, false).is_err());
    }
}
