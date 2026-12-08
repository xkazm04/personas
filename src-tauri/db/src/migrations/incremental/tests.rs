//! Tests for the incremental migration chain. Moved verbatim from the
//! former `migrations/incremental.rs`; only the import header changed to
//! name the modules the code under test now lives in.

use rusqlite::Connection;

use super::support::*;
use super::{ensure_composite_fires_table, run_incremental};

/// Rows written before `create_milestone` learned to stamp `cut_at` are
/// active with no cut — the scope-creep baseline is missing. The backfill
/// step must repair them on the next boot, and must not touch 'planned'
/// rows (uncut by definition) or an already-stamped `cut_at`.
#[test]
fn backfill_cut_at_repairs_uncut_active_milestones() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/p1');
         INSERT INTO dev_milestones (id, project_id, name, status, created_at, updated_at)
            VALUES ('m-active', 'p1', 'Onboard', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_milestones (id, project_id, name, status, created_at, updated_at)
            VALUES ('m-planned', 'p1', 'Later', 'planned', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_milestones (id, project_id, name, status, cut_at, created_at, updated_at)
            VALUES ('m-cut', 'p1', 'Cut', 'active', '2026-02-02T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    )
    .unwrap();

    // The backfill lives in the `ensure_composite_fires_table` phase that
    // `migrations::run` invokes, so replay the whole boot chain.
    crate::migrations::run(&conn).unwrap();
    run_incremental(&conn).unwrap();

    let cut_at = |id: &str| -> Option<String> {
        conn.query_row(
            "SELECT cut_at FROM dev_milestones WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(cut_at("m-active").as_deref(), Some("2026-01-01T00:00:00Z"));
    assert_eq!(cut_at("m-planned"), None, "planned milestones stay uncut");
    assert_eq!(
        cut_at("m-cut").as_deref(),
        Some("2026-02-02T00:00:00Z"),
        "an existing cut stamp must not be rewritten"
    );
}

/// The description/rating ALTER lands on a table the operator already has
/// live rows in, and the boot chain replays on EVERY launch. Both columns
/// must appear, existing rows must survive with NULLs (unrated, which is
/// not rated-1), and replaying must neither fail nor rewrite the data.
#[test]
fn milestone_item_description_rating_alter_is_safe_on_a_populated_db() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p9', 'P', '/tmp/p9');
         INSERT INTO dev_milestones (id, project_id, name, status, cut_at, created_at, updated_at)
            VALUES ('m9', 'p9', 'v1', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_milestone_items (milestone_id, item_kind, item_id, bucket, added_after_cut, order_index, created_at)
            VALUES ('m9', 'use_case', 'uc-old', 'core', 1, 0, '2026-01-01T00:00:00Z');",
    )
    .unwrap();

    assert!(has_column(&conn, "dev_milestone_items", "description").unwrap());
    assert!(has_column(&conn, "dev_milestone_items", "rating").unwrap());

    // Annotate the pre-existing row, then replay the whole boot chain
    // twice — the guard must skip the ALTER rather than error, and must
    // not touch the data.
    conn.execute(
        "UPDATE dev_milestone_items SET description = 'kept', rating = 4
         WHERE milestone_id = 'm9' AND item_id = 'uc-old'",
        [],
    )
    .unwrap();
    crate::migrations::run(&conn).unwrap();
    run_incremental(&conn).unwrap();
    crate::migrations::run(&conn).unwrap();
    run_incremental(&conn).unwrap();

    let (desc, rating, creep): (Option<String>, Option<i64>, i64) = conn
        .query_row(
            "SELECT description, rating, added_after_cut FROM dev_milestone_items
             WHERE milestone_id = 'm9' AND item_id = 'uc-old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(desc.as_deref(), Some("kept"));
    assert_eq!(rating, Some(4));
    assert_eq!(creep, 1, "the replay must not disturb the creep flag");

    // The CHECK rode along on the ADD COLUMN.
    assert!(
        conn.execute(
            "UPDATE dev_milestone_items SET rating = 0 WHERE milestone_id = 'm9'",
            [],
        )
        .is_err(),
        "rating 0 must be refused by the column CHECK"
    );
}

/// The boot path (`db::init_db`, db/mod.rs) replays BOTH migration phases
/// — `migrations::run` + `run_incremental` — on EVERY app launch against
/// whatever database already exists on disk. A single non-idempotent step
/// (unguarded `ALTER TABLE ADD COLUMN`, a `CREATE TABLE` without
/// `IF NOT EXISTS`, a rebuild that re-fires) therefore bricks every
/// existing install on its next launch, not just upgrades.
///
/// `init_test_db` runs the exact same chain once (fresh install); this
/// test then replays the chain twice more, simulating the second and
/// third launches on the same database file.
#[test]
fn migration_chain_is_idempotent_on_rerun() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();

    // Second launch on the existing DB — the upgrade-on-boot path.
    crate::migrations::run(&conn).expect(
        "2nd run of initial migrations failed — every existing install would brick on next launch",
    );
    run_incremental(&conn)
        .expect("2nd run of incremental migrations failed — every existing install would brick on next launch");

    // Third launch — catches guards that only survive exactly one replay
    // (e.g. a step whose first replay mutates the state its own
    // `already_applied` check reads).
    crate::migrations::run(&conn).expect("3rd run of initial migrations failed");
    run_incremental(&conn).expect("3rd run of incremental migrations failed");

    // The replays must leave a structurally sound database behind.
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        integrity, "ok",
        "integrity_check failed after migration replay"
    );

    let fk_violations: i64 = conn
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check()", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        fk_violations, 0,
        "foreign_key_check found violations after migration replay"
    );

    // The persona_executions rebuild guard must not re-widen the status
    // CHECK on replay: exactly one 'incomplete' in the stored DDL. Two
    // would mean the `already_applied` guard failed and the table was
    // rebuilt again (dropping/re-copying user execution history on boot).
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='persona_executions'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        ddl.matches("'incomplete'").count(),
        1,
        "persona_executions CHECK was re-widened on replay — rebuild migration is not idempotent"
    );
}

/// A guarded `ALTER TABLE … ADD COLUMN` that genuinely cannot succeed must
/// SURFACE. Six sites in this file used `let _ = ddl_step(…)` to absorb the
/// "duplicate column name" they expect on re-run — and absorbed every other
/// error with it, so a migration that never wrote anything reported success.
///
/// Simulates a database where the statement cannot possibly work (its table
/// is gone). Under the discarded Result this returned `Ok(())`.
#[test]
fn a_genuinely_failed_guarded_alter_is_no_longer_swallowed() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    // `cloud_webhook_watermarks` is created by the very next step after the
    // guarded ALTER and by nothing else in the tree, so its absence pins
    // WHERE the chain stopped. Without that marker the assertion is empty:
    // with the Result discarded the chain sails past the ALTER and only
    // trips ~200 lines later on `CREATE INDEX … ON automation_runs`, which
    // raises the same "no such table" from a completely different cause.
    conn.execute_batch(
        "DROP TABLE automation_runs;
         DROP TABLE cloud_webhook_watermarks;",
    )
    .unwrap();

    let err = run_incremental(&conn)
        .expect_err("an ALTER that cannot succeed must surface, not be swallowed");
    assert!(
        err.to_string().contains("automation_runs"),
        "the surfaced error must name the failing table, got: {err}",
    );
    assert!(
        !has_table(&conn, "cloud_webhook_watermarks").unwrap(),
        "the chain ran PAST the failed ALTER — the error was still being swallowed",
    );
}

/// `retire_persona_groups` drops `personas.group_id` and then drops the
/// `persona_groups` table it references. SQLite refuses `DROP COLUMN` while
/// any index/trigger/view still names the column — and the discarded Result
/// meant the migration marched on to `DROP TABLE persona_groups` anyway,
/// leaving `personas` with a REFERENCES clause pointing at nothing. With
/// `foreign_keys = ON` (every pooled connection) that makes EVERY
/// `INSERT INTO personas` fail with `no such table: persona_groups`.
///
/// Rebuilds that exact legacy shape, including a COMPOSITE index the
/// migration's hand-written `DROP INDEX` list has never heard of.
#[test]
fn a_blocked_group_id_drop_no_longer_takes_persona_groups_with_it() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    conn.execute_batch(
        // The ORIGINAL pre-workspace shape: the chain's own earlier step
        // ("Added workspace fields to persona_groups") adds description +
        // the four default_* columns that `groups_to_teams_data_migration`
        // then reads, so seeding them here would collide with it.
        "CREATE TABLE persona_groups (
            id         TEXT PRIMARY KEY,
            name       TEXT NOT NULL,
            color      TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
         );
         ALTER TABLE persona_memories ADD COLUMN group_id TEXT;
         ALTER TABLE personas ADD COLUMN group_id TEXT REFERENCES persona_groups(id);
         CREATE INDEX idx_personas_group_and_name ON personas(group_id, name);",
    )
    .unwrap();

    // A blocked DROP COLUMN is not worth bricking a launch over…
    run_incremental(&conn).expect("a blocked DROP COLUMN must not abort the whole migration chain");

    // …but the parent table must not be dropped out from under the FK.
    assert!(
        has_table(&conn, "persona_groups").unwrap(),
        "persona_groups was dropped while personas.group_id still references it",
    );
    conn.execute(
        "INSERT INTO personas (id, name, system_prompt, created_at, updated_at) \
         VALUES ('p1', 'n', 'sp', datetime('now'), datetime('now'))",
        [],
    )
    .expect("persona creation must still work after the migration");
}

/// Pins that a fresh database actually receives the artifacts of the
/// NEWEST migrations at the tail of `run_incremental`. If a late step is
/// accidentally short-circuited (e.g. an early `return`, a mis-keyed
/// `already_applied` guard that reads true on a fresh DB, or a reordering
/// that moves it behind a failing step), fresh installs silently miss
/// tables/columns and every repo touching them errors at runtime.
#[test]
fn fresh_schema_contains_latest_migration_artifacts() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();

    // Tables created by the newest migrations (tail of run_incremental).
    for table in [
        "dev_goal_items",
        "team_assignment_templates",
        "dev_kpis",
        "dev_kpi_measurements",
        "dev_kpi_bindings",
        "dev_run_checkpoints",
        "athena_wake_log",
        "run_budgets",
        "dev_llm_spend",
        "dev_use_cases",
        "dev_use_case_contexts",
        "dev_milestones",
        "dev_milestone_items",
        "dev_workspaces",
        "dev_context_fingerprints",
        // P5a — the App master proposal + gate ledgers. Without these two the
        // rollup's proposalsMerged / proposalsReverted / gatePassRate go back
        // to being structurally null, which is the exact bug P5a closed.
        "app_master_proposals",
        "app_master_gate_runs",
        // e12 — shared-event feed → project quick-dispatch routes.
        "shared_event_project_routes",
        // e22 — the Notepad's one table.
        "dev_notes",
        // e30 — the note/milestone link's run ledger.
        "dev_note_runs",
        // e40 — the per-note thread.
        "dev_note_comments",
    ] {
        assert!(
            has_table(&conn, table).unwrap(),
            "table `{table}` missing from a fresh database — its incremental migration did not run"
        );
    }

    // Columns ALTERed in by the newest migrations.
    for (table, column) in [
        ("persona_executions", "thinking_level"),
        ("persona_executions", "cache_read_tokens"),
        ("persona_executions", "cache_creation_tokens"),
        ("dev_goals", "kpi_id"),
        ("dev_goal_items", "verify_kind"),
        ("dev_goal_items", "verify_config"),
        ("dev_kpis", "metric_type"),
        ("dev_kpis", "tier"),
        ("dev_kpis", "context_id"),
        ("dev_kpis", "warn_at"),
        ("dev_kpis", "crit_at"),
        ("dev_kpis", "last_skip_at"),
        ("dev_kpis", "use_case_id"),
        ("team_assignments", "goal_id"),
        ("dev_contexts", "category"),
        ("dev_contexts", "business_feature"),
        // Provenance: without it a declared context (from the project's own
        // committed context-map.json) is indistinguishable from one the scan
        // guessed at.
        ("dev_contexts", "source"),
        ("dev_context_groups", "domain"),
        ("persona_memories", "derived_from"),
        ("persona_memory_review_proposal", "team_id"),
        ("dev_kpi_measurements", "env"),
        ("dev_projects", "workspace_id"),
        // Bench sweep #24 — a gate run answers for one branch TIP, not for
        // "the branch". Without this column every moved tip re-gates (or,
        // worse, never gates) and the sweep-#24 race stays unfixable.
        ("app_master_gate_runs", "head_sha"),
        // Bench sweep #25 — a proposal is judged on the gates that were green
        // before it existed. Without these two the baseline rows cannot be
        // told apart from the holder's own runs, and an inherited failure
        // silently counts against the hire.
        ("app_master_gate_runs", "kind"),
        ("app_master_gate_runs", "inherited_red"),
        // e24 — the rank a channel message carries. Without it no persona can
        // be woken by another persona's directive (G3).
        ("team_channel_messages", "authority"),
    ] {
        assert!(
            has_column(&conn, table, column).unwrap(),
            "column `{table}.{column}` missing from a fresh database — its incremental migration did not run"
        );
    }

    // Indexes shipped alongside the newest table migrations.
    for index in [
        "idx_dev_llm_spend_source",
        "idx_dev_kpi_bindings_kpi",
        "idx_athena_wake_log_surface",
        "idx_run_budgets_kind",
        "idx_team_assignment_templates_team",
        "idx_dev_kpis_context",
        "idx_dev_kpis_use_case",
        "idx_dev_use_cases_project",
        "idx_dev_context_fingerprints_hash",
        "idx_app_master_gate_runs_branch_tip",
        "idx_app_master_gate_runs_kind_tip",
    ] {
        assert!(
            has_index(&conn, index).unwrap(),
            "index `{index}` missing from a fresh database — its incremental migration did not run"
        );
    }

    // The status CHECK on persona_executions must carry 'incomplete'
    // (fresh DBs get it from the base schema; legacy DBs from the
    // rebuild migration). Without it, Incomplete executions fail to
    // persist and are force-written as `failed`.
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='persona_executions'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        ddl.contains("'incomplete'"),
        "persona_executions status CHECK does not allow 'incomplete'"
    );
}

/// e24: the channel `authority` column arrives on both boot paths and the
/// step is a no-op on every replay.
///
/// The fresh path gets the column from the canonical `CREATE TABLE`; the
/// upgrade path from the `ALTER`. Both converge on `has_column`, so what a
/// replay must prove is that the guard actually short-circuits: an ALTER that
/// ran twice would error, and one whose guard read the wrong postcondition
/// would silently rewrite a live row's rank.
///
/// The pool checkout propagates rather than unwrapping — the rest of this file
/// unwraps by long convention, but `pool-get-unwrapped` is a ratcheting census
/// rule and a new fixture must not raise its count.
#[test]
fn channel_authority_column_survives_every_replay_with_its_data(
) -> Result<(), personas_core::error::AppError> {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get()?;
    assert!(has_column(&conn, "team_channel_messages", "authority").unwrap());

    conn.execute_batch(
        "INSERT INTO persona_teams (id, name, created_at, updated_at)
            VALUES ('t1', 'T', datetime('now'), datetime('now'));
         INSERT INTO team_channel_messages
            (id, team_id, author_kind, body, consumer, authority, created_at)
            VALUES ('tcm-1', 't1', 'persona', 'ship it', 'inject', 'directive',
                    '2026-01-01T00:00:00Z');
         INSERT INTO team_channel_messages
            (id, team_id, author_kind, body, consumer, created_at)
            VALUES ('tcm-2', 't1', 'persona', 'aside', 'inject', '2026-01-01T00:00:00Z');",
    )
    .unwrap();

    // Two more boots.
    for _ in 0..2 {
        crate::migrations::run(&conn).unwrap();
        run_incremental(&conn).unwrap();
    }

    let authority = |id: &str| -> Option<String> {
        conn.query_row(
            "SELECT authority FROM team_channel_messages WHERE id = ?1",
            [id],
            |r| r.get("authority"),
        )
        .unwrap()
    };
    assert_eq!(authority("tcm-1").as_deref(), Some("directive"));
    assert_eq!(
        authority("tcm-2"),
        None,
        "a row that declared no authority must not be backfilled into one"
    );
    Ok(())
}

/// `source='ai-compose'` is what the Factory measurement-setup compose run
/// writes. Until the CHECK was widened SQLite rejected every one of them,
/// and the background writer swallowed the error — so the assertion that
/// matters is that the value is now *accepted*, on a fresh install and on a
/// legacy database that still carries the narrow CHECK.
#[test]
fn ai_compose_is_an_accepted_measurement_source() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1','P','/tmp/ai-compose');
         INSERT INTO dev_kpis (id, project_id, name, category, measure_kind, unit, direction)
            VALUES ('k1','p1','Coverage','technical','codebase','%','up');",
    )
    .unwrap();

    conn.execute(
        "INSERT INTO dev_kpi_measurements (id, kpi_id, value, source, env, evidence)
         VALUES ('m1','k1',61.5,'ai-compose','production','{\"cmd\":\"npx vitest run\"}')",
        [],
    )
    .expect("an AI-composed reading must be storable");

    // The widening is additive, never a hole: an invented source is still
    // refused, so the column keeps meaning something.
    assert!(
        conn.execute(
            "INSERT INTO dev_kpi_measurements (id, kpi_id, value, source)
             VALUES ('m2','k1',1.0,'vibes')",
            [],
        )
        .is_err(),
        "the CHECK must still reject a source nothing writes",
    );
}

/// The rebuild copies from the table's OWN stored DDL, so a column added by
/// a later migration must survive it — a hand-written column list would
/// silently drop the data. Simulates a legacy DB by narrowing the CHECK back
/// down and adding a column the rebuild code has never heard of.
#[test]
fn widening_the_measurement_source_preserves_rows_and_later_columns() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1','P','/tmp/widen');
         INSERT INTO dev_kpis (id, project_id, name, category, measure_kind, unit, direction)
            VALUES ('k1','p1','Coverage','technical','codebase','%','up');",
    )
    .unwrap();

    // Rewind to the pre-widening shape, plus a "future" column.
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         DROP TABLE dev_kpi_measurements;
         CREATE TABLE dev_kpi_measurements (
            id          TEXT PRIMARY KEY,
            kpi_id      TEXT NOT NULL REFERENCES dev_kpis(id) ON DELETE CASCADE,
            value       REAL NOT NULL,
            measured_at TEXT NOT NULL DEFAULT (datetime('now')),
            source      TEXT NOT NULL DEFAULT 'manual'
                        CHECK(source IN ('evaluator','manual','scan','health_snapshot','simulation')),
            env         TEXT NOT NULL DEFAULT 'production'
                        CHECK(env IN ('local','test','production')),
            evidence    TEXT,
            note        TEXT
         );
         ALTER TABLE dev_kpi_measurements ADD COLUMN confidence REAL;
         CREATE INDEX idx_dev_kpi_measurements_kpi
            ON dev_kpi_measurements(kpi_id, measured_at DESC);
         INSERT INTO dev_kpi_measurements (id, kpi_id, value, source, evidence, confidence)
            VALUES ('old','k1',40.0,'evaluator','{\"cmd\":\"legacy\"}',0.75);
         PRAGMA foreign_keys = ON;",
    )
    .unwrap();
    assert!(conn
        .execute(
            "INSERT INTO dev_kpi_measurements (id, kpi_id, value, source)
             VALUES ('pre','k1',1.0,'ai-compose')",
            [],
        )
        .is_err());

    run_incremental(&conn).unwrap();

    let (value, evidence, confidence): (f64, Option<String>, Option<f64>) = conn
        .query_row(
            "SELECT value, evidence, confidence FROM dev_kpi_measurements WHERE id = 'old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("the legacy row survived the rebuild");
    assert_eq!(value, 40.0);
    assert_eq!(evidence.as_deref(), Some("{\"cmd\":\"legacy\"}"));
    assert_eq!(
        confidence,
        Some(0.75),
        "a column the rebuild code never knew about must ride along with its data",
    );
    assert!(
        has_index(&conn, "idx_dev_kpi_measurements_kpi").unwrap(),
        "the index is replayed after the rename",
    );
    conn.execute(
        "INSERT INTO dev_kpi_measurements (id, kpi_id, value, source, env, evidence)
         VALUES ('m1','k1',61.5,'ai-compose','production','{}')",
        [],
    )
    .expect("the widened CHECK now accepts the composed source");

    // Replay must be a no-op, not a second rebuild.
    run_incremental(&conn).unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM dev_kpi_measurements", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        rows, 2,
        "re-running the migration must not duplicate or drop rows"
    );
}

// ------------------------------------------------- dev_goals.status ----

/// Rewind `dev_goals` to the unconstrained TEXT column and seed it with the
/// given `(id, status)` rows, simulating a database written before the
/// CHECK existed.
fn legacy_goals_table(conn: &Connection, rows: &[(&str, &str)]) {
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         INSERT INTO dev_projects (id, name, root_path) VALUES ('p1','P','/tmp/goal-status');
         DROP TABLE dev_goals;
         CREATE TABLE dev_goals (
           id             TEXT PRIMARY KEY,
           project_id     TEXT NOT NULL REFERENCES dev_projects(id) ON DELETE CASCADE,
           parent_goal_id TEXT REFERENCES dev_goals(id) ON DELETE SET NULL,
           context_id     TEXT,
           order_index    INTEGER NOT NULL DEFAULT 0,
           title          TEXT NOT NULL,
           description    TEXT,
           status         TEXT NOT NULL DEFAULT 'open',
           progress       INTEGER DEFAULT 0,
           target_date    TEXT,
           started_at     TEXT,
           completed_at   TEXT,
           created_at     TEXT NOT NULL DEFAULT (datetime('now')),
           updated_at     TEXT NOT NULL DEFAULT (datetime('now'))
         );
         ALTER TABLE dev_goals ADD COLUMN kpi_id TEXT;
         CREATE INDEX idx_dev_goals_project ON dev_goals(project_id);
         CREATE INDEX idx_dev_goals_status  ON dev_goals(status);
         CREATE INDEX idx_dev_goals_parent  ON dev_goals(parent_goal_id);
         PRAGMA foreign_keys = ON;",
    )
    .unwrap();
    for (i, (id, status)) in rows.iter().enumerate() {
        conn.execute(
            "INSERT INTO dev_goals (id, project_id, title, status, kpi_id)
             VALUES (?1, 'p1', ?2, ?3, ?4)",
            rusqlite::params![id, format!("goal {i}"), status, format!("kpi-{i}")],
        )
        .unwrap();
    }
}

fn status_of(conn: &Connection, id: &str) -> String {
    conn.query_row(
        "SELECT status FROM dev_goals WHERE id = ?1",
        rusqlite::params![id],
        |r| r.get(0),
    )
    .unwrap()
}

/// Every legacy spelling `normalizeGoalStatus` already folds must survive
/// the migration as its canonical form. A CHECK that rejected them would
/// brick the launch of any install that has one.
#[test]
fn legacy_goal_status_aliases_migrate_to_their_canonical_form() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    legacy_goals_table(
        &conn,
        &[
            ("g-running", "running"),
            ("g-matching", "matching"),
            ("g-underscore", "in_progress"),
            ("g-review", "review"),
            ("g-awaiting-review", "awaiting_review"),
            ("g-completed", "completed"),
            ("g-skipped", "skipped"),
            ("g-queued", "queued"),
            ("g-open", "open"),
            ("g-accept", "awaiting_acceptance"),
        ],
    );

    run_incremental(&conn).unwrap();

    for (id, expected) in [
        ("g-running", "in-progress"),
        ("g-matching", "in-progress"),
        ("g-underscore", "in-progress"),
        ("g-review", "blocked"),
        ("g-awaiting-review", "blocked"),
        ("g-completed", "done"),
        ("g-skipped", "done"),
        ("g-queued", "open"),
        ("g-open", "open"),
        ("g-accept", "awaiting_acceptance"),
    ] {
        assert_eq!(status_of(&conn, id), expected, "{id} migrated wrong");
    }
    // The rebuild preserved the ALTER-added column and the indexes.
    let kpi_id: Option<String> = conn
        .query_row(
            "SELECT kpi_id FROM dev_goals WHERE id = 'g-running'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kpi_id.as_deref(), Some("kpi-0"));
    for idx in [
        "idx_dev_goals_project",
        "idx_dev_goals_status",
        "idx_dev_goals_parent",
    ] {
        assert!(has_index(&conn, idx).unwrap(), "{idx} was not replayed");
    }
}

/// The point of the constraint: a writer that bypasses the canonical set is
/// stopped at the boundary instead of silently mis-laning a goal forever.
#[test]
fn a_non_canonical_goal_status_is_rejected_at_the_db_boundary() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    conn.execute(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1','P','/tmp/goal-reject')",
        [],
    )
    .unwrap();

    for bad in ["in_progress", "running", "completed", "", "whatever"] {
        let err = conn.execute(
            "INSERT INTO dev_goals (id, project_id, title, status)
             VALUES ('bad','p1','t',?1)",
            rusqlite::params![bad],
        );
        assert!(err.is_err(), "status {bad:?} must be refused by the CHECK");
    }
    for good in crate::repos::dev_tools::CANONICAL_GOAL_STATUSES {
        conn.execute(
            "INSERT INTO dev_goals (id, project_id, title, status)
             VALUES (?1,'p1','t',?2)",
            rusqlite::params![format!("ok-{good}"), good],
        )
        .unwrap_or_else(|e| panic!("canonical status {good:?} must be accepted: {e}"));
    }
}

/// A status nothing maps is REPORTED — a goal signal carrying the original
/// value, not a silent rewrite — and the migration still completes, because
/// it runs on every launch and must never brick one.
#[test]
fn an_unmappable_goal_status_is_reported_rather_than_quietly_defaulted() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    legacy_goals_table(
        &conn,
        &[("g-weird", "escalated-to-legal"), ("g-fine", "running")],
    );

    run_incremental(&conn).unwrap();

    assert_eq!(status_of(&conn, "g-weird"), "open");
    let (kind, message): (String, String) = conn
        .query_row(
            "SELECT signal_type, message FROM dev_goal_signals WHERE goal_id = 'g-weird'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the unmappable value must leave a trace on the goal itself");
    assert_eq!(kind, "status_unmappable");
    assert!(
        message.contains("escalated-to-legal"),
        "the report must carry the ORIGINAL value, or it buried the bug: {message}",
    );
    // A mappable neighbour is untouched by the anomaly path.
    assert_eq!(status_of(&conn, "g-fine"), "in-progress");
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM dev_goal_signals", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1,
        "only the unmappable row is reported",
    );
}

/// Re-running is a no-op: the guard reads the stored DDL, so a second and
/// third launch neither rebuild the table nor re-report anything.
#[test]
fn re_running_the_goal_status_migration_changes_nothing() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    legacy_goals_table(
        &conn,
        &[("g-weird", "escalated-to-legal"), ("g-run", "running")],
    );

    run_incremental(&conn).unwrap();
    let ddl_after_first: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='dev_goals'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    run_incremental(&conn).unwrap();
    run_incremental(&conn).unwrap();

    let ddl_after_third: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='dev_goals'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        ddl_after_first, ddl_after_third,
        "the replay rebuilt the table again"
    );
    assert_eq!(
        ddl_after_third.matches("CHECK(status IN").count(),
        1,
        "a replay must not stack a second CHECK onto the column",
    );
    assert_eq!(status_of(&conn, "g-run"), "in-progress");
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM dev_goal_signals", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1,
        "the anomaly is reported once, not once per launch",
    );
}

/// The retired DB skills system ("System A") must be absent from a fresh
/// database: the CREATE was removed from initial.rs, so a fresh install
/// never creates `skills` / `skill_components` / `persona_skills`.
#[test]
fn fresh_database_has_no_db_skills_tables() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    for table in ["skills", "skill_components", "persona_skills"] {
        assert!(
            !has_table(&conn, table).unwrap(),
            "retired DB skills table `{table}` was created on a fresh install"
        );
    }
}

/// The guarded-drop retirement migration removes the three legacy tables
/// when they are EMPTY, but preserves any table that still holds rows
/// (never delete user data). Simulates a legacy database by recreating the
/// old schema, then replays `run_incremental`.
#[test]
fn retire_db_skills_drops_empty_but_preserves_nonempty() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();

    // Recreate the legacy System-A schema on top of the fresh DB.
    conn.execute_batch(
        "CREATE TABLE skills (
            id TEXT PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL DEFAULT '1.0.0',
            description TEXT, category TEXT, is_builtin INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now')), UNIQUE(name, version));
         CREATE TABLE skill_components (
            id TEXT PRIMARY KEY,
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            component_type TEXT NOT NULL, component_data TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT (datetime('now')));
         CREATE TABLE persona_skills (
            id TEXT PRIMARY KEY, persona_id TEXT NOT NULL,
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            enabled INTEGER NOT NULL DEFAULT 1, config TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')), UNIQUE(persona_id, skill_id));",
    )
    .unwrap();

    // Case 1: all empty → all dropped on replay.
    run_incremental(&conn).unwrap();
    for table in ["skills", "skill_components", "persona_skills"] {
        assert!(
            !has_table(&conn, table).unwrap(),
            "empty legacy table `{table}` was not dropped by the retirement migration"
        );
    }

    // Case 2: a non-empty `skills` table must be preserved.
    conn.execute_batch(
        "CREATE TABLE skills (
            id TEXT PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL DEFAULT '1.0.0',
            description TEXT, category TEXT, is_builtin INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now')), UNIQUE(name, version));",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO skills (id, name) VALUES ('s1', 'user skill')",
        [],
    )
    .unwrap();
    run_incremental(&conn).unwrap();
    assert!(
        has_table(&conn, "skills").unwrap(),
        "non-empty legacy `skills` table was deleted — user data lost"
    );
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM skills", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1, "user skill row was lost");
}

// -- Dangling foreign-key targets ----------------------------------------

/// The static gate proposed in `docs/concepts/golden-paths/schema-change.md`
/// ("The missing gate", difference set C), as a runtime assertion over the
/// database the real chain actually builds.
///
/// SQLite resolves foreign-key targets LAZILY: `REFERENCES nonexistent(id)`
/// succeeds at `CREATE TABLE` and only raises `no such table:
/// main.nonexistent` on the first `INSERT` under `foreign_keys = ON`. And
/// `PRAGMA foreign_key_check` is structurally blind to it on an EMPTY child
/// table — which a table whose every insert fails always is — so
/// `migration_chain_is_idempotent_on_rerun`'s FK assertion passes straight
/// over the defect. This query is what sees it.
///
/// `mcp_gateway_members` -> `credentials` shipped 2026-04-08 and made the
/// whole gateway-membership feature dead on arrival on every install.
#[test]
fn no_foreign_key_points_at_a_missing_table() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();

    let mut stmt = conn
        .prepare(
            "SELECT m.name, fk.\"table\"
               FROM sqlite_master m
               JOIN pragma_foreign_key_list(m.name) fk
              WHERE m.type = 'table'
                AND fk.\"table\" NOT IN (
                      SELECT name FROM sqlite_master WHERE type = 'table')",
        )
        .unwrap();
    let dangling: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    // Assert the instrument before the result: a database with no tables
    // would produce an empty list and a false pass.
    let table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        table_count > 200,
        "only {table_count} tables in the fresh schema — the chain did not run, \
         so this test proves nothing"
    );
    let fk_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master m
               JOIN pragma_foreign_key_list(m.name) fk
              WHERE m.type = 'table'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        fk_count > 50,
        "only {fk_count} foreign keys found — the pragma join is broken, not the schema"
    );

    assert!(
        dangling.is_empty(),
        "foreign keys point at tables that do not exist (child -> phantom parent): {dangling:?}. \
         Every INSERT into those children fails at runtime under foreign_keys = ON."
    );
}

/// The behavioural half: the gateway-membership feature must actually work.
/// `add_member`'s INSERT is the statement that has been raising
/// `no such table: main.credentials` since 2026-04-08.
#[test]
fn mcp_gateway_members_accepts_an_insert_under_foreign_keys_on() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();

    let fk_on: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        fk_on, 1,
        "test connection has FK enforcement off — proves nothing"
    );

    conn.execute_batch(
        "INSERT INTO persona_credentials
            (id, name, service_type, encrypted_data, iv, created_at, updated_at)
         VALUES ('gw', 'Gateway', 'mcp_gateway', 'x', 'y', '2026-01-01', '2026-01-01'),
                ('mem', 'Member', 'mcp', 'x', 'y', '2026-01-01', '2026-01-01');",
    )
    .unwrap();

    conn.execute(
        "INSERT INTO mcp_gateway_members
            (id, gateway_credential_id, member_credential_id, display_name, enabled, sort_order)
         VALUES ('m1', 'gw', 'mem', 'Member', 1, 0)",
        [],
    )
    .expect("adding a gateway member must succeed");

    // The FK must also be live, not merely non-dangling.
    let orphan = conn.execute(
        "INSERT INTO mcp_gateway_members
            (id, gateway_credential_id, member_credential_id, display_name, enabled, sort_order)
         VALUES ('m2', 'gw', 'does-not-exist', 'Ghost', 1, 0)",
        [],
    );
    assert!(
        orphan.is_err(),
        "a member row referencing a missing credential was accepted — the FK is not enforced"
    );

    // ON DELETE CASCADE must reach through the repointed parent.
    conn.execute("DELETE FROM persona_credentials WHERE id = 'gw'", [])
        .unwrap();
    let left: i64 = conn
        .query_row("SELECT COUNT(*) FROM mcp_gateway_members", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0, "deleting the gateway credential did not cascade");
}

/// The upgrade path: a database that already carries the broken shape must
/// be repaired on its next boot, and must keep any rows it somehow holds.
/// Rows are inserted with FK enforcement off, because with it on the broken
/// table cannot be written to at all — which is the whole bug.
#[test]
fn legacy_mcp_gateway_members_fk_is_repaired_without_losing_rows() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();

    // Rebuild the table in its as-shipped (broken) shape.
    {
        let _guard = crate::FkDisabledGuard::new(&conn).unwrap();
        conn.execute_batch(
            "DROP TABLE mcp_gateway_members;
             CREATE TABLE IF NOT EXISTS mcp_gateway_members (
                 id                      TEXT PRIMARY KEY,
                 gateway_credential_id   TEXT NOT NULL,
                 member_credential_id    TEXT NOT NULL,
                 display_name            TEXT NOT NULL,
                 enabled                 INTEGER NOT NULL DEFAULT 1,
                 sort_order              INTEGER NOT NULL DEFAULT 0,
                 created_at              TEXT NOT NULL DEFAULT (datetime('now')),
                 FOREIGN KEY (gateway_credential_id) REFERENCES credentials(id) ON DELETE CASCADE,
                 FOREIGN KEY (member_credential_id) REFERENCES credentials(id) ON DELETE CASCADE,
                 UNIQUE (gateway_credential_id, member_credential_id)
             );
             CREATE INDEX IF NOT EXISTS idx_mcp_gateway_members_gw ON mcp_gateway_members(gateway_credential_id);
             CREATE INDEX IF NOT EXISTS idx_mcp_gateway_members_member ON mcp_gateway_members(member_credential_id);
             INSERT INTO persona_credentials
                 (id, name, service_type, encrypted_data, iv, created_at, updated_at)
             VALUES ('gw', 'Gateway', 'mcp_gateway', 'x', 'y', '2026-01-01', '2026-01-01'),
                    ('mem', 'Member', 'mcp', 'x', 'y', '2026-01-01', '2026-01-01');
             INSERT INTO mcp_gateway_members
                 (id, gateway_credential_id, member_credential_id, display_name, enabled, sort_order)
             VALUES ('legacy', 'gw', 'mem', 'Legacy member', 1, 3);",
        )
        .unwrap();
    }
    assert_eq!(
        dangling_fk_count(&conn, "mcp_gateway_members").unwrap(),
        2,
        "fixture did not reproduce the broken shape"
    );

    // Next launch.
    run_incremental(&conn).expect("repair migration must not abort boot");

    assert_eq!(
        dangling_fk_count(&conn, "mcp_gateway_members").unwrap(),
        0,
        "the dangling foreign keys were not repaired"
    );
    let (display, sort): (String, i64) = conn
        .query_row(
            "SELECT display_name, sort_order FROM mcp_gateway_members WHERE id = 'legacy'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the pre-existing member row was destroyed by the rebuild");
    assert_eq!(display, "Legacy member");
    assert_eq!(sort, 3, "column order was not preserved by the rebuild");

    // Indexes survive the DROP/RENAME.
    assert!(has_index(&conn, "idx_mcp_gateway_members_gw").unwrap());
    assert!(has_index(&conn, "idx_mcp_gateway_members_member").unwrap());

    // And the guard holds: a replay must not rebuild again.
    run_incremental(&conn).expect("replay after repair must be a no-op");
    assert_eq!(dangling_fk_count(&conn, "mcp_gateway_members").unwrap(), 0);
}

/// The three `pending_auth_*` columns were deleted, not corrected to
/// `persona_executions`, because nothing reads or writes them. Pin that:
/// if the JIT-OAuth runner integration is ever built it must add its own
/// guarded step rather than resurrecting the swallowed ALTERs.
#[test]
fn pending_auth_scaffolding_columns_are_gone() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    for col in [
        "pending_auth_url",
        "pending_auth_started_at",
        "pending_auth_credential_id",
    ] {
        assert!(
            !has_column(&conn, "persona_executions", col).unwrap(),
            "{col} is back on persona_executions with no reader — \
             add the reader in the same change or drop the column"
        );
    }
    assert!(
        !has_table(&conn, "executions").unwrap(),
        "an `executions` table now exists; the deleted ALTERs targeted it by mistake \
         and the comment explaining the deletion needs revisiting"
    );
}

/// The Reports rebrand (e10) must converge the upgrade path onto the shape
/// fresh installs get from schema.rs. Simulate a legacy DB: the renamed
/// tables already exist (created empty by this boot's schema batch — which
/// `init_test_db` replays), while the data still sits in `persona_messages` /
/// `persona_message_deliveries` in their oldest shape (no thread_id, no
/// use_case_id). Replaying the boot chain must copy every row across, drop
/// the legacy tables, and be idempotent on a second replay.
#[test]
fn reports_rename_copies_legacy_rows_and_drops_old_tables() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    conn.execute_batch(
        "INSERT INTO personas (id, name, system_prompt, created_at, updated_at)
            VALUES ('per-1', 'P', 'sp', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         CREATE TABLE persona_messages (
            id           TEXT PRIMARY KEY,
            persona_id   TEXT NOT NULL,
            execution_id TEXT,
            title        TEXT,
            content      TEXT NOT NULL,
            content_type TEXT NOT NULL DEFAULT 'text',
            priority     TEXT NOT NULL DEFAULT 'normal',
            is_read      INTEGER NOT NULL DEFAULT 0,
            metadata     TEXT,
            created_at   TEXT NOT NULL,
            read_at      TEXT
         );
         CREATE TABLE persona_message_deliveries (
            id            TEXT PRIMARY KEY,
            message_id    TEXT NOT NULL REFERENCES persona_messages(id) ON DELETE CASCADE,
            channel_type  TEXT NOT NULL,
            status        TEXT NOT NULL DEFAULT 'pending',
            error_message TEXT,
            external_id   TEXT,
            delivered_at  TEXT,
            created_at    TEXT NOT NULL
         );
         INSERT INTO persona_messages (id, persona_id, title, content, created_at)
            VALUES ('msg-1', 'per-1', 'Weekly digest', 'body', '2026-01-02T00:00:00Z');
         INSERT INTO persona_messages (id, persona_id, title, content, created_at)
            VALUES ('msg-orphan', 'per-GONE', 'stray', 'body', '2026-01-02T00:00:00Z');
         INSERT INTO persona_message_deliveries (id, message_id, channel_type, created_at)
            VALUES ('del-1', 'msg-1', 'desktop', '2026-01-02T00:00:01Z');",
    )
    .unwrap();

    // Replay the boot chain twice — the second pass must be a no-op.
    for _ in 0..2 {
        crate::migrations::run(&conn).unwrap();
        run_incremental(&conn).unwrap();
    }

    assert!(!has_table(&conn, "persona_messages").unwrap());
    assert!(!has_table(&conn, "persona_message_deliveries").unwrap());

    let (id, title, thread_id, use_case_id): (String, String, Option<String>, Option<String>) =
        conn.query_row(
            "SELECT id, title, thread_id, use_case_id FROM persona_reports WHERE id = 'msg-1'",
            [],
            |r| {
                Ok((
                    r.get("id")?,
                    r.get("title")?,
                    r.get("thread_id")?,
                    r.get("use_case_id")?,
                ))
            },
        )
        .unwrap();
    assert_eq!(id, "msg-1");
    assert_eq!(title, "Weekly digest");
    assert_eq!(thread_id, None, "legacy rows never had a thread stamped");
    assert_eq!(use_case_id, None);

    // The orphan (parent persona gone) is scrubbed, not carried, so the
    // copy can run with FK enforcement on.
    let orphans: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM persona_reports WHERE id = 'msg-orphan'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orphans, 0);

    let delivery: String = conn
        .query_row(
            "SELECT message_id FROM persona_report_deliveries WHERE id = 'del-1'",
            [],
            |r| r.get("message_id"),
        )
        .unwrap();
    assert_eq!(delivery, "msg-1");

    // Index names converged on the persona_reports-based set.
    assert!(has_index(&conn, "idx_prpt_created").unwrap());
    assert!(!has_index(&conn, "idx_pmsg_created").unwrap());
}

/// `e13_execution_numeric_repair`: SQLite's INTEGER affinity converts a bound
/// string only when the conversion is LOSSLESS, so `'mock'` and a timestamp sit
/// unconverted in columns declared `INTEGER NOT NULL DEFAULT 0`. rusqlite then
/// refuses the read (`InvalidColumnType(15, "cache_read_tokens", Text)`), and
/// because `row_to_execution` is behind every full-row read, one poisoned row
/// blanks every execution surface.
///
/// The repair must (a) collapse un-parseable text to the column's own default,
/// (b) PRESERVE a genuinely mis-bound number rather than zeroing it, (c) leave
/// honest rows untouched, and (d) be a no-op on replay — the chain runs on
/// every boot.
#[test]
fn numeric_repair_fixes_text_in_execution_columns_and_keeps_real_numbers() {
    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    conn.execute_batch(
        "INSERT INTO personas (id, name, system_prompt, created_at, updated_at)
            VALUES ('p-poison', 'P', 'sp', datetime('now'), datetime('now'));
         INSERT INTO persona_executions
            (id, persona_id, status, created_at, input_tokens, output_tokens, cost_usd,
             duration_ms, retry_count, log_truncated, is_simulation,
             cache_read_tokens, cache_creation_tokens)
            VALUES ('x-poison', 'p-poison', 'completed', '2026-08-24 15:07:05',
                    '512', 'mock', 'mock', 'mock', 'mock', '2026-08-24 15:07:05',
                    '2026-08-24 15:07:05', 'mock', '2026-08-24 15:07:05');
         INSERT INTO persona_executions
            (id, persona_id, status, created_at, input_tokens, output_tokens, cost_usd,
             duration_ms, cache_read_tokens)
            VALUES ('x-clean', 'p-poison', 'completed', '2026-08-24 15:07:05',
                    7, 9, 0.5, 1200, 33);",
    )
    .unwrap();

    // The columns really did keep TEXT — if SQLite had coerced them there
    // would be nothing to repair and this test would prove nothing.
    let text_cols: i64 = conn
        .query_row(
            "SELECT COUNT(*) AS n FROM persona_executions
              WHERE id = 'x-poison' AND typeof(cache_read_tokens) = 'text'",
            [],
            |r| r.get("n"),
        )
        .unwrap();
    assert_eq!(text_cols, 1, "precondition: the column holds TEXT");

    run_incremental(&conn).unwrap();
    // Replay — the chain runs at every boot and must not re-fire or drift.
    run_incremental(&conn).unwrap();

    let poisoned: (i64, i64, f64, Option<i64>, i64, i64, i64, i64) = conn
        .query_row(
            "SELECT input_tokens, output_tokens, cost_usd, duration_ms, retry_count,
                    log_truncated, is_simulation, cache_read_tokens
               FROM persona_executions WHERE id = 'x-poison'",
            [],
            |r| {
                Ok((
                    r.get("input_tokens")?,
                    r.get("output_tokens")?,
                    r.get("cost_usd")?,
                    r.get("duration_ms")?,
                    r.get("retry_count")?,
                    r.get("log_truncated")?,
                    r.get("is_simulation")?,
                    r.get("cache_read_tokens")?,
                ))
            },
        )
        .expect("every numeric column must read back as a number");
    assert_eq!(poisoned.0, 512, "a canonical numeric string is preserved");
    assert_eq!(poisoned.1, 0, "'mock' collapses to the column default");
    assert_eq!(poisoned.2, 0.0);
    assert_eq!(poisoned.3, None, "a nullable column collapses to NULL");
    assert_eq!(poisoned.4, 0);
    assert_eq!(poisoned.5, 0, "a timestamp is not a truthy boolean");
    assert_eq!(poisoned.6, 0);
    assert_eq!(poisoned.7, 0);

    let clean: (i64, i64, f64, Option<i64>, i64) = conn
        .query_row(
            "SELECT input_tokens, output_tokens, cost_usd, duration_ms, cache_read_tokens
               FROM persona_executions WHERE id = 'x-clean'",
            [],
            |r| {
                Ok((
                    r.get("input_tokens")?,
                    r.get("output_tokens")?,
                    r.get("cost_usd")?,
                    r.get("duration_ms")?,
                    r.get("cache_read_tokens")?,
                ))
            },
        )
        .unwrap();
    assert_eq!(clean, (7, 9, 0.5, Some(1200), 33), "honest rows untouched");
}

/// A dev project registered before the one-team-per-project rule existed has
/// `team_id` NULL; one whose team was later deleted has a **dangling** id (the
/// column carries no FK). Both are the same defect from the reader's side, so
/// the backfill must repair both, name each team after its own project, and
/// converge — a second and third replay must not mint a second team.
#[test]
fn every_dev_project_owns_a_team_named_after_it_after_the_backfill() {
    use crate::PoolExt;
    let pool = crate::init_test_db().unwrap();
    // `pool.conn(label)` rather than a bare `pool.get()` — the repo's own
    // instrumented checkout (`connection-pool-pragmas`).
    let conn = pool.conn("test:project_team_backfill").unwrap();
    // Legacy shape: written directly, bypassing `register_project` (which is
    // the live door for the invariant) exactly as a pre-rule install would.
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p-null', 'Personas', '/tmp/p-null');
         INSERT INTO dev_projects (id, name, root_path, team_id) VALUES ('p-dangling', 'Brainiac', '/tmp/p-dangling', 'team-that-was-deleted');
         INSERT INTO dev_projects (id, name, root_path) VALUES ('p-blank', '   ', '/tmp/p-blank');",
    )
    .unwrap();

    run_incremental(&conn).expect("backfill must run");
    // Replay twice more — the whole point of a self-probing step.
    run_incremental(&conn).expect("2nd replay");
    run_incremental(&conn).expect("3rd replay");

    let team_of = |project: &str| -> (String, String) {
        conn.query_row(
            "SELECT t.id, t.name FROM dev_projects p JOIN persona_teams t ON t.id = p.team_id
              WHERE p.id = ?1",
            [project],
            |r| Ok((r.get("id")?, r.get("name")?)),
        )
        .unwrap_or_else(|e| panic!("{project} has no resolvable team: {e}"))
    };

    assert_eq!(team_of("p-null").1, "Personas");
    assert_eq!(team_of("p-dangling").1, "Brainiac");
    assert_eq!(
        team_of("p-blank").1,
        "Project",
        "a whitespace-only project name still yields a team the name validator accepts"
    );

    let unlinked: i64 = conn
        .query_row(
            "SELECT COUNT(*) AS n FROM dev_projects p
              WHERE p.team_id IS NULL OR TRIM(p.team_id) = ''
                 OR NOT EXISTS (SELECT 1 FROM persona_teams t WHERE t.id = p.team_id)",
            [],
            |r| r.get("n"),
        )
        .unwrap();
    assert_eq!(unlinked, 0, "the step's own postcondition");

    let teams: i64 = conn
        .query_row("SELECT COUNT(*) AS n FROM persona_teams", [], |r| {
            r.get("n")
        })
        .unwrap();
    assert_eq!(teams, 3, "three replays must mint exactly three teams");
}

/// e28 — the retired Workspace Knowledge tables never appear on a fresh
/// database, and a LEGACY database that still carries them, with data, loses
/// all nine on the next boot without touching the workspace and project they
/// hung off. The chain is then replayed twice more: it runs on every launch,
/// and a CREATE surviving in an older era would show up here as a table that
/// comes back.
#[test]
fn retire_workspace_knowledge_drops_the_library_and_keeps_workspaces() {
    use super::e28_retire_workspace_knowledge::RETIRED_KNOWLEDGE_TABLES;

    let pool = crate::init_test_db().unwrap();
    let conn = pool.get().unwrap();
    for table in RETIRED_KNOWLEDGE_TABLES {
        assert!(
            !has_table(&conn, table).unwrap(),
            "a fresh database still creates the retired table `{table}`"
        );
    }

    // Reconstruct the legacy shape: the DDL the retired steps used to run
    // (trimmed to the columns these rows need), plus the index that made
    // context_state the biggest table on the operator's machine.
    conn.execute_batch(
        "INSERT INTO dev_workspaces (id, name, created_at, updated_at)
            VALUES ('ws1', 'Bank', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/p1');
         UPDATE dev_projects SET workspace_id = 'ws1' WHERE id = 'p1';
         CREATE TABLE workspace_knowledge (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES dev_workspaces(id) ON DELETE CASCADE,
            title TEXT NOT NULL
         );
         CREATE INDEX idx_workspace_knowledge_ws_status ON workspace_knowledge(workspace_id);
         CREATE TABLE workspace_practice_adoption (
            practice_id TEXT NOT NULL REFERENCES workspace_knowledge(id) ON DELETE CASCADE,
            project_id  TEXT NOT NULL REFERENCES dev_projects(id) ON DELETE CASCADE,
            PRIMARY KEY (practice_id, project_id)
         );
         CREATE TABLE workspace_practice_context_state (
            practice_id TEXT NOT NULL REFERENCES workspace_knowledge(id) ON DELETE CASCADE,
            project_id  TEXT NOT NULL REFERENCES dev_projects(id) ON DELETE CASCADE,
            context_id  TEXT NOT NULL
         );
         CREATE INDEX idx_wpcs_project ON workspace_practice_context_state(project_id, practice_id);
         CREATE TABLE workspace_pattern_edges (
            from_id TEXT NOT NULL REFERENCES workspace_knowledge(id) ON DELETE CASCADE,
            to_id   TEXT NOT NULL REFERENCES workspace_knowledge(id) ON DELETE CASCADE
         );
         CREATE TABLE workspace_playbooks (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES dev_workspaces(id) ON DELETE CASCADE
         );
         CREATE TABLE workspace_playbook_patterns (
            playbook_id TEXT NOT NULL REFERENCES workspace_playbooks(id) ON DELETE CASCADE,
            practice_id TEXT NOT NULL REFERENCES workspace_knowledge(id) ON DELETE CASCADE
         );
         CREATE TABLE workspace_knowledge_evidence (
            id TEXT PRIMARY KEY,
            knowledge_id TEXT NOT NULL REFERENCES workspace_knowledge(id) ON DELETE CASCADE
         );
         CREATE TABLE workspace_consult_log (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES dev_workspaces(id) ON DELETE CASCADE
         );
         CREATE TABLE workspace_harvest_coverage (
            project_id TEXT NOT NULL REFERENCES dev_projects(id) ON DELETE CASCADE,
            scope_id   TEXT NOT NULL,
            PRIMARY KEY (project_id, scope_id)
         );
         INSERT INTO workspace_knowledge (id, workspace_id, title) VALUES ('k1', 'ws1', 'T');
         INSERT INTO workspace_practice_adoption (practice_id, project_id) VALUES ('k1', 'p1');
         INSERT INTO workspace_practice_context_state (practice_id, project_id, context_id)
            VALUES ('k1', 'p1', 'c1');
         INSERT INTO workspace_pattern_edges (from_id, to_id) VALUES ('k1', 'k1');
         INSERT INTO workspace_playbooks (id, workspace_id) VALUES ('pb1', 'ws1');
         INSERT INTO workspace_playbook_patterns (playbook_id, practice_id) VALUES ('pb1', 'k1');
         INSERT INTO workspace_knowledge_evidence (id, knowledge_id) VALUES ('e1', 'k1');
         INSERT INTO workspace_consult_log (id, workspace_id) VALUES ('cl1', 'ws1');
         INSERT INTO workspace_harvest_coverage (project_id, scope_id) VALUES ('p1', 'repo-global');",
    )
    .unwrap();

    run_incremental(&conn).expect("retirement must not abort boot");

    for table in RETIRED_KNOWLEDGE_TABLES {
        assert!(
            !has_table(&conn, table).unwrap(),
            "`{table}` survived the retirement"
        );
    }
    for index in ["idx_wpcs_project", "idx_workspace_knowledge_ws_status"] {
        assert!(
            !has_index(&conn, index).unwrap(),
            "index `{index}` survived"
        );
    }
    // What the library hung off is untouched.
    let workspace: String = conn
        .query_row(
            "SELECT name FROM dev_workspaces WHERE id = 'ws1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(workspace, "Bank");
    let member_of: Option<String> = conn
        .query_row(
            "SELECT workspace_id FROM dev_projects WHERE id = 'p1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(member_of.as_deref(), Some("ws1"));

    // Replay the whole boot chain twice: nothing may bring a table back.
    for _ in 0..2 {
        ensure_composite_fires_table(&conn).unwrap();
        run_incremental(&conn).unwrap();
    }
    for table in RETIRED_KNOWLEDGE_TABLES {
        assert!(
            !has_table(&conn, table).unwrap(),
            "`{table}` came back on replay"
        );
    }
}

// ── e30: dev_notes.milestone_id + the widened status CHECK + dev_note_runs ──

/// The rebuild is a DROP + RENAME, so replaying it must be a no-op — and the
/// cheapest proof that it was is that the table's own DDL is byte-identical
/// after three boots. A rebuild that ran twice would also have emptied the row
/// this seeds, so the row count is asserted too.
#[test]
fn re_running_the_dev_notes_milestone_migration_changes_nothing(
) -> Result<(), Box<dyn std::error::Error>> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    conn.execute_batch(
        "INSERT INTO dev_notes (id, title, body_md, status, order_index, created_at, updated_at)
            VALUES ('n1', 'Brief', '## body', 'draft', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    )
    .unwrap();

    let ddl_after_first: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='dev_notes'",
            [],
            |r| r.get("sql"),
        )
        .unwrap();
    assert!(
        ddl_after_first.contains("milestone_id"),
        "init_test_db must already carry the rebuild: {ddl_after_first}"
    );

    run_incremental(&conn).unwrap();
    run_incremental(&conn).unwrap();

    let ddl_after_third: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='dev_notes'",
            [],
            |r| r.get("sql"),
        )
        .unwrap();
    assert_eq!(
        ddl_after_first, ddl_after_third,
        "a replayed rebuild must not touch the table"
    );

    let (title, body): (String, String) = conn
        .query_row(
            "SELECT title, body_md FROM dev_notes WHERE id = 'n1'",
            [],
            |r| Ok((r.get("title")?, r.get("body_md")?)),
        )
        .unwrap();
    assert_eq!(title, "Brief");
    assert_eq!(body, "## body", "the copy carried every column across");
    assert!(has_index(&conn, "idx_dev_notes_milestone").unwrap());
    assert!(has_index(&conn, "idx_dev_notes_status_order").unwrap());
    Ok(())
}

/// The column CHECK is the vocabulary gate for every writer that does NOT go
/// through `NoteStatus::can_transition_to` — the management HTTP API, an
/// importer. It must accept exactly the eight tokens the enum names.
#[test]
fn the_dev_notes_status_check_accepts_eight_tokens_and_no_ninth(
) -> Result<(), Box<dyn std::error::Error>> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;

    for (i, status) in [
        "draft",
        "published",
        "in_progress",
        "completed",
        "archived",
        "scoped",
        "cut",
        "shipped",
    ]
    .iter()
    .enumerate()
    {
        conn.execute(
            "INSERT INTO dev_notes (id, title, status, order_index, created_at, updated_at)
             VALUES (?1, 'n', ?2, ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            rusqlite::params![format!("n{i}"), status, i as i64],
        )
        .unwrap_or_else(|e| panic!("`{status}` must be accepted: {e}"));
    }

    let err = conn.execute(
        "INSERT INTO dev_notes (id, title, status, order_index, created_at, updated_at)
         VALUES ('n9', 'n', 'pondered', 99, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        [],
    );
    assert!(err.is_err(), "a ninth token must be refused by the CHECK");
    Ok(())
}

/// 1:1, and the partial index is what enforces it — two briefs on one milestone
/// is a state no repo guard can be the only thing preventing.
#[test]
fn a_milestone_can_have_at_most_one_brief() -> Result<(), Box<dyn std::error::Error>> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/p1');
         INSERT INTO dev_milestones (id, project_id, name, status, created_at, updated_at)
            VALUES ('m1', 'p1', 'M1', 'planned', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_notes (id, project_id, milestone_id, title, status, order_index, created_at, updated_at)
            VALUES ('n1', 'p1', 'm1', 'brief', 'scoped', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    )
    .unwrap();

    let dup = conn.execute(
        "INSERT INTO dev_notes (id, project_id, milestone_id, title, status, order_index, created_at, updated_at)
         VALUES ('n2', 'p1', 'm1', 'second brief', 'scoped', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        [],
    );
    assert!(dup.is_err(), "a second brief on m1 must be refused");

    // But many UNLINKED notes coexist — that is why the index is partial.
    for i in 2..5 {
        conn.execute(
            "INSERT INTO dev_notes (id, title, status, order_index, created_at, updated_at)
             VALUES (?1, 'plain', 'draft', ?2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            rusqlite::params![format!("n{i}"), i as i64],
        )
        .unwrap();
    }
    Ok(())
}

/// The ledger's own vocabulary, and the cascade that keeps it from outliving
/// the note it describes.
#[test]
fn dev_note_runs_checks_its_vocabulary_and_cascades_with_the_note(
) -> Result<(), Box<dyn std::error::Error>> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    conn.execute_batch(
        "INSERT INTO dev_notes (id, title, status, order_index, created_at, updated_at)
            VALUES ('n1', 'brief', 'draft', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_note_runs (id, note_id, kind, status, started_at, created_at)
            VALUES ('r1', 'n1', 'ship_milestone', 'running', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    )
    .unwrap();

    assert!(
        conn.execute(
            "INSERT INTO dev_note_runs (id, note_id, kind, status, started_at, created_at)
             VALUES ('r2', 'n1', 'telepathy', 'running', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .is_err(),
        "an unknown run kind must be refused"
    );
    assert!(
        conn.execute(
            "INSERT INTO dev_note_runs (id, note_id, kind, status, started_at, created_at)
             VALUES ('r3', 'n1', 'note_task', 'pondering', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .is_err(),
        "an unknown run status must be refused"
    );

    conn.execute("DELETE FROM dev_notes WHERE id = 'n1'", [])
        .unwrap();
    let left: i64 = conn
        .query_row("SELECT COUNT(*) AS n FROM dev_note_runs", [], |r| {
            r.get("n")
        })
        .unwrap();
    assert_eq!(left, 0, "ON DELETE CASCADE");
    Ok(())
}

// ── e31: open milestones adopted as notepad briefs ─────────────────────────

/// Un-run the one-time backfill, so a test can seed a pre-migration database and
/// watch it happen. `init_test_db` copies a template that already ran the whole
/// chain, so the marker is always present in a fresh test db — without this,
/// every e31 test would be asserting against a step that had already been
/// skipped, and would pass whatever the step did.
fn clear_e31_marker(conn: &rusqlite::Connection) {
    conn.execute(
        "DELETE FROM app_settings WHERE key = ?1",
        [crate::settings_keys::MIGRATION_E31_NOTES_ADOPT_MILESTONES],
    )
    .unwrap();
}

/// The whole contract in one fixture: two open milestones (one cut, one not),
/// one shipped, one already briefed. Exactly the two open unbriefed ones are
/// minted, with the statuses their `cut_at` implies — a replay mints nothing,
/// and a milestone created AFTER the step ran is not adopted either, which is
/// the property a candidate-count probe could not have given.
#[test]
fn open_milestones_are_adopted_as_briefs_exactly_once() -> Result<(), Box<dyn std::error::Error>> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    clear_e31_marker(&conn);
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/p1');
         INSERT INTO dev_milestones (id, project_id, name, description, status, order_index, created_at, updated_at)
            VALUES ('m-scoped', 'p1', 'Onboard', 'the prose', 'planned', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_milestones (id, project_id, name, status, cut_at, order_index, created_at, updated_at)
            VALUES ('m-cut', 'p1', 'v1', 'active', '2026-02-02T00:00:00Z', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_milestones (id, project_id, name, status, shipped_at, order_index, created_at, updated_at)
            VALUES ('m-shipped', 'p1', 'v0', 'shipped', '2026-01-09T00:00:00Z', 2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_milestones (id, project_id, name, status, order_index, created_at, updated_at)
            VALUES ('m-briefed', 'p1', 'v2', 'planned', 3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
         INSERT INTO dev_notes (id, project_id, milestone_id, title, body_md, status, order_index, created_at, updated_at)
            VALUES ('n-existing', 'p1', 'm-briefed', 'hand-written', 'mine', 'scoped', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    )
    .unwrap();

    run_incremental(&conn).unwrap();

    let minted = |milestone: &str| -> Option<(String, String, String, String)> {
        conn.query_row(
            "SELECT title, body_md, status, project_id FROM dev_notes WHERE milestone_id = ?1",
            [milestone],
            |r| {
                Ok((
                    r.get("title")?,
                    r.get("body_md")?,
                    r.get("status")?,
                    r.get("project_id")?,
                ))
            },
        )
        .ok()
    };

    assert_eq!(
        minted("m-scoped"),
        Some((
            "Onboard".into(),
            "the prose".into(),
            "scoped".into(),
            "p1".into()
        )),
        "an uncut milestone's brief is `scoped` and carries its description"
    );
    assert_eq!(
        minted("m-cut"),
        Some(("v1".into(), String::new(), "cut".into(), "p1".into())),
        "a cut milestone's brief is `cut`; a NULL description becomes the empty body the column requires"
    );
    assert_eq!(minted("m-shipped"), None, "shipped milestones are history");
    assert_eq!(
        minted("m-briefed"),
        Some((
            "hand-written".into(),
            "mine".into(),
            "scoped".into(),
            "p1".into()
        )),
        "an existing brief is never overwritten"
    );

    let total: i64 = conn
        .query_row("SELECT COUNT(*) AS n FROM dev_notes", [], |r| r.get("n"))
        .unwrap();
    assert_eq!(
        total, 3,
        "exactly two notes were minted beside the existing one"
    );

    // The marker is set now, so a replay is a no-op.
    run_incremental(&conn).unwrap();
    run_incremental(&conn).unwrap();
    let after: i64 = conn
        .query_row("SELECT COUNT(*) AS n FROM dev_notes", [], |r| r.get("n"))
        .unwrap();
    assert_eq!(after, 3, "a replay must mint nothing");

    // THE PROPERTY THE COUNT PROBE COULD NOT GIVE. A milestone created after the
    // backfill ran is a candidate by every measure that probe had — open, and
    // with no brief — so it would have been adopted on this next boot, over the
    // ten-note cap, with nobody asking. The marker is what makes this step a
    // migration rather than a standing rule.
    conn.execute(
        "INSERT INTO dev_milestones (id, project_id, name, status, order_index, created_at, updated_at)
         VALUES ('m-later', 'p1', 'v3', 'planned', 9, '2026-03-01T00:00:00Z', '2026-03-01T00:00:00Z')",
        [],
    )
    .unwrap();
    run_incremental(&conn).unwrap();
    assert_eq!(
        minted("m-later"),
        None,
        "a milestone created after the backfill must NOT be adopted on the next boot"
    );
    let final_count: i64 = conn
        .query_row("SELECT COUNT(*) AS n FROM dev_notes", [], |r| r.get("n"))
        .unwrap();
    assert_eq!(final_count, 3);
    Ok(())
}

/// `dev_notes` carries `UNIQUE(order_index)` (e22), so a batch that computed one
/// index for the whole set would insert the first note and then fail. Adopting
/// several milestones at once must leave every note on its own slot.
#[test]
fn adopting_several_milestones_gives_each_note_its_own_slot(
) -> Result<(), Box<dyn std::error::Error>> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    clear_e31_marker(&conn);
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/p1');
         INSERT INTO dev_notes (id, title, body_md, status, order_index, created_at, updated_at)
            VALUES ('n-pad', 'a pad note', '', 'draft', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    )
    .unwrap();
    for i in 0..5 {
        conn.execute(
            "INSERT INTO dev_milestones (id, project_id, name, status, order_index, created_at, updated_at)
             VALUES (?1, 'p1', ?2, 'planned', ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            rusqlite::params![format!("m{i}"), format!("M{i}"), i as i64],
        )
        .unwrap();
    }

    run_incremental(&conn).unwrap();

    let (notes, slots): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*) AS notes, COUNT(DISTINCT order_index) AS slots FROM dev_notes",
            [],
            |r| Ok((r.get("notes")?, r.get("slots")?)),
        )
        .unwrap();
    assert_eq!(notes, 6, "the pad note plus five adopted briefs");
    assert_eq!(slots, 6, "every note landed on its own order_index");
    // The pad's ten-note cap is a COMMAND-layer rule; the adoption writes the
    // table directly and is expected to be able to exceed it.
    let active: i64 = conn
        .query_row(
            "SELECT COUNT(*) AS n FROM dev_notes WHERE status IN ('draft','published','in_progress','scoped','cut')",
            [],
            |r| r.get("n"),
        )
        .unwrap();
    assert_eq!(active, 6);
    // And the backfill recorded that it ran, in the same transaction as the six.
    let marked: i64 = conn
        .query_row(
            "SELECT COUNT(*) AS n FROM app_settings WHERE key = ?1",
            [crate::settings_keys::MIGRATION_E31_NOTES_ADOPT_MILESTONES],
            |r| r.get("n"),
        )
        .unwrap();
    assert_eq!(marked, 1, "the one-shot marker must be written by the step");
    Ok(())
}

/// A database created before the 1..5 scale carries the legacy
/// `CHECK(rating IN (-1, 0, 1))` and rows on the thumb vocabulary. The rebuild
/// step must widen the constraint, remap the rows (a legacy `1` was thumbs-UP,
/// so it becomes 5, not 1), keep the unique index, and be a no-op on replay.
#[test]
fn lab_rating_scale_rebuild_remaps_thumbs_and_widens_the_check() {
    let pool = crate::init_test_db().unwrap();
    let Ok(conn) = pool.get() else {
        panic!("pool checkout")
    };

    // Re-create the table in its legacy shape underneath the migrated one.
    conn.execute_batch(
        "DROP TABLE IF EXISTS lab_user_ratings;
         CREATE TABLE lab_user_ratings (
            id              TEXT PRIMARY KEY NOT NULL,
            run_id          TEXT NOT NULL,
            result_id       TEXT,
            scenario_name   TEXT NOT NULL,
            rating          INTEGER NOT NULL CHECK(rating IN (-1, 0, 1)),
            feedback        TEXT,
            created_at      TEXT NOT NULL DEFAULT (datetime('now'))
         );
         CREATE INDEX idx_lab_ratings_run ON lab_user_ratings(run_id);
         CREATE UNIQUE INDEX idx_lab_ratings_unique
            ON lab_user_ratings(run_id, scenario_name, COALESCE(result_id, ''));
         INSERT INTO lab_user_ratings (id, run_id, scenario_name, rating, created_at)
            VALUES ('a', 'r1', 's-up', 1, '2026-01-01'),
                   ('b', 'r1', 's-neutral', 0, '2026-01-01'),
                   ('c', 'r1', 's-down', -1, '2026-01-01');",
    )
    .unwrap();

    run_incremental(&conn).unwrap();

    let rating = |scenario: &str| -> i64 {
        conn.query_row(
            "SELECT rating FROM lab_user_ratings WHERE scenario_name = ?1",
            [scenario],
            |r| r.get("rating"),
        )
        .unwrap()
    };
    assert_eq!(
        rating("s-up"),
        5,
        "a legacy thumbs-up is the TOP of the scale"
    );
    assert_eq!(rating("s-neutral"), 3);
    assert_eq!(rating("s-down"), 1);

    // The widened CHECK accepts the midpoint the old one refused.
    conn.execute(
        "INSERT INTO lab_user_ratings (id, run_id, scenario_name, rating, created_at)
         VALUES ('d', 'r2', 's', 4, '2026-01-01')",
        [],
    )
    .expect("4 must be storable under the new CHECK");
    assert!(
        conn.execute(
            "INSERT INTO lab_user_ratings (id, run_id, scenario_name, rating, created_at)
             VALUES ('e', 'r3', 's', 0, '2026-01-01')",
            [],
        )
        .is_err(),
        "0 is off the new scale and the CHECK must still refuse it"
    );

    // The unique index survived the drop/rename.
    assert!(
        has_index(&conn, "idx_lab_ratings_unique").unwrap(),
        "the upsert's backing unique index must be replayed after the rebuild"
    );

    // Idempotent: replaying the whole chain changes nothing.
    run_incremental(&conn).unwrap();
    assert_eq!(rating("s-up"), 5);
}

// ── e33: features lose their review queue ──────────────────────────────────

/// Pending proposals become active; active and archived rows are untouched,
/// and a replay is a no-op.
#[test]
fn pending_use_case_proposals_are_promoted_to_active() -> Result<(), Box<dyn std::error::Error>> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/p1');
         INSERT INTO dev_use_cases (id, project_id, slug, name, status, created_at, updated_at) VALUES
            ('u-pending', 'p1', 'pending', 'Pending', 'proposed', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
            ('u-active', 'p1', 'active', 'Active', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
            ('u-archived', 'p1', 'archived', 'Archived', 'archived', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    )?;

    run_incremental(&conn)?;
    run_incremental(&conn)?;

    let status = |id: &str| -> String {
        conn.query_row(
            "SELECT status FROM dev_use_cases WHERE id = ?1",
            [id],
            |r| r.get("status"),
        )
        .unwrap()
    };
    assert_eq!(status("u-pending"), "active");
    assert_eq!(status("u-active"), "active");
    assert_eq!(
        status("u-archived"),
        "archived",
        "an archived feature stays removed"
    );
    Ok(())
}

// ── e48: the retired Competition tables ─────────────────────────────────────

/// e48 — the retired Competition tables never appear on a fresh database, and
/// a LEGACY database that still carries them, with data, loses both on the next
/// boot without touching the project and task they hung off. The chain is then
/// replayed twice more: a CREATE surviving in an older era would show up here
/// as a table that comes back.
#[test]
fn retire_competitions_drops_both_tables_and_keeps_projects_and_tasks(
) -> Result<(), Box<dyn std::error::Error>> {
    use super::e48_retire_competitions::RETIRED_COMPETITION_TABLES;

    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    for table in RETIRED_COMPETITION_TABLES {
        assert!(
            !has_table(&conn, table)?,
            "a fresh database still creates the retired table `{table}`"
        );
    }

    // Reconstruct the legacy shape (the retired schema.rs DDL, trimmed to the
    // columns these rows need) with one competition and one slot.
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/p1');
         INSERT INTO dev_tasks (id, project_id, title) VALUES ('t1', 'p1', 'Race me');
         CREATE TABLE dev_competitions (
            id          TEXT PRIMARY KEY,
            project_id  TEXT NOT NULL REFERENCES dev_projects(id) ON DELETE CASCADE,
            task_title  TEXT NOT NULL,
            slot_count  INTEGER NOT NULL
         );
         CREATE INDEX idx_dev_competitions_project ON dev_competitions(project_id);
         CREATE TABLE dev_competition_slots (
            id             TEXT PRIMARY KEY,
            competition_id TEXT NOT NULL REFERENCES dev_competitions(id) ON DELETE CASCADE,
            task_id        TEXT NOT NULL REFERENCES dev_tasks(id) ON DELETE CASCADE,
            strategy_label TEXT NOT NULL,
            worktree_name  TEXT NOT NULL,
            slot_index     INTEGER NOT NULL
         );
         CREATE INDEX idx_dev_competition_slots_comp ON dev_competition_slots(competition_id);
         INSERT INTO dev_competitions (id, project_id, task_title, slot_count)
            VALUES ('c1', 'p1', 'Race me', 1);
         INSERT INTO dev_competition_slots (id, competition_id, task_id, strategy_label, worktree_name, slot_index)
            VALUES ('s1', 'c1', 't1', 'baseline', 'comp-c1-0', 0);",
    )?;

    run_incremental(&conn)?;

    for table in RETIRED_COMPETITION_TABLES {
        assert!(
            !has_table(&conn, table)?,
            "`{table}` survived the retirement"
        );
    }
    for index in [
        "idx_dev_competitions_project",
        "idx_dev_competition_slots_comp",
    ] {
        assert!(!has_index(&conn, index)?, "index `{index}` survived");
    }
    // What the competition hung off is untouched.
    let project: String =
        conn.query_row("SELECT name FROM dev_projects WHERE id = 'p1'", [], |r| {
            r.get("name")
        })?;
    assert_eq!(project, "P");
    let task: String = conn.query_row("SELECT title FROM dev_tasks WHERE id = 't1'", [], |r| {
        r.get("title")
    })?;
    assert_eq!(task, "Race me");

    // Replay the whole boot chain twice: nothing may bring a table back.
    for _ in 0..2 {
        ensure_composite_fires_table(&conn)?;
        run_incremental(&conn)?;
    }
    for table in RETIRED_COMPETITION_TABLES {
        assert!(!has_table(&conn, table)?, "`{table}` came back on replay");
    }
    Ok(())
}

// ── e53: the dead runner auto-PR toggle ─────────────────────────────────────

/// e53 — `dev_projects.auto_pr_on_success` never appears on a fresh database,
/// and a LEGACY database that still carries it (with rows, one of them
/// toggled on) loses the column on the next boot while every row keeps every
/// other column, including `pr_credential_id`, which stays. The chain is then
/// replayed twice more: an `ADD COLUMN` surviving in an older step would show
/// up here as the column coming back.
#[test]
fn drop_auto_pr_columns_keeps_every_project_row() -> Result<(), Box<dyn std::error::Error>> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    assert!(
        !has_column(&conn, "dev_projects", "auto_pr_on_success")?,
        "a fresh database still creates dev_projects.auto_pr_on_success"
    );
    assert!(has_column(&conn, "dev_projects", "pr_credential_id")?);

    // Reconstruct the legacy shape: the column as c01 used to add it.
    conn.execute_batch(
        "ALTER TABLE dev_projects ADD COLUMN auto_pr_on_success INTEGER NOT NULL DEFAULT 0;
         INSERT INTO dev_projects (id, name, root_path, auto_pr_on_success, pr_credential_id)
            VALUES ('p1', 'On', '/tmp/p1', 1, 'cred-gh');
         INSERT INTO dev_projects (id, name, root_path) VALUES ('p2', 'Off', '/tmp/p2');",
    )?;

    run_incremental(&conn)?;

    assert!(
        !has_column(&conn, "dev_projects", "auto_pr_on_success")?,
        "auto_pr_on_success survived the drop"
    );
    let rows: Vec<(String, String, String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT id, name, root_path, pr_credential_id FROM dev_projects ORDER BY id",
        )?;
        let mapped = stmt.query_map([], |r| {
            Ok((
                r.get("id")?,
                r.get("name")?,
                r.get("root_path")?,
                r.get("pr_credential_id")?,
            ))
        })?;
        mapped.collect::<Result<_, _>>()?
    };
    assert_eq!(
        rows,
        vec![
            (
                "p1".to_string(),
                "On".to_string(),
                "/tmp/p1".to_string(),
                Some("cred-gh".to_string())
            ),
            (
                "p2".to_string(),
                "Off".to_string(),
                "/tmp/p2".to_string(),
                None
            ),
        ]
    );

    for _ in 0..2 {
        ensure_composite_fires_table(&conn)?;
        run_incremental(&conn)?;
    }
    assert!(
        !has_column(&conn, "dev_projects", "auto_pr_on_success")?,
        "auto_pr_on_success came back on replay"
    );
    Ok(())
}

// ── e60: a manual review may exist with no run ─────────────────────────────

/// An install created before e60 carries `execution_id TEXT NOT NULL`. The
/// rebuild must drop exactly that NOT NULL and nothing else: every row and its
/// review thread survive (foreign keys are off for the swap, so dropping the
/// old table does not cascade into `review_messages`), the FK and its CASCADE
/// stay, the indexes are replayed, and a replay is a no-op.
#[test]
fn review_execution_id_becomes_optional_without_losing_rows_or_threads() {
    let pool = crate::init_test_db().unwrap();
    let persona_id = crate::repos::test_fixtures::create_test_persona_id(&pool, "Reviewer", "sp");
    let exec =
        crate::repos::execution::executions::create(&pool, &persona_id, None, None, None, None)
            .unwrap();
    let conn = crate::PoolExt::conn(&pool, "test:e60_e61_2125").unwrap();

    // The pre-e60 shape, exactly as a live install holds it (the three
    // trailing columns were added by later ALTERs).
    conn.execute_batch(
        "DROP TABLE persona_manual_reviews;
         CREATE TABLE persona_manual_reviews (
            id                TEXT PRIMARY KEY,
            execution_id      TEXT NOT NULL REFERENCES persona_executions(id) ON DELETE CASCADE,
            persona_id        TEXT NOT NULL REFERENCES personas(id) ON DELETE CASCADE,
            title             TEXT NOT NULL,
            description       TEXT,
            severity          TEXT NOT NULL DEFAULT 'info',
            context_data      TEXT,
            suggested_actions TEXT,
            status            TEXT NOT NULL DEFAULT 'pending',
            reviewer_notes    TEXT,
            resolved_at       TEXT,
            created_at        TEXT NOT NULL,
            updated_at        TEXT NOT NULL
         , use_case_id TEXT, assignment_id TEXT, step_id TEXT);
         CREATE INDEX idx_pmr_execution ON persona_manual_reviews(execution_id);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO persona_manual_reviews
            (id, execution_id, persona_id, title, created_at, updated_at, use_case_id)
         VALUES ('r1', ?1, ?2, 'kept', datetime('now'), datetime('now'), 'uc-1')",
        rusqlite::params![exec.id, persona_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO review_messages (id, review_id, role, content, created_at)
         VALUES ('m1', 'r1', 'user', 'a thread line', datetime('now'))",
        [],
    )
    .unwrap();
    assert!(conn
        .execute(
            "INSERT INTO persona_manual_reviews (id, execution_id, persona_id, title, created_at, updated_at)
             VALUES ('r-null', NULL, ?1, 'no run', datetime('now'), datetime('now'))",
            [&persona_id],
        )
        .is_err(), "the legacy shape refuses a NULL - otherwise this test proves nothing");

    run_incremental(&conn).unwrap();

    let notnull: i64 = conn
        .query_row(
            "SELECT \"notnull\" AS nn FROM pragma_table_info('persona_manual_reviews') WHERE name = 'execution_id'",
            [],
            |r| r.get("nn"),
        )
        .unwrap();
    assert_eq!(notnull, 0, "execution_id is nullable after e60");
    let (exec_id, uc): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT execution_id, use_case_id FROM persona_manual_reviews WHERE id = 'r1'",
            [],
            |r| Ok((r.get("execution_id")?, r.get("use_case_id")?)),
        )
        .unwrap();
    assert_eq!(exec_id.as_deref(), Some(exec.id.as_str()));
    assert_eq!(uc.as_deref(), Some("uc-1"), "a later column rode the copy");
    let thread: i64 = conn
        .query_row(
            "SELECT COUNT(*) AS n FROM review_messages WHERE review_id = 'r1'",
            [],
            |r| r.get("n"),
        )
        .unwrap();
    assert_eq!(
        thread, 1,
        "the review's thread was not cascaded away by the swap"
    );
    assert!(
        has_index(&conn, "idx_pmr_execution").unwrap(),
        "indexes are replayed"
    );

    // NULL is now storable; a run that does not exist still is not.
    conn.execute(
        "INSERT INTO persona_manual_reviews (id, execution_id, persona_id, title, created_at, updated_at)
         VALUES ('r-null', NULL, ?1, 'no run', datetime('now'), datetime('now'))",
        [&persona_id],
    )
    .expect("a review raised outside any run is storable");
    assert!(conn
        .execute(
            "INSERT INTO persona_manual_reviews (id, execution_id, persona_id, title, created_at, updated_at)
             VALUES ('r-ghost', 'no-such-run', ?1, 'ghost', datetime('now'), datetime('now'))",
            [&persona_id],
        )
        .is_err(), "the FK onto persona_executions still binds a named run");

    // The CASCADE stays: the review that names a run dies with it.
    conn.execute("DELETE FROM persona_executions WHERE id = ?1", [&exec.id])
        .unwrap();
    let left: i64 = conn
        .query_row(
            "SELECT COUNT(*) AS n FROM persona_manual_reviews WHERE id = 'r1'",
            [],
            |r| r.get("n"),
        )
        .unwrap();
    assert_eq!(left, 0, "ON DELETE CASCADE survived the rebuild");

    // Idempotent: a replay leaves the DDL byte for byte.
    let ddl = |conn: &Connection| -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='persona_manual_reviews'",
            [],
            |r| r.get("sql"),
        )
        .unwrap()
    };
    let once = ddl(&conn);
    run_incremental(&conn).unwrap();
    assert_eq!(ddl(&conn), once);
}

/// A fresh install never carries the NOT NULL, so e60 has nothing to do there.
#[test]
fn a_fresh_schema_has_an_optional_review_execution_id() {
    let pool = crate::init_test_db().unwrap();
    let conn = crate::PoolExt::conn(&pool, "test:e60_e61_2250").unwrap();
    let notnull: i64 = conn
        .query_row(
            "SELECT \"notnull\" AS nn FROM pragma_table_info('persona_manual_reviews') WHERE name = 'execution_id'",
            [],
            |r| r.get("nn"),
        )
        .unwrap();
    assert_eq!(notnull, 0);
}

// ── e61: council runs carry a mode; rounds are per (subject, mode) ─────────

/// A pre-0.4.0 store keys a round by `(subject_id, round_no)`, so a lite
/// round 1 beside a full round 1 cannot exist. The rebuild adds `mode`
/// (existing rows are full), widens the key to `(subject_id, mode, round_no)`,
/// keeps every child row (verdicts and the decision that cites the run), keeps
/// the run-dir index, and is a no-op on replay.
#[test]
fn council_runs_gain_a_mode_and_count_rounds_per_mode() {
    let pool = crate::init_test_db().unwrap();
    let conn = crate::PoolExt::conn(&pool, "test:e60_e61_2271").unwrap();
    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/council-p1');
         INSERT INTO dev_council_subjects (id, project_id, kind, slug, title, created_at, updated_at)
            VALUES ('s1', 'p1', 'architecture', 'store', 'Store', datetime('now'), datetime('now'));
         DROP TABLE dev_council_runs;
         CREATE TABLE dev_council_runs (
            id TEXT PRIMARY KEY NOT NULL,
            subject_id TEXT NOT NULL
                REFERENCES dev_council_subjects(id) ON DELETE CASCADE,
            round_no INTEGER NOT NULL CHECK (round_no >= 1),
            supersedes_run_id TEXT
                REFERENCES dev_council_runs(id) ON DELETE SET NULL,
            rubric_version TEXT NOT NULL
                CHECK (rubric_version IN ('feature-v1','architecture-v1')),
            trust_state TEXT NOT NULL
                CHECK (trust_state IN ('uncalibrated','untrusted','trusted')),
            outcome TEXT NOT NULL
                CHECK (outcome IN ('ready','fail','incomplete','stalled')),
            overall REAL,
            coverage REAL NOT NULL,
            head_sha TEXT NOT NULL,
            span_digest TEXT NOT NULL,
            spanned_paths_json TEXT NOT NULL,
            hard_failures_json TEXT NOT NULL,
            must_address_json TEXT NOT NULL,
            summary TEXT NOT NULL,
            run_dir TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT,
            ingested_at TEXT NOT NULL,
            UNIQUE (subject_id, round_no)
         );
         CREATE UNIQUE INDEX idx_dev_council_runs_run_dir ON dev_council_runs(run_dir);
         INSERT INTO dev_council_runs (id, subject_id, round_no, rubric_version, trust_state,
                outcome, overall, coverage, head_sha, span_digest, spanned_paths_json,
                hard_failures_json, must_address_json, summary, run_dir, ingested_at)
            VALUES ('r1', 's1', 1, 'architecture-v1', 'uncalibrated', 'ready', 0.8, 1.0,
                'abc', 'd', '[]', '[]', '[]', 'clean', '/runs/r1', datetime('now'));
         INSERT INTO dev_council_verdicts (id, run_id, dimension, kind, state, score, confidence,
                floor, floor_hit, advisory, payload_json)
            VALUES ('v1', 'r1', 'craft', 'mixed', 'measured', 0.8, 'med', NULL, 0, 0, '{}');
         INSERT INTO dev_council_decisions (id, subject_id, run_id, decision, saw_digest, decided_at)
            VALUES ('d1', 's1', 'r1', 'approved', 'dig', datetime('now'));",
    )
    .unwrap();

    run_incremental(&conn).unwrap();

    assert!(has_column(&conn, "dev_council_runs", "mode").unwrap());
    let mode: String = conn
        .query_row(
            "SELECT mode FROM dev_council_runs WHERE id = 'r1'",
            [],
            |r| r.get("mode"),
        )
        .unwrap();
    assert_eq!(
        mode, "full",
        "every run ingested before lite existed was a full council"
    );
    let children: (i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM dev_council_verdicts WHERE run_id = 'r1') AS verdicts,
                    (SELECT COUNT(*) FROM dev_council_decisions WHERE run_id = 'r1') AS decisions",
            [],
            |r| Ok((r.get("verdicts")?, r.get("decisions")?)),
        )
        .unwrap();
    assert_eq!(children, (1, 1), "the swap cascaded nothing");
    assert!(has_index(&conn, "idx_dev_council_runs_run_dir").unwrap());

    let insert = |id: &str, mode: &str, round: i64| {
        conn.execute(
            "INSERT INTO dev_council_runs (id, subject_id, mode, round_no, rubric_version,
                trust_state, outcome, coverage, head_sha, span_digest, spanned_paths_json,
                hard_failures_json, must_address_json, summary, run_dir, ingested_at)
             VALUES (?1, 's1', ?2, ?3, 'architecture-v1', 'uncalibrated', 'ready', 0.7, 'abc',
                'd', '[]', '[]', '[]', 's', '/runs/' || ?1, datetime('now'))",
            rusqlite::params![id, mode, round],
        )
    };
    insert("r1-lite", "lite", 1).expect("a lite round 1 beside the full round 1");
    assert!(
        insert("r1-again", "full", 1).is_err(),
        "a second full round 1 is still unrepresentable"
    );
    assert!(
        insert("r-odd", "partial", 2).is_err(),
        "mode is a closed set"
    );

    let ddl = |conn: &Connection| -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='dev_council_runs'",
            [],
            |r| r.get("sql"),
        )
        .unwrap()
    };
    let once = ddl(&conn);
    run_incremental(&conn).unwrap();
    assert_eq!(ddl(&conn), once, "a replay does not rebuild again");

    // The subject still takes its runs AND the decision that pins one with
    // it. This only holds while `dev_council_decisions` is newer than
    // `dev_council_runs` (SQLite cascades newest child first), which is why
    // the step recreates the decisions table after the runs table.
    conn.execute("DELETE FROM dev_council_subjects WHERE id = 's1'", [])
        .expect("a decided subject is still deletable after the rebuild");
    let left: (i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM dev_council_runs) AS runs_left,
                    (SELECT COUNT(*) FROM dev_council_decisions) AS decisions_left",
            [],
            |r| Ok((r.get("runs_left")?, r.get("decisions_left")?)),
        )
        .unwrap();
    assert_eq!(left, (0, 0));
}

/// A store that took the `mode` step from an intermediate build, without the
/// decisions reorder, has the runs table newer than the decisions table - and
/// a decided subject it cannot delete. The ordering step repairs exactly that,
/// keyed on the order itself.
#[test]
fn the_decisions_table_is_moved_after_the_runs_table_when_it_is_not() {
    let pool = crate::init_test_db().unwrap();
    let conn = crate::PoolExt::conn(&pool, "test:e60_e61_2399").unwrap();
    // Recreate the runs table (already on the new shape) so it is the newest:
    // what a runs-only rebuild leaves behind.
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='dev_council_runs'",
            [],
            |r| r.get("sql"),
        )
        .unwrap();
    conn.execute_batch(&format!(
        "DROP TABLE dev_council_runs;
         {};
         CREATE UNIQUE INDEX IF NOT EXISTS idx_dev_council_runs_run_dir ON dev_council_runs(run_dir);",
        ddl
    ))
    .unwrap();
    let order = |conn: &Connection| -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type='table'
                   AND name IN ('dev_council_runs','dev_council_decisions') ORDER BY rowid",
            )
            .unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>("name")).unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    };
    assert_eq!(
        order(&conn),
        vec!["dev_council_decisions", "dev_council_runs"]
    );

    conn.execute_batch(
        "INSERT INTO dev_projects (id, name, root_path) VALUES ('p1', 'P', '/tmp/council-p1');
         INSERT INTO dev_council_subjects (id, project_id, kind, slug, title, created_at, updated_at)
            VALUES ('s1', 'p1', 'architecture', 'store', 'Store', datetime('now'), datetime('now'));
         INSERT INTO dev_council_runs (id, subject_id, mode, round_no, rubric_version, trust_state,
                outcome, overall, coverage, head_sha, span_digest, spanned_paths_json,
                hard_failures_json, must_address_json, summary, run_dir, ingested_at)
            VALUES ('r1', 's1', 'full', 1, 'architecture-v1', 'uncalibrated', 'ready', 0.8, 1.0,
                'abc', 'd', '[]', '[]', '[]', 'clean', '/runs/r1', datetime('now'));
         INSERT INTO dev_council_decisions (id, subject_id, run_id, decision, saw_digest, decided_at)
            VALUES ('d1', 's1', 'r1', 'approved', 'dig', datetime('now'));",
    )
    .unwrap();
    assert!(
        conn.execute("DELETE FROM dev_council_subjects WHERE id = 's1'", [])
            .is_err(),
        "the broken order trips the RESTRICT - otherwise this test proves nothing"
    );

    run_incremental(&conn).unwrap();
    assert_eq!(
        order(&conn),
        vec!["dev_council_runs", "dev_council_decisions"]
    );
    let kept: i64 = conn
        .query_row(
            "SELECT COUNT(*) AS n FROM dev_council_decisions WHERE id = 'd1'",
            [],
            |r| r.get("n"),
        )
        .unwrap();
    assert_eq!(kept, 1, "the reorder copies the decisions");
    conn.execute("DELETE FROM dev_council_subjects WHERE id = 's1'", [])
        .expect("a decided subject is deletable once decisions load after runs");
    run_incremental(&conn).unwrap();
    assert_eq!(
        order(&conn),
        vec!["dev_council_runs", "dev_council_decisions"]
    );
}

// ── e70: a team assignment may be paused ────────────────────────────────────

/// An install created before e70 carries a status CHECK with no `paused`, so
/// every Pause click failed with `CHECK constraint failed`. The rebuild must
/// admit `paused` (and still refuse an unknown token), keep every row, replay
/// the status index, and be a no-op on replay. A fresh database gets the same
/// result because c02 creates the old shape and e70 rebuilds it.
#[test]
fn team_assignment_status_admits_paused_after_the_rebuild() {
    let pool = crate::init_test_db().unwrap();
    let conn = crate::PoolExt::conn(&pool, "test:e70_paused").unwrap();

    // Put the table back into its pre-e70 shape by running e70's rebuild in
    // reverse over the production DDL, so the fixture is the real schema minus
    // `paused` rather than a hand-copied CREATE that drifts from it.
    rebuild_table_from_live_ddl(
        &conn,
        "team_assignments",
        &|sql| {
            assert_eq!(
                sql.matches("'aborted','paused'").count(),
                1,
                "e70 ran on the fresh db"
            );
            Ok(sql.replacen("'aborted','paused'", "'aborted'", 1))
        },
        "",
    )
    .unwrap();
    // The rebuild's guard restores enforcement; the row's team is deliberately gone.
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO team_assignments (id, team_id, title, goal, status)
            VALUES ('a1', 't-gone', 'kept', 'g', 'running')",
        [],
    )
    .unwrap();
    assert!(
        conn.execute(
            "UPDATE team_assignments SET status = 'paused' WHERE id = 'a1'",
            []
        )
        .is_err(),
        "the legacy shape refuses 'paused' - otherwise this test proves nothing"
    );

    run_incremental(&conn).unwrap();

    conn.execute(
        "UPDATE team_assignments SET status = 'paused' WHERE id = 'a1'",
        [],
    )
    .expect("paused is admitted after the rebuild");
    assert!(conn
        .execute(
            "UPDATE team_assignments SET status = 'bogus' WHERE id = 'a1'",
            []
        )
        .is_err());
    let (n, goal_id_col): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM team_assignments WHERE title = 'kept') AS n,
                    (SELECT COUNT(*) FROM pragma_table_info('team_assignments') WHERE name = 'goal_id') AS g",
            [],
            |r| Ok((r.get("n")?, r.get("g")?)),
        )
        .unwrap();
    assert_eq!((n, goal_id_col), (1, 1));
    let idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) AS n FROM sqlite_master WHERE type = 'index' AND name = 'idx_team_assignments_status'",
            [],
            |r| r.get("n"),
        )
        .unwrap();
    assert_eq!(idx, 1, "the status index is replayed");

    run_incremental(&conn).unwrap();
    conn.execute(
        "UPDATE team_assignments SET status = 'running' WHERE id = 'a1'",
        [],
    )
    .unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
}

// ── e71: knowledge annotations are storable ─────────────────────────────────

/// An install created before e71 carries a `knowledge_type` CHECK with only the
/// five learned-pattern types, so `upsert_annotation` always failed. The
/// rebuild must admit both annotation types (and still refuse an unknown one),
/// keep learned rows, replay the indexes, and be a no-op on replay.
#[test]
fn knowledge_annotations_are_storable_after_the_rebuild() {
    use crate::models::CreatePersonaInput;
    use crate::repos::core::personas;
    use crate::repos::execution::knowledge;

    let pool = crate::init_test_db().unwrap();
    let persona = personas::create(
        &pool,
        CreatePersonaInput {
            name: "Annotator".into(),
            system_prompt: "p".into(),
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
            lifecycle: None,
            notification_channels: None,
        },
    )
    .unwrap();
    let pid = persona.id.clone();

    {
        let conn = crate::PoolExt::conn(&pool, "test:e71_legacy").unwrap();
        // Reverse e71's transform over the production DDL to get the legacy shape.
        rebuild_table_from_live_ddl(
            &conn,
            "execution_knowledge",
            &|sql| {
                let widened = "'model_performance','user_annotation','agent_annotation'";
                assert_eq!(sql.matches(widened).count(), 1, "e71 ran on the fresh db");
                Ok(sql.replacen(widened, "'model_performance'", 1))
            },
            "",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO execution_knowledge (id, persona_id, knowledge_type, pattern_key, pattern_data)
             VALUES ('k1', ?1, 'tool_sequence', 'learned', '{}')",
            [&pid],
        )
        .unwrap();
    }

    let legacy = knowledge::upsert_annotation(&pool, &pid, "global", None, "note", "user", None);
    assert!(
        legacy.is_err(),
        "the legacy shape refuses an annotation - otherwise this test proves nothing"
    );

    {
        let conn = crate::PoolExt::conn(&pool, "test:e71_run").unwrap();
        run_incremental(&conn).unwrap();
        run_incremental(&conn).unwrap();
    }

    let user = knowledge::upsert_annotation(&pool, &pid, "global", None, "note", "user", None)
        .expect("a user annotation is storable after the rebuild");
    assert_eq!(user.knowledge_type, "user_annotation");
    let agent = knowledge::upsert_annotation(&pool, &pid, "tool", Some("t"), "n2", "agent", None)
        .expect("an agent annotation is storable after the rebuild");
    assert_eq!(agent.knowledge_type, "agent_annotation");

    let conn = crate::PoolExt::conn(&pool, "test:e71_after").unwrap();
    assert!(conn
        .execute(
            "INSERT INTO execution_knowledge (id, persona_id, knowledge_type, pattern_key, pattern_data)
             VALUES ('k2', ?1, 'bogus', 'x', '{}')",
            [&pid],
        )
        .is_err());
    let (learned, idx): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM execution_knowledge WHERE id = 'k1') AS l,
                    (SELECT COUNT(*) FROM sqlite_master
                       WHERE type = 'index' AND name IN ('idx_ek_type','idx_ek_persona_type','idx_ek_scope','idx_ek_annotation')) AS i",
            [],
            |r| Ok((r.get("l")?, r.get("i")?)),
        )
        .unwrap();
    assert_eq!((learned, idx), (1, 4), "learned row kept, indexes replayed");
}

/// `legacy_table_alignment` used to discard every step's Result, so a failed
/// `CREATE TABLE` let boot report success and the first sign was a later
/// "no such table". Injects a genuine failure: SQLite refuses a
/// `CREATE TABLE IF NOT EXISTS x` when an INDEX named `x` exists (the two share
/// a namespace and IF NOT EXISTS only checks tables), so the step cannot
/// succeed. Under the discarded Result the boot chain (`migrations::run`, whose
/// tail runs c02) returned `Ok(())`.
#[test]
fn a_failed_alignment_create_table_fails_the_migration_run(
) -> Result<(), personas_core::error::AppError> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    conn.execute_batch(
        "DROP TABLE scheduled_retries;
         CREATE INDEX scheduled_retries ON personas(name);",
    )?;

    let err = crate::migrations::run(&conn)
        .expect_err("a CREATE TABLE that cannot succeed must surface, not be swallowed");
    assert!(
        err.to_string().contains("scheduled_retries"),
        "the surfaced error must name the failing object, got: {err}",
    );
    assert!(
        !has_table(&conn, "scheduled_retries")?,
        "precondition of the injection: the table was never created",
    );
    Ok(())
}

/// The three alignment indexes that name a column/table created LATER in the
/// chain are guarded by `has_column` instead of absorbing the error. On a
/// fresh install they are skipped on the first boot and must land on the
/// second, exactly as the swallowed error used to converge.
#[test]
fn guarded_alignment_indexes_land_on_the_second_boot() -> Result<(), personas_core::error::AppError>
{
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    crate::migrations::run(&conn)?;
    run_incremental(&conn)?;
    for index in [
        "idx_team_channel_messages_deliberation",
        "idx_team_channel_messages_persona",
        "idx_execution_knowledge_sync_watermark",
        "idx_persona_tombstones_sync_watermark",
        "idx_tas_execution",
    ] {
        assert!(has_index(&conn, index)?, "{index} missing after a replay");
    }
    Ok(())
}

/// `SessionStatus::Interrupted` (a cancelled n8n transform) could never be
/// written: the table's status CHECK did not list it. e04 widens the CHECK
/// from the table's own DDL, keeps its indexes, and does not rebuild again on
/// replay.
#[test]
fn n8n_session_status_check_accepts_interrupted_and_survives_replay(
) -> Result<(), personas_core::error::AppError> {
    let pool = crate::init_test_db()?;
    let conn = pool.get()?;
    crate::migrations::run(&conn)?;
    run_incremental(&conn)?;
    let ddl: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='n8n_transform_sessions'",
        [],
        |r| r.get("sql"),
    )?;
    assert_eq!(ddl.matches("'interrupted'").count(), 1, "{ddl}");
    for index in [
        "idx_nts_status",
        "idx_nts_created",
        "idx_nts_status_updated",
    ] {
        assert!(has_index(&conn, index)?, "{index} lost in the rebuild");
    }
    conn.execute(
        "INSERT INTO n8n_transform_sessions (id, workflow_name, status, raw_workflow_json)
         VALUES ('s1', 'w', 'interrupted', '{}')",
        [],
    )?;
    Ok(())
}
