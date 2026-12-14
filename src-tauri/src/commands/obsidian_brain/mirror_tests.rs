//! Live integration tests for the knowledge-mirror backend (P0/P2 + the shared
//! P1 primitive). These exercise the real functions against a fully-migrated
//! temp DB (`init_test_db`) and a real temp vault directory — no mocks.

use super::{
    mirror_config, mirror_execution_knowledge_for_persona, mirror_write_note, pull_sync, push_sync,
    resolve_availability, APP_DELETED, MIRROR_SETTINGS_KEY, SETTINGS_KEY, VAULT_DELETED,
};
use crate::db::init_test_db;
use crate::db::models::{CreatePersonaMemoryInput, ObsidianMirrorConfig, ObsidianVaultConfig};
use crate::db::repos::core::memories as mem_repo;
use crate::db::repos::core::settings as settings_repo;
use crate::db::repos::execution::knowledge as knowledge_repo;
use crate::db::repos::resources::obsidian_brain as sync_repo;
use crate::db::DbPool;
use std::path::{Path, PathBuf};

fn temp_vault() -> PathBuf {
    let p = std::env::temp_dir().join(format!("obs_mirror_vault_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn set_vault(pool: &DbPool, vault: &Path) {
    let cfg = ObsidianVaultConfig {
        vault_path: vault.to_string_lossy().to_string(),
        vault_name: "Test".into(),
        ..Default::default()
    };
    settings_repo::set(pool, SETTINGS_KEY, &serde_json::to_string(&cfg).unwrap()).unwrap();
}

fn set_mirror(pool: &DbPool, cfg: ObsidianMirrorConfig) {
    settings_repo::set(
        pool,
        MIRROR_SETTINGS_KEY,
        &serde_json::to_string(&cfg).unwrap(),
    )
    .unwrap();
}

#[test]
fn mirror_config_defaults_off_and_roundtrips() {
    let pool = init_test_db().unwrap();
    let c = mirror_config(&pool);
    assert!(!c.athena && !c.execution_knowledge && !c.offer_dismissed);

    set_mirror(
        &pool,
        ObsidianMirrorConfig {
            execution_knowledge: true,
            ..Default::default()
        },
    );
    assert!(mirror_config(&pool).execution_knowledge);
    assert!(!mirror_config(&pool).athena);
}

#[test]
fn availability_requires_a_configured_vault() {
    let pool = init_test_db().unwrap();
    // No config → the vault signal is off (binary detection may be either way
    // in CI, so we assert specifically on vault_configured).
    assert!(!resolve_availability(&pool).vault_configured);

    let vault = temp_vault();
    set_vault(&pool, &vault);
    let a = resolve_availability(&pool);
    assert!(a.vault_configured, "vault should register as configured");
    assert!(
        a.available,
        "available must be true once a vault is configured"
    );
    let _ = std::fs::remove_dir_all(&vault);
}

#[test]
fn mirror_write_note_is_incremental() {
    let pool = init_test_db().unwrap();
    let vault = temp_vault();
    let vp = vault.to_string_lossy().to_string();

    // First write → created.
    assert!(mirror_write_note(&pool, &vp, "Knowledge/a.md", "test_kind", "id1", "hello").unwrap());
    assert!(vault.join("Knowledge/a.md").exists());

    // Unchanged content → skipped.
    assert!(!mirror_write_note(&pool, &vp, "Knowledge/a.md", "test_kind", "id1", "hello").unwrap());

    // Changed content → written again.
    assert!(mirror_write_note(&pool, &vp, "Knowledge/a.md", "test_kind", "id1", "world").unwrap());
    assert_eq!(
        std::fs::read_to_string(vault.join("Knowledge/a.md")).unwrap(),
        "world"
    );
    let _ = std::fs::remove_dir_all(&vault);
}

#[test]
fn execution_knowledge_mirror_writes_then_skips() {
    let pool = init_test_db().unwrap();
    let vault = temp_vault();
    set_vault(&pool, &vault);
    set_mirror(
        &pool,
        ObsidianMirrorConfig {
            execution_knowledge: true,
            ..Default::default()
        },
    );

    knowledge_repo::upsert(
        &pool,
        "persona-x",
        None,
        "tool_sequence",
        "fetch -> write",
        "{\"tools\":[\"fetch\",\"write\"]}",
        true,
        0.01,
        1200.0,
        "exec-1",
    )
    .unwrap();

    let written = mirror_execution_knowledge_for_persona(&pool, "persona-x");
    assert!(written >= 1, "expected >=1 note written, got {written}");

    let dir = vault.join("Knowledge").join("tool_sequence");
    let any_md = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.path().extension().map(|x| x == "md").unwrap_or(false));
    assert!(any_md, "expected an .md note under {}", dir.display());

    // Re-run with no changes → incremental skip → nothing written.
    assert_eq!(
        mirror_execution_knowledge_for_persona(&pool, "persona-x"),
        0
    );

    // Disabled toggle → no-op even though a row exists.
    set_mirror(&pool, ObsidianMirrorConfig::default());
    assert_eq!(
        mirror_execution_knowledge_for_persona(&pool, "persona-x"),
        0
    );

    let _ = std::fs::remove_dir_all(&vault);
}

// ── Push/pull ledger (F7 sync-ledger-write-swallowed, F3 vault deletes) ──

/// A vault config with only memory sync on, pointing at a temp vault.
fn set_memory_only_vault(pool: &DbPool, vault: &Path) {
    let cfg = ObsidianVaultConfig {
        vault_path: vault.to_string_lossy().to_string(),
        vault_name: "Test".into(),
        sync_memories: true,
        sync_personas: false,
        sync_connectors: false,
        ..Default::default()
    };
    settings_repo::set(pool, SETTINGS_KEY, &serde_json::to_string(&cfg).unwrap()).unwrap();
}

/// One persona with one memory; returns the memory id.
fn seed_memory(pool: &DbPool) -> String {
    exec(
        pool,
        "INSERT INTO personas (id, name, system_prompt, enabled, created_at, updated_at)
           VALUES ('p-ledger','Ledger','sp',1,datetime('now'),datetime('now'))",
        [],
    )
    .unwrap();
    mem_repo::create(
        pool,
        CreatePersonaMemoryInput {
            persona_id: "p-ledger".into(),
            title: "Ledger memory".into(),
            content: "first content".into(),
            category: Some("fact".into()),
            source_execution_id: None,
            importance: Some(3),
            tags: None,
            use_case_id: None,
        },
    )
    .unwrap()
    .id
}

fn ledger_row(pool: &DbPool, memory_id: &str) -> Option<crate::db::models::SyncState> {
    sync_repo::get_sync_state(pool, "memory", memory_id).unwrap()
}

/// F7: a ledger write that fails is an error naming the entity, and the
/// entity is not counted as created (it used to be: `let _ =` on the write).
#[test]
fn a_failed_ledger_write_is_reported_not_counted() {
    let pool = init_test_db().unwrap();
    let vault = temp_vault();
    set_memory_only_vault(&pool, &vault);
    let memory_id = seed_memory(&pool);

    // Force every ledger write to fail, the way a locked or full database would.
    exec(
        &pool,
        "CREATE TRIGGER lot_o_fail_ledger BEFORE INSERT ON obsidian_sync_state
           BEGIN SELECT RAISE(ABORT, 'forced ledger failure'); END;",
        [],
    )
    .unwrap();

    let res = push_sync(&pool, None).unwrap();
    assert_eq!(
        res.created, 0,
        "a note whose ledger row failed is not synced"
    );
    assert_eq!(res.updated, 0);
    assert!(
        res.errors.iter().any(|e| e.contains(&memory_id)),
        "the error names the entity: {:?}",
        res.errors
    );
    assert!(ledger_row(&pool, &memory_id).is_none());

    let _ = std::fs::remove_dir_all(&vault);
}

/// The vault file a pushed memory was written to.
fn note_path(pool: &DbPool, vault: &Path, memory_id: &str) -> PathBuf {
    let row = ledger_row(pool, memory_id).expect("memory was pushed");
    vault.join(row.vault_file_path)
}

fn edit_memory(pool: &DbPool, memory_id: &str, content: &str) {
    exec(
        pool,
        "UPDATE persona_memories SET content = ?1, updated_at = datetime('now') WHERE id = ?2",
        rusqlite::params![content, memory_id],
    )
    .unwrap();
}

/// Run one fixture statement on a pooled connection, propagating a failed
/// checkout instead of panicking on it.
fn exec(
    pool: &DbPool,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<usize, Box<dyn std::error::Error>> {
    Ok(pool.get()?.execute(sql, params)?)
}

/// Sync-log rows for one entity with one `details` text.
fn log_rows(pool: &DbPool, entity_id: &str, details: &str) -> usize {
    sync_repo::list_sync_log(pool, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| {
            e.entity_id.as_deref() == Some(entity_id) && e.details.as_deref() == Some(details)
        })
        .count()
}

/// F3: a note the operator deleted in Obsidian is not re-created by the next
/// push after the memory changes (a missing file used to read as "app
/// changed, safe to create").
#[test]
fn a_vault_deleted_note_is_not_recreated_by_push() {
    let pool = init_test_db().unwrap();
    let vault = temp_vault();
    set_memory_only_vault(&pool, &vault);
    let memory_id = seed_memory(&pool);

    assert_eq!(push_sync(&pool, None).unwrap().created, 1);
    let note = note_path(&pool, &vault, &memory_id);
    assert!(note.exists());
    std::fs::remove_file(&note).unwrap();

    edit_memory(&pool, &memory_id, "edited after the note was deleted");
    let res = push_sync(&pool, None).unwrap();

    assert!(!note.exists(), "the deleted note was re-created");
    assert_eq!((res.created, res.updated), (0, 0));
    assert!(res.skipped >= 1, "{res:?}");
    assert_eq!(
        ledger_row(&pool, &memory_id).unwrap().sync_direction,
        VAULT_DELETED
    );

    // A further push stays quiet: still skipped, still not re-created.
    let res = push_sync(&pool, None).unwrap();
    assert!(!note.exists());
    assert!(res.errors.is_empty(), "{:?}", res.errors);

    let _ = std::fs::remove_dir_all(&vault);
}

/// F3: two pulls over a vault-deleted note add one log row, not one per pull;
/// putting the note back clears the tombstone.
#[test]
fn a_vault_deleted_note_is_logged_once_and_a_restore_clears_it() {
    let pool = init_test_db().unwrap();
    let vault = temp_vault();
    set_memory_only_vault(&pool, &vault);
    let memory_id = seed_memory(&pool);
    push_sync(&pool, None).unwrap();
    let note = note_path(&pool, &vault, &memory_id);
    let saved = std::fs::read(&note).unwrap();
    std::fs::remove_file(&note).unwrap();

    pull_sync(&pool).unwrap();
    pull_sync(&pool).unwrap();
    assert_eq!(log_rows(&pool, &memory_id, "File removed from vault"), 1);
    assert_eq!(
        ledger_row(&pool, &memory_id).unwrap().sync_direction,
        VAULT_DELETED
    );
    // The app memory itself is untouched by the vault delete.
    assert!(mem_repo::get_by_id(&pool, &memory_id).is_ok());

    // The operator puts the note back.
    std::fs::write(&note, saved).unwrap();
    let res = pull_sync(&pool).unwrap();
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_ne!(
        ledger_row(&pool, &memory_id).unwrap().sync_direction,
        VAULT_DELETED
    );

    let _ = std::fs::remove_dir_all(&vault);
}

/// F3: a memory deleted in the app keeps its vault note (no agent-side delete
/// of vault content), its ledger row stops being compared, and the note is
/// not re-imported as a new memory.
#[test]
fn an_app_deleted_memory_leaves_its_note_and_is_not_reimported() {
    let pool = init_test_db().unwrap();
    let vault = temp_vault();
    set_memory_only_vault(&pool, &vault);
    let memory_id = seed_memory(&pool);
    push_sync(&pool, None).unwrap();
    let note = note_path(&pool, &vault, &memory_id);
    let bytes = std::fs::read(&note).unwrap();

    exec(
        &pool,
        "DELETE FROM persona_memories WHERE id = ?1",
        rusqlite::params![memory_id],
    )
    .unwrap();

    let res = pull_sync(&pool).unwrap();
    pull_sync(&pool).unwrap();

    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(res.created, 0, "the deleted memory was re-imported");
    assert_eq!(
        std::fs::read(&note).unwrap(),
        bytes,
        "the vault note changed"
    );
    assert_eq!(
        ledger_row(&pool, &memory_id).unwrap().sync_direction,
        APP_DELETED
    );
    let remaining = mem_repo::get_by_persona(&pool, "p-ledger", Some(100)).unwrap();
    assert!(remaining.is_empty(), "re-imported: {remaining:?}");
    assert_eq!(
        log_rows(
            &pool,
            &memory_id,
            "Memory deleted in the app; vault note left in place"
        ),
        1
    );

    let _ = std::fs::remove_dir_all(&vault);
}

/// F3: the sync log is bounded; pruning keeps the newest rows.
#[test]
fn the_sync_log_is_pruned_to_the_newest_rows() {
    let pool = init_test_db().unwrap();
    for i in 0..5 {
        sync_repo::insert_sync_log(
            &pool,
            &crate::db::models::SyncLogEntry {
                id: format!("log-{i}"),
                sync_type: "pull".into(),
                entity_type: "memory".into(),
                entity_id: None,
                vault_file_path: None,
                action: "skipped".into(),
                details: None,
                created_at: format!("2026-01-0{}T00:00:00+00:00", i + 1),
            },
        )
        .unwrap();
    }
    assert_eq!(sync_repo::prune_sync_log(&pool, 3).unwrap(), 2);
    let ids: Vec<String> = sync_repo::list_sync_log(&pool, 100)
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(ids, vec!["log-4", "log-3", "log-2"]);
}
