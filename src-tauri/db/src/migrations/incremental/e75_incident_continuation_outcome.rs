//! What an incident continuation actually did (2026-12-08).
//!
//! * `audit_incidents.continuation_outcome` - nullable TEXT, one of
//!   `resumed` / `moot` / `refused` / `failed`
//!   (`personas_core::models::ContinuationOutcome`). The continuation loop
//!   stamps `continued_at` as its claim BEFORE any work, and seven exits after
//!   the claim do no work, so the stamp alone made the "Handled autonomously"
//!   lane list incidents whose blocked work never ran. NULL on a row with a
//!   stamp means the outcome was never recorded (every row claimed before this
//!   step): readers show "outcome not recorded", never "resumed".
//! * `audit_incidents.continuation_execution_id` - nullable TEXT, the
//!   continuation execution row a persona-blocker continuation created.
//!
//! Read and written by `repos::execution::audit_incidents`.

use rusqlite::Connection;

use personas_core::error::AppError;

use super::support::*;

pub(super) fn run(conn: &Connection) -> Result<(), AppError> {
    run_step(
        conn,
        IncrementalMigration {
            id: "audit_incidents.continuation_outcome",
            description: "Add continuation_outcome to audit_incidents (nullable: not recorded)",
            already_applied: |conn| {
                Ok(!has_table(conn, "audit_incidents")?
                    || has_column(conn, "audit_incidents", "continuation_outcome")?)
            },
            apply: |conn| {
                ddl_step(
                    conn,
                    "ALTER TABLE audit_incidents ADD COLUMN continuation_outcome TEXT;",
                )
            },
        },
    )?;
    run_step(
        conn,
        IncrementalMigration {
            id: "audit_incidents.continuation_execution_id",
            description: "Add continuation_execution_id to audit_incidents (nullable)",
            already_applied: |conn| {
                Ok(!has_table(conn, "audit_incidents")?
                    || has_column(conn, "audit_incidents", "continuation_execution_id")?)
            },
            apply: |conn| {
                ddl_step(
                    conn,
                    "ALTER TABLE audit_incidents ADD COLUMN continuation_execution_id TEXT;",
                )
            },
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The step runs on the `run_incremental` path (after `migrations::run`,
    /// which is where `audit_incidents` gets its `continued_at`), adds both
    /// columns, and a second pass is a no-op.
    #[test]
    fn the_chain_adds_both_columns_and_reruns_clean() -> Result<(), AppError> {
        let conn = Connection::open_in_memory()?;
        crate::migrations::run(&conn)?;
        crate::migrations::run_incremental(&conn)?;
        for column in ["continuation_outcome", "continuation_execution_id"] {
            assert!(
                has_column(&conn, "audit_incidents", column)?,
                "audit_incidents.{column} missing after the chain"
            );
        }
        run(&conn)?;
        Ok(())
    }
}
