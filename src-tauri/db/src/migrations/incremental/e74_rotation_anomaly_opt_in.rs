//! Anomaly-driven auto-rotate becomes opt-in per rotation policy (2026-12-08).
//!
//! * `credential_rotation_policies.auto_rotate_on_anomaly` - `0`/`1`, default
//!   `0`. Until now an anomaly classification (`PreemptiveRotation` /
//!   `RotateThenAlert`) rotated the credential from the frontend with no
//!   consent. The column defaults to OFF, so every existing policy reads as
//!   not opted in: an anomaly notifies, and rotates only where a person turned
//!   this on. Read by `commands::credentials::rotation::rotate_credential_on_anomaly`.

use rusqlite::Connection;

use personas_core::error::AppError;

use super::support::*;

pub(super) fn run(conn: &Connection) -> Result<(), AppError> {
    run_step(
        conn,
        IncrementalMigration {
            id: "credential_rotation_policies.auto_rotate_on_anomaly",
            description:
                "Add auto_rotate_on_anomaly to credential_rotation_policies (opt-in, default off)",
            already_applied: |conn| {
                Ok(!has_table(conn, "credential_rotation_policies")?
                    || has_column(
                        conn,
                        "credential_rotation_policies",
                        "auto_rotate_on_anomaly",
                    )?)
            },
            apply: |conn| {
                ddl_step(
                    conn,
                    "ALTER TABLE credential_rotation_policies \
                     ADD COLUMN auto_rotate_on_anomaly INTEGER NOT NULL DEFAULT 0;",
                )
            },
        },
    )?;
    Ok(())
}
