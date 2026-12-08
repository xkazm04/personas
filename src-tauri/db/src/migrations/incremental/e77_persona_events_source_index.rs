//! Index `persona_events` by emitter (2026-12-08).
//!
//! The team channel read-model (`commands/teams/team_channel.rs`, the events
//! lens of `read_channel` and the event count of `count_kinds`) selects
//! `WHERE source_id IN (<team members>)` for every subscribed team, every 15 s
//! and after every assignment-progress burst. No index covered `source_id`,
//! so each call was `SCAN e` over the whole event log.
//!
//! Measured on a 150k-row copy of the production schema (10 teams of 5 out of
//! 200 personas): the events-lens plan went from `SCAN e` + temp B-tree to
//! `SEARCH e USING INDEX idx_pev_source_created (source_id=?)` + temp B-tree,
//! median 33.3 ms -> 21.5 ms per call; the count query 18.6 ms -> 12.5 ms.
//! The page returned is identical. The sort key stays the computed
//! `strftime(datetime(created_at))` (created_at formats are mixed), so the
//! index serves the member filter, not the ORDER BY.
//!
//! Postcondition probed by `already_applied`: the index exists.

use rusqlite::Connection;

use personas_core::error::AppError;

use super::support::*;

pub(super) const INDEX_NAME: &str = "idx_pev_source_created";

pub(super) fn run(conn: &Connection) -> Result<(), AppError> {
    run_step(
        conn,
        IncrementalMigration {
            id: "persona_events.source_created_index",
            description:
                "Index persona_events(source_id, created_at) for the team channel's member filter",
            already_applied: |conn| {
                if !has_table(conn, "persona_events")? {
                    return Ok(true);
                }
                has_index(conn, INDEX_NAME)
            },
            apply: |conn| {
                ddl_step(
                    conn,
                    "CREATE INDEX IF NOT EXISTS idx_pev_source_created
                        ON persona_events(source_id, created_at DESC);",
                )
            },
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boot path creates the index, a second run is a no-op, and a
    /// member-filtered read is served by it instead of a table scan.
    #[test]
    fn creates_the_index_idempotently_and_the_member_filter_uses_it() -> Result<(), AppError> {
        let pool = crate::init_test_db()?;
        let conn = pool.get()?;
        assert!(has_index(&conn, INDEX_NAME)?);

        run(&conn)?;
        assert!(has_index(&conn, INDEX_NAME)?);

        let mut stmt = conn.prepare(
            "EXPLAIN QUERY PLAN
             SELECT count(*) FROM persona_events e
             WHERE e.source_id IN (SELECT persona_id FROM persona_team_members WHERE team_id = ?1)",
        )?;
        let plan = stmt
            .query_map(["t1"], |row| row.get::<_, String>("detail"))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            plan.iter().any(|d| d.contains(INDEX_NAME)),
            "member filter is not served by the index: {plan:?}"
        );
        assert!(
            !plan.iter().any(|d| d == "SCAN e"),
            "member filter still scans persona_events: {plan:?}"
        );
        Ok(())
    }
}
