//! Harness-doc export: project-side, server-free context map.
//!
//! Personas owns the contexts in its own SQLite DB. But projects *managed by*
//! Personas don't have Personas running alongside them at edit time — a CLI
//! opened directly in the managed project root is blind to the context map.
//!
//! This module mirrors Vibeman's "always-present context" mechanism: after a
//! scan, it writes two artifacts into the managed project root so any CLI
//! working there sees the map with zero server dependency:
//!
//!   1. `context-map.json` — the full machine-readable map (groups + contexts
//!      + taxonomy), regenerated from the DB on every scan.
//!   2. a managed `<!-- personas:context-map -->` section in `CLAUDE.md` —
//!      a human/agent-readable summary + a pointer to the JSON, injected
//!      idempotently (never clobbers the rest of the file).
//!
//! Best-effort: every failure is surfaced as an `AppError` the caller logs and
//! swallows. A missing harness doc must never fail a scan that already
//! committed contexts to the DB.

use std::sync::Arc;

use serde_json::{json, Value};
use tauri::State;

use crate::db::repos::dev_tools as repo;
use crate::db::DbPool;
use crate::error::AppError;
use crate::ipc_auth::require_auth_sync;
use crate::AppState;

// Canonical taxonomy embedded in the exported map so a project-side CLI can
// validate/extend categories without reaching back into Personas.
use super::context_generation::{CONTEXT_CATEGORIES, GROUP_DOMAINS};

const SECTION_START: &str = "<!-- personas:context-map:start -->";
const SECTION_END: &str = "<!-- personas:context-map:end -->";

/// Build `context-map.json` from the DB and write it + the CLAUDE.md section
/// into `root_path`. Returns the number of contexts written on success.
///
/// **Refuses only over a DECLARED map** — one that is git-tracked AND carries
/// the top-level `"declared": true` marker (`context_declaration`). That file is
/// the project's own statement, read by the scan as authoritative; overwriting
/// it with Personas' current DB state would destroy the input to the very
/// mechanism that produced the rows being exported. The declared file belongs to
/// the project; the export is Personas' opinion, and an opinion does not get to
/// overwrite a statement.
///
/// **A merely committed `context-map.json` is NOT a declaration** and is
/// exported over exactly as before. This repository commits the export's own
/// output; refusing on tracked-ness alone would break its own export for a file
/// nobody claimed authority over. The marker — which this exporter never
/// writes — is what separates the two.
pub fn write_context_map_artifacts(
    pool: &DbPool,
    project_id: &str,
    root_path: &str,
) -> Result<usize, AppError> {
    if super::context_declaration::is_declared_map(std::path::Path::new(root_path)) {
        return Err(AppError::Validation(format!(
            "{root_path}/context-map.json is committed to git AND carries \"declared\": true — it \
             is the project's DECLARED context map, which the scan reads as authoritative. \
             Refusing to overwrite it with an export. Edit the declared file, or drop the \
             \"declared\" marker if Personas should own this file again."
        )));
    }
    let groups = repo::list_context_groups(pool, project_id)?;
    let contexts = repo::list_contexts_by_project(pool, project_id, None)?;
    let project_name = repo::get_project_by_id(pool, project_id)
        .ok()
        .map(|p| p.name);
    // Behavioral slice layer. Only the accepted ones are published — a proposal
    // awaiting triage is not yet part of the project's vocabulary.
    let use_cases: Vec<_> = repo::list_use_cases(pool, project_id, None)
        .unwrap_or_default()
        .into_iter()
        .filter(|u| u.status == "active")
        .collect();

    let map = build_map(
        project_id,
        project_name.as_deref(),
        root_path,
        &groups,
        &contexts,
        &use_cases,
    );

    let root = std::path::Path::new(root_path);
    let json_path = root.join("context-map.json");
    let pretty = serde_json::to_string_pretty(&map)
        .map_err(|e| AppError::Internal(format!("serialize context-map.json: {e}")))?;
    std::fs::write(&json_path, pretty)
        .map_err(|e| AppError::Internal(format!("write context-map.json: {e}")))?;

    ensure_claude_md_section(root, &groups, &contexts)?;

    Ok(contexts.len())
}

/// Caps for the backlog digest — the file is prompt-injected context for scan
/// skills, so it stays small and bounded.
const DIGEST_TITLES_PER_STATUS: usize = 150;
const DIGEST_TITLE_CHARS: usize = 120;

/// Write `.personas/backlog-digest.json` into the managed repo — the backlog
/// awareness scan skills load before proposing anything (scan-sweep step 2).
/// Rejected titles matter most: the DB dedup key blocks exact re-emission, but
/// only this digest lets a scan avoid *rephrasing* a durable human "no".
/// Best-effort like the context-map export: callers log and swallow failures.
/// Returns the total number of titles written.
pub fn write_backlog_digest(
    pool: &DbPool,
    project_id: &str,
    root_path: &str,
) -> Result<usize, AppError> {
    let titles = |status: &str| -> Result<Vec<String>, AppError> {
        Ok(repo::list_ideas(
            pool,
            Some(project_id),
            Some(status),
            None,
            Some(DIGEST_TITLES_PER_STATUS as i64),
            None,
        )?
        .into_iter()
        .map(|i| i.title.chars().take(DIGEST_TITLE_CHARS).collect())
        .collect())
    };
    let pending = titles("pending")?;
    let accepted = titles("accepted")?;
    let rejected = titles("rejected")?;
    let total = pending.len() + accepted.len() + rejected.len();

    let digest = json!({
        "version": 1,
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "backlog_cap": crate::engine::dispatch::IDEA_BACKLOG_CAP,
        "pending_count": pending.len(),
        "titles": {
            "pending": pending,
            "accepted": accepted,
            "rejected": rejected,
        },
    });

    let dir = std::path::Path::new(root_path).join(".personas");
    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::Internal(format!("create .personas dir: {e}")))?;
    let pretty = serde_json::to_string_pretty(&digest)
        .map_err(|e| AppError::Internal(format!("serialize backlog-digest.json: {e}")))?;
    std::fs::write(dir.join("backlog-digest.json"), pretty)
        .map_err(|e| AppError::Internal(format!("write backlog-digest.json: {e}")))?;
    Ok(total)
}

/// On-demand digest refresh — the frontend calls this right before dispatching
/// a sweep so the skill reads the current backlog, not the last scan's.
#[tauri::command]
pub fn dev_tools_export_backlog_digest(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<usize, AppError> {
    require_auth_sync(&state)?;
    let project = repo::get_project_by_id(&state.db, &project_id)?;
    write_backlog_digest(&state.db, &project_id, &project.root_path)
}

/// Assemble the full `context-map.json` value.
fn build_map(
    project_id: &str,
    project_name: Option<&str>,
    root_path: &str,
    groups: &[crate::db::models::DevContextGroup],
    contexts: &[crate::db::models::DevContext],
    use_cases: &[crate::db::models::DevUseCase],
) -> Value {
    let mut file_total = 0usize;
    let (git_commit, git_commit_count) = git_provenance(root_path);

    // A use case slices *through* contexts — emit the slice by context name so a
    // reader can resolve it without joining on ids.
    let context_name = |id: &str| -> Option<String> {
        contexts.iter().find(|c| c.id == id).map(|c| c.name.clone())
    };
    let use_cases_json: Vec<Value> = use_cases
        .iter()
        .map(|u| {
            let slice: Vec<String> = u
                .context_ids
                .iter()
                .filter_map(|id| context_name(id))
                .collect();
            json!({
                "id": u.id,
                "name": u.name,
                // Stable join key: also the name an LLM-observability pinpoint
                // is matched against when rolling telemetry up per use case.
                "slug": u.slug,
                "kind": u.kind,
                "description": u.description,
                "contexts": slice,
                "primary_context": u.primary_context_id.as_deref().and_then(context_name),
                "pinned": u.pinned,
                // 'major' | 'standard'. A published map says which features a
                // person is asked to sign off, so a reader (or an App Master
                // deciding what to council) does not have to ask the database.
                "tier": u.tier,
            })
        })
        .collect();

    let groups_json: Vec<Value> = groups
        .iter()
        .map(|g| {
            let context_count = contexts
                .iter()
                .filter(|c| c.group_id.as_deref() == Some(g.id.as_str()))
                .count();
            json!({
                "id": g.id,
                "name": g.name,
                "color": g.color,
                "domain": g.domain,
                "context_count": context_count,
            })
        })
        .collect();

    let contexts_json: Vec<Value> = contexts
        .iter()
        .map(|c| {
            let file_paths = parse_json_array(Some(c.file_paths.as_str()));
            if let Value::Array(a) = &file_paths {
                file_total += a.len();
            }
            let group_name = groups
                .iter()
                .find(|g| Some(g.id.as_str()) == c.group_id.as_deref())
                .map(|g| g.name.clone());
            json!({
                "id": c.id,
                "name": c.name,
                "group": group_name,
                "group_id": c.group_id,
                "category": c.category,
                "business_feature": c.business_feature,
                "description": c.description,
                "file_paths": file_paths,
                "entry_points": parse_json_array(c.entry_points.as_deref()),
                "db_tables": parse_json_array(c.db_tables.as_deref()),
                "keywords": parse_json_array(c.keywords.as_deref()),
                "api_surface": c.api_surface,
                "cross_refs": parse_json_array(c.cross_refs.as_deref()),
                "tech_stack": parse_json_array(c.tech_stack.as_deref()),
                // Canonical pin: this context is human-curated and preserved
                // across full rescans (only emitted when true keeps the JSON lean
                // for the common unpinned case).
                "pinned": c.pinned,
                // Per-context lineage: when this context row was last (re)written
                // by a scan. Combined with the top-level provenance commit, a
                // reader can tell how far the code has moved since a context was
                // last derived — per-context freshness, not one global number.
                "last_written_at": c.updated_at,
            })
        })
        .collect();

    json!({
        "version": 2,
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "generator": "personas-context-scan",
        // Lineage of this map: the exact commit it was derived at. A later reader
        // (a CLI, /research, Vibeman) can compare against the current HEAD to
        // judge staleness precisely instead of guessing from a timestamp.
        "provenance": {
            "git_commit": git_commit,
            "git_commit_count": git_commit_count,
        },
        "project": {
            "id": project_id,
            "name": project_name,
            "root": root_path,
        },
        "taxonomy": {
            "context_categories": CONTEXT_CATEGORIES,
            "group_domains": GROUP_DOMAINS,
        },
        "stats": {
            "groups": groups.len(),
            "contexts": contexts.len(),
            "files": file_total,
            "use_cases": use_cases.len(),
        },
        "groups": groups_json,
        "contexts": contexts_json,
        // The behavioral layer: outcomes cut across the code-ownership
        // partition above. See docs/plans/use-case-slice-layer.md.
        "use_cases": use_cases_json,
    })
}

/// Best-effort git provenance for the managed project root: the HEAD commit sha
/// and the total commit count. Returns `(None, None)` when the root isn't a git
/// checkout (git absent, detached, or not a repo) — the map still publishes,
/// just without lineage. Bounded to two short `git` invocations.
fn git_provenance(root_path: &str) -> (Option<String>, Option<i64>) {
    let root = std::path::Path::new(root_path);
    let commit = git_capture(root, &["rev-parse", "HEAD"]);
    let count =
        git_capture(root, &["rev-list", "--count", "HEAD"]).and_then(|s| s.parse::<i64>().ok());
    (commit, count)
}

/// Run one short `git` command in `root` and return its trimmed stdout, or
/// `None` when git is absent, the directory is not a repository, the command
/// failed, or it printed nothing.
///
/// The ONE synchronous git door for the context-map modules. `context_declaration`
/// asks tracked-ness through this rather than opening a second spawn site, and
/// the tests that build real repositories drive it too — one place decides how a
/// git subprocess is configured here, which is the whole point of a chokepoint
/// even a small one. (The application's CLI chokepoint, `engine::cli_process`,
/// is shaped for the headless `claude` invocation — CliArgs, model selection,
/// subscription auth — and offers nothing this needs.)
pub(crate) fn git_capture(root: &std::path::Path, args: &[&str]) -> Option<String> {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse a stored JSON-array string field into a `Value::Array`, falling back
/// to an empty array on null/invalid input.
fn parse_json_array(s: Option<&str>) -> Value {
    s.and_then(|x| serde_json::from_str::<Value>(x).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| Value::Array(vec![]))
}

/// Inject or refresh the managed context-map section in `<root>/CLAUDE.md`.
/// Everything outside the START/END markers is preserved verbatim.
fn ensure_claude_md_section(
    root: &std::path::Path,
    groups: &[crate::db::models::DevContextGroup],
    contexts: &[crate::db::models::DevContext],
) -> Result<(), AppError> {
    let section = render_section(groups, contexts);
    let claude_md = root.join("CLAUDE.md");

    let new_contents = match std::fs::read_to_string(&claude_md) {
        Ok(existing) => splice_section(&existing, &section),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("# Project Guidance\n\n{section}\n")
        }
        Err(e) => return Err(AppError::Internal(format!("read CLAUDE.md: {e}"))),
    };

    // Temp file + rename in the same directory: an interrupted write leaves
    // either the old file or the new one, never a truncated file holding a
    // start marker without its end (which is how an orphan marker is born).
    crate::commands::obsidian_brain::atomic_write(&claude_md, new_contents.as_bytes()).map_err(
        |e| {
            AppError::Internal(format!(
                "write CLAUDE.md ({}): {e}",
                claude_md.to_string_lossy()
            ))
        },
    )
}

/// Replace the existing managed block (if present) or append a fresh one.
///
/// The file is hand-written outside the markers, so the splice only ever
/// replaces bytes inside a WELL-FORMED pair: a start marker whose next marker
/// is an end marker. Anything else is repaired, never used as a span:
/// - a stray marker (a start with no end before the next start, or an end
///   with no start before it) loses only the marker itself, its line ending
///   included, and every byte around it is kept;
/// - a second, third, ... well-formed pair is dropped (it is generated text),
///   and the text between pairs is kept;
/// - with no well-formed pair left the fresh block is appended, as for a file
///   that never had one.
///
/// A file with exactly one well-formed pair and no stray marker produces the
/// same bytes as the pre-repair splice did, so healthy repos see no diff.
fn splice_section(existing: &str, section: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum Marker {
        Start,
        End,
    }
    let mut markers: Vec<(usize, Marker)> = existing
        .match_indices(SECTION_START)
        .map(|(i, _)| (i, Marker::Start))
        .chain(
            existing
                .match_indices(SECTION_END)
                .map(|(i, _)| (i, Marker::End)),
        )
        .collect();
    markers.sort_by_key(|(i, _)| *i);

    // Spans to cut: (from, to, is_pair).
    let mut cuts: Vec<(usize, usize, bool)> = Vec::new();
    let mut k = 0;
    while k < markers.len() {
        let (pos, kind) = markers[k];
        if kind == Marker::Start && markers.get(k + 1).map(|m| m.1) == Some(Marker::End) {
            cuts.push((pos, markers[k + 1].0 + SECTION_END.len(), true));
            k += 2;
            continue;
        }
        let len = match kind {
            Marker::Start => SECTION_START.len(),
            Marker::End => SECTION_END.len(),
        };
        let mut to = pos + len;
        if existing[to..].starts_with("\r\n") {
            to += 2;
        } else if existing[to..].starts_with('\n') {
            to += 1;
        }
        cuts.push((pos, to, false));
        k += 1;
    }

    let mut out = String::with_capacity(existing.len() + section.len());
    let mut cursor = 0;
    let mut placed = false;
    for (from, to, is_pair) in cuts {
        out.push_str(&existing[cursor..from]);
        if is_pair && !placed {
            out.push_str(section);
            placed = true;
        }
        cursor = to;
    }
    out.push_str(&existing[cursor..]);

    if !placed {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(section);
        out.push('\n');
    }
    out
}

/// Render the managed CLAUDE.md block. Kept concise — the JSON file is the
/// source of truth; this is the always-loaded pointer + a scannable index.
fn render_section(
    groups: &[crate::db::models::DevContextGroup],
    contexts: &[crate::db::models::DevContext],
) -> String {
    let mut out = String::new();
    out.push_str(SECTION_START);
    out.push('\n');
    out.push_str("## Project Context Map\n\n");
    out.push_str(&format!(
        "This project is organized into **{} contexts** across **{} groups**. \
The full machine-readable map lives in `context-map.json` at the project root — \
read it at task start to scope your edits to the relevant context's files.\n\n",
        contexts.len(),
        groups.len()
    ));

    out.push_str(
        "Taxonomy: each context has a `category` (ui · api · lib · data · test · config); \
each group has a `domain` (feature · infrastructure · shared · integration · data).\n\n",
    );

    if !groups.is_empty() {
        out.push_str("### Groups\n\n");
        for g in groups {
            let count = contexts
                .iter()
                .filter(|c| c.group_id.as_deref() == Some(g.id.as_str()))
                .count();
            let domain = g.domain.as_deref().unwrap_or("—");
            out.push_str(&format!(
                "- **{}** _(domain: {} · {} contexts)_\n",
                g.name, domain, count
            ));
        }
        out.push('\n');
    }

    out.push_str(
        "> Auto-generated by Personas on each context scan. Edits between the \
markers are overwritten on the next scan; edit `context-map.json` or rescan instead.\n",
    );
    out.push_str(SECTION_END);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splice_inserts_when_absent_and_replaces_when_present() {
        let body = "# My Project\n\nUse 2-space indent.\n";
        let v1 = splice_section(
            body,
            "<!-- personas:context-map:start -->\nA\n<!-- personas:context-map:end -->",
        );
        assert!(v1.contains("Use 2-space indent"), "user content preserved");
        assert!(v1.contains("\nA\n"));

        // Second pass replaces the block, does not duplicate it.
        let v2 = splice_section(
            &v1,
            "<!-- personas:context-map:start -->\nB\n<!-- personas:context-map:end -->",
        );
        assert!(v2.contains("Use 2-space indent"));
        assert!(v2.contains("\nB\n"));
        assert!(!v2.contains("\nA\n"), "old block replaced");
        assert_eq!(v2.matches(SECTION_START).count(), 1, "no duplicate markers");
    }

    fn block(tag: &str) -> String {
        format!("{SECTION_START}\n{tag}\n{SECTION_END}")
    }

    fn assert_one_pair(s: &str) {
        assert_eq!(
            s.matches(SECTION_START).count(),
            1,
            "one start marker:\n{s}"
        );
        assert_eq!(s.matches(SECTION_END).count(), 1, "one end marker:\n{s}");
        assert!(
            s.find(SECTION_START) < s.find(SECTION_END),
            "start before end:\n{s}"
        );
    }

    /// A start marker without its end, followed by hand-written text. The old
    /// splice appended a second block, then on the next scan replaced from the
    /// orphan start to the appended block's end, deleting the hand text.
    #[test]
    fn splice_keeps_hand_lines_after_an_orphan_start() {
        let file = format!(
            "# Guide\n\n{SECTION_START}\nstale generated line\n\n## My notes\nNever force-push.\nKeep tests green.\n"
        );
        let v1 = splice_section(&file, &block("A"));
        let v2 = splice_section(&v1, &block("B"));
        for line in [
            "# Guide",
            "## My notes",
            "Never force-push.",
            "Keep tests green.",
        ] {
            assert!(v1.contains(line), "first splice lost {line:?}:\n{v1}");
            assert!(v2.contains(line), "second splice lost {line:?}:\n{v2}");
        }
        assert_one_pair(&v1);
        assert_one_pair(&v2);
        assert!(v2.contains("\nB\n") && !v2.contains("\nA\n"));
        // And it settles: a third splice is byte-identical to the second.
        assert_eq!(splice_section(&v2, &block("B")), v2);
    }

    #[test]
    fn splice_handles_an_end_marker_before_the_start_marker() {
        let file =
            format!("# Guide\n{SECTION_END}\nhand line one\n{SECTION_START}\nhand line two\n");
        let v1 = splice_section(&file, &block("A"));
        let v2 = splice_section(&v1, &block("B"));
        for out in [&v1, &v2] {
            assert_one_pair(out);
            for line in ["# Guide", "hand line one", "hand line two"] {
                assert_eq!(
                    out.matches(line).count(),
                    1,
                    "{line:?} lost or duplicated:\n{out}"
                );
            }
        }
    }

    #[test]
    fn splice_collapses_two_complete_blocks_and_keeps_the_text_between() {
        let file = format!(
            "# Guide\n\n{}\n\nbetween the blocks\n\n{}\ntail\n",
            block("old1"),
            block("old2")
        );
        let out = splice_section(&file, &block("NEW"));
        assert_one_pair(&out);
        assert!(out.contains("between the blocks"), "{out}");
        assert!(out.contains("tail") && out.contains("# Guide"), "{out}");
        assert!(out.contains("\nNEW\n"));
        assert!(!out.contains("old1") && !out.contains("old2"), "{out}");
    }

    /// The healthy path is byte-identical to the pre-repair splice.
    #[test]
    fn splice_healthy_output_is_unchanged() {
        let file = format!("# Guide\n\n{}\n\ntail\n", block("old"));
        assert_eq!(
            splice_section(&file, &block("new")),
            format!("# Guide\n\n{}\n\ntail\n", block("new"))
        );
        assert_eq!(
            splice_section("# Guide", &block("x")),
            format!("# Guide\n\n{}\n", block("x"))
        );
    }

    /// The write path goes through the temp-file door and leaves no `.tmp`.
    #[test]
    fn ensure_claude_md_section_repairs_a_temp_file_and_leaves_no_tmp() {
        let dir = std::env::temp_dir().join(format!("personas-claude-md-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("CLAUDE.md");
        std::fs::write(&path, format!("# Mine\n{SECTION_START}\nkeep me\n")).expect("seed");
        ensure_claude_md_section(&dir, &[], &[]).expect("first scan");
        ensure_claude_md_section(&dir, &[], &[]).expect("second scan");
        let got = std::fs::read_to_string(&path).expect("read");
        assert!(got.contains("# Mine") && got.contains("keep me"), "{got}");
        assert_one_pair(&got);
        assert!(!dir.join("CLAUDE.md.tmp").exists());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// The export must not clobber a DECLARATION — and must keep overwriting a
    /// merely committed export artifact, which is what this repository itself
    /// has at that path. Driven over a real `git init` tree: tracked-ness is
    /// half the discriminator and a stand-in for it would test nothing.
    #[test]
    fn the_export_refuses_only_over_a_marked_declaration() {
        let dir = std::env::temp_dir().join(format!("personas-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        // The one git door again — the same one the production path uses.
        let git = |args: &[&str]| {
            let _ = git_capture(&dir, args);
        };
        git(&["init"]);
        let pool = crate::db::init_test_db().expect("test db");
        let project = repo::create_project(
            &pool,
            "export-demo",
            &dir.to_string_lossy(),
            None,
            None,
            None,
            None,
            None,
        )
        .expect("seed project");

        // Untracked: the export owns the file and writes it.
        write_context_map_artifacts(&pool, &project.id, &dir.to_string_lossy()).expect("export");
        assert!(dir.join("context-map.json").is_file());

        // Committed, but unmarked — an export artifact somebody chose to track,
        // which is this repository's own situation. Still ours to overwrite.
        git(&["add", "context-map.json"]);
        write_context_map_artifacts(&pool, &project.id, &dir.to_string_lossy())
            .expect("a tracked export artifact is still exportable");

        // Marked: now it is the project's declaration, and ours to leave alone.
        let declared = r#"{"declared": true, "contexts": []}"#;
        std::fs::write(dir.join("context-map.json"), declared).expect("write");
        let err = write_context_map_artifacts(&pool, &project.id, &dir.to_string_lossy())
            .expect_err("must refuse");
        assert!(matches!(err, AppError::Validation(_)), "{err}");
        assert!(err.to_string().contains("declared"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.join("context-map.json")).expect("read"),
            declared,
            "the declared file is untouched"
        );
    }

    #[test]
    fn parse_json_array_tolerates_garbage() {
        assert_eq!(parse_json_array(None), json!([]));
        assert_eq!(parse_json_array(Some("not json")), json!([]));
        assert_eq!(
            parse_json_array(Some("{\"a\":1}")),
            json!([]),
            "object → empty"
        );
        assert_eq!(parse_json_array(Some("[\"a\",\"b\"]")), json!(["a", "b"]));
    }
}
