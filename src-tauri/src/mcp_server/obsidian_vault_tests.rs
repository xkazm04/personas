//! Live integration tests for the P3 Athena vault tools in the personas-mcp
//! sidecar. Drives the public `call_tool` dispatch against a real temp DB
//! (with the minimal schema the sidecar reads) and a real temp vault dir — no
//! mocks. Verifies the Athena-toggle gating, TF-IDF search, and note write.

use super::db::{open_pool, McpDbPool};
use super::tools::call_tool;
use serde_json::json;
use std::path::{Path, PathBuf};

fn unique(prefix: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()))
}

/// Build a temp SQLite DB carrying just what the sidecar reads: a `personas`
/// table (verify_schema gate) and `app_settings` rows for the Brain + mirror
/// configs. Returns (db_path, pool).
fn setup_db(vault: &Path, athena_on: bool) -> (PathBuf, McpDbPool) {
    let db_path = unique("obs_mcp_test").with_extension("db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE personas (id TEXT PRIMARY KEY);
             CREATE TABLE app_settings (key TEXT PRIMARY KEY, value TEXT);",
        )
        .unwrap();
        let cfg = json!({
            "vaultPath": vault.to_string_lossy(),
            "folderMapping": { "athenaFolder": "Athena" }
        })
        .to_string();
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES ('obsidian_brain_config', ?1)",
            [&cfg],
        )
        .unwrap();
        let mirror = json!({ "athena": athena_on }).to_string();
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES ('obsidian_mirror_config', ?1)",
            [&mirror],
        )
        .unwrap();
    }
    let pool = open_pool(&db_path).unwrap();
    (db_path, pool)
}

fn is_error(res: &serde_json::Value) -> bool {
    res.get("isError").and_then(|v| v.as_bool()).unwrap_or(true)
}

fn text(res: &serde_json::Value) -> String {
    res["content"][0]["text"].as_str().unwrap_or("").to_string()
}

#[test]
fn search_and_write_when_athena_enabled() {
    let vault = unique("obs_mcp_vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(
        vault.join("Stoicism.md"),
        "Notes on stoicism and resilience under pressure.",
    )
    .unwrap();
    let (db_path, pool) = setup_db(&vault, true);

    // Search finds the note.
    let res = call_tool(
        "obsidian_vault_search",
        &json!({ "query": "stoicism" }),
        &pool,
    );
    assert!(!is_error(&res), "search errored: {}", text(&res));
    assert!(
        text(&res).contains("Stoicism"),
        "expected the note in results, got: {}",
        text(&res)
    );

    // Write creates a slugged note under the Athena folder.
    let res = call_tool(
        "obsidian_vault_write_note",
        &json!({ "title": "My Finding", "content": "A durable analysis." }),
        &pool,
    );
    assert!(!is_error(&res), "write errored: {}", text(&res));
    assert!(
        vault.join("Athena/my-finding.md").exists(),
        "expected Athena/my-finding.md to be written"
    );

    let _ = std::fs::remove_dir_all(&vault);
    let _ = std::fs::remove_file(&db_path);
}

#[test]
fn tools_are_gated_off_when_toggle_disabled() {
    let vault = unique("obs_mcp_vault_off");
    std::fs::create_dir_all(&vault).unwrap();
    let (db_path, pool) = setup_db(&vault, false);

    let res = call_tool("obsidian_vault_search", &json!({ "query": "x" }), &pool);
    assert!(
        is_error(&res),
        "search should be gated off when athena=false"
    );

    let res = call_tool(
        "obsidian_vault_write_note",
        &json!({ "title": "T", "content": "C" }),
        &pool,
    );
    assert!(
        is_error(&res),
        "write should be gated off when athena=false"
    );

    let _ = std::fs::remove_dir_all(&vault);
    let _ = std::fs::remove_file(&db_path);
}

/// Registry `markdown-vault`: the emitter escapes everything user-controlled,
/// and a write into a vault that has no undo is atomic.
///
/// The sidecar used to emit frontmatter by replacing `"` with `'`, so the
/// operator's own title came back changed, and a backslash or newline produced
/// frontmatter the vault reader mis-parsed. It also used a truncating
/// `fs::write`, so a kill mid-write left a zero-byte note. Both helpers already
/// existed for the same vault on the Brain side; this proves the sidecar now
/// goes through them.
#[test]
fn a_quoted_title_round_trips_through_the_frontmatter() {
    use crate::commands::obsidian_brain::markdown::{extract_yaml_field, parse_frontmatter};

    let vault = unique("obs_mcp_vault_quote");
    std::fs::create_dir_all(&vault).unwrap();
    let (db_path, pool) = setup_db(&vault, true);

    let title = r#"Acme "Pro" \ Q3"#;
    let res = call_tool(
        "obsidian_vault_write_note",
        &json!({ "title": title, "content": "body text" }),
        &pool,
    );
    assert!(!is_error(&res), "write failed: {}", text(&res));

    // The tool reports the vault-relative path it wrote.
    let rel = text(&res)
        .strip_prefix("Wrote note to ")
        .expect("the tool reports where it wrote")
        .to_string();
    let full = vault.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let body = std::fs::read_to_string(&full).expect("the note exists");

    let (yaml, content) = parse_frontmatter(&body).expect("frontmatter parses");
    assert_eq!(
        extract_yaml_field(&yaml, "title").as_deref(),
        Some(title),
        "the title must survive byte-identically, not become apostrophes"
    );
    assert!(content.contains("body text"));

    // Atomic write leaves no `.tmp` sibling behind on success.
    let leftovers: Vec<_> = std::fs::read_dir(full.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp file left in the vault");

    // A second write of the same title with new content no longer replaces
    // the first note (F1 mcp-vault-note-clobber): the first note keeps its
    // bytes and the second lands beside it, at the path the tool reports.
    let res = call_tool(
        "obsidian_vault_write_note",
        &json!({ "title": title, "content": "second body" }),
        &pool,
    );
    assert!(!is_error(&res), "rewrite failed: {}", text(&res));
    let first = std::fs::read_to_string(&full).expect("the note still exists");
    assert!(first.contains("body text"), "the first note was replaced");
    let second = std::fs::read_to_string(written_path(&vault, &res)).unwrap();
    assert!(second.contains("second body"));

    let _ = std::fs::remove_dir_all(&vault);
    let _ = std::fs::remove_file(&db_path);
}

/// The vault-relative path a successful write reports, resolved on disk.
fn written_path(vault: &Path, res: &serde_json::Value) -> PathBuf {
    let rel = text(res)
        .strip_prefix("Wrote note to ")
        .unwrap_or_else(|| panic!("unexpected result: {}", text(res)))
        .to_string();
    vault.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
}

fn write(pool: &McpDbPool, title: &str, content: &str) -> serde_json::Value {
    let res = call_tool(
        "obsidian_vault_write_note",
        &json!({ "title": title, "content": content }),
        pool,
    );
    assert!(!is_error(&res), "write failed: {}", text(&res));
    res
}

/// F1: "Plan: Q4" and "Plan Q4" slug to the same filename. The second write
/// used to replace the first; the vault has no undo, so both must survive.
#[test]
fn titles_that_slug_alike_do_not_clobber_each_other() {
    let vault = unique("obs_mcp_vault_collide");
    std::fs::create_dir_all(&vault).unwrap();
    let (db_path, pool) = setup_db(&vault, true);

    let a = write(&pool, "Plan: Q4", "first plan body");
    let b = write(&pool, "Plan Q4", "second plan body");

    let pa = written_path(&vault, &a);
    let pb = written_path(&vault, &b);
    assert_ne!(pa, pb, "both notes were reported at the same path");
    assert!(pb.ends_with("plan-q4-2.md"), "got {}", pb.display());
    assert!(std::fs::read_to_string(&pa)
        .unwrap()
        .contains("first plan body"));
    assert!(std::fs::read_to_string(&pb)
        .unwrap()
        .contains("second plan body"));

    let _ = std::fs::remove_dir_all(&vault);
    let _ = std::fs::remove_file(&db_path);
}

/// F1: a file at the target path that the tool did not write (the operator's
/// own note, no `type: athena_note` frontmatter) is never replaced.
#[test]
fn an_operator_note_at_the_target_path_is_never_replaced() {
    let vault = unique("obs_mcp_vault_operator");
    std::fs::create_dir_all(vault.join("Athena")).unwrap();
    let mine = vault.join("Athena").join("weekly-review.md");
    let original = "# Weekly review\n\nHand-written by the operator.\n";
    std::fs::write(&mine, original).unwrap();
    let (db_path, pool) = setup_db(&vault, true);

    let res = write(&pool, "Weekly Review", "agent analysis");

    assert_eq!(std::fs::read_to_string(&mine).unwrap(), original);
    let p = written_path(&vault, &res);
    assert_ne!(p, mine);
    assert!(std::fs::read_to_string(&p)
        .unwrap()
        .contains("agent analysis"));

    let _ = std::fs::remove_dir_all(&vault);
    let _ = std::fs::remove_file(&db_path);
}

/// F1: re-sending the identical title and content is idempotent - no `-2`.
#[test]
fn an_identical_rewrite_is_idempotent() {
    let vault = unique("obs_mcp_vault_idem");
    std::fs::create_dir_all(&vault).unwrap();
    let (db_path, pool) = setup_db(&vault, true);

    let a = write(&pool, "Same Note", "same body");
    let b = write(&pool, "Same Note", "same body");
    assert_eq!(written_path(&vault, &a), written_path(&vault, &b));
    let names: Vec<String> = std::fs::read_dir(vault.join("Athena"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["same-note.md".to_string()], "got {names:?}");

    let _ = std::fs::remove_dir_all(&vault);
    let _ = std::fs::remove_file(&db_path);
}
