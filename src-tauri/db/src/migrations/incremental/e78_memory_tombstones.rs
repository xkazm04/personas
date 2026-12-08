//! Memory tombstones (2026-12-09): the delete half of the memory projection.
//!
//! With cloud sync on, `persona_memories` rows are pushed to `synced_memories`
//! (title and content included) by a cursor-driven upsert, which can only ever
//! add rows. A memory the user deleted on the desktop stayed readable in the
//! cloud mirror for good. `memory_tombstones` records each delete: every
//! delete door in `repos::core::memories` writes it in the delete's own
//! transaction, and the cloud sync pass reads it after its cursor and deletes
//! the rows from `synced_memories` by id. It mirrors `persona_tombstones` (e06)
//! and `chat_session_tombstones` (e62); a persona delete needs no row here,
//! because the persona tombstone already removes every memory of the persona.
//!
//! `deleted_at` is RFC3339 with milliseconds, compared with `julianday`, so two
//! deletes in one second are still ordered.
//!
//! Postcondition probed by `already_applied`: the table exists.

use rusqlite::Connection;

use personas_core::error::AppError;

use super::support::*;

pub(super) fn run(conn: &Connection) -> Result<(), AppError> {
    run_step(
        conn,
        IncrementalMigration {
            id: "memory_tombstones",
            description: "Tombstones for deleted memories so the delete reaches the cloud mirror",
            already_applied: |conn| has_table(conn, "memory_tombstones"),
            apply: |conn| {
                ddl_step(
                    conn,
                    "CREATE TABLE IF NOT EXISTS memory_tombstones (
                        memory_id   TEXT PRIMARY KEY,
                        persona_id  TEXT NOT NULL,
                        deleted_at  TEXT NOT NULL
                    );
                    CREATE INDEX IF NOT EXISTS idx_memory_tombstones_deleted_at
                        ON memory_tombstones(deleted_at);",
                )
            },
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boot path creates the table, and a second run is a no-op.
    #[test]
    fn creates_the_table_idempotently() -> Result<(), AppError> {
        let pool = crate::init_test_db()?;
        let conn = pool.get()?;
        assert!(has_table(&conn, "memory_tombstones")?);
        run(&conn)?;
        assert!(has_table(&conn, "memory_tombstones")?);
        Ok(())
    }
}
