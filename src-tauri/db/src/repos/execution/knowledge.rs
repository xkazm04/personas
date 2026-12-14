use rusqlite::{params, OptionalExtension, Row};
use tracing::warn;

use crate::models::{ExecutionKnowledge, KnowledgeGraphSummary};
use crate::DbPool;
use crate::PoolExt;
use personas_core::error::AppError;

/// The columns `row_to_knowledge` reads, named so the projection and the
/// mapping live together and an added column cannot shift a read.
const KNOWLEDGE_COLUMNS: &str = "id, persona_id, use_case_id, knowledge_type, pattern_key,     pattern_data, success_count, failure_count, avg_cost_usd, avg_duration_ms, confidence,     last_execution_id, created_at, updated_at, scope_type, scope_id, annotation_text,     annotation_source, is_verified";

fn row_to_knowledge(row: &Row) -> rusqlite::Result<ExecutionKnowledge> {
    Ok(ExecutionKnowledge {
        id: row.get("id")?,
        persona_id: row.get("persona_id")?,
        use_case_id: row.get("use_case_id")?,
        knowledge_type: row.get("knowledge_type")?,
        pattern_key: row.get("pattern_key")?,
        pattern_data: row.get("pattern_data")?,
        success_count: row.get::<_, Option<i64>>("success_count")?.unwrap_or(0),
        failure_count: row.get::<_, Option<i64>>("failure_count")?.unwrap_or(0),
        // `None` when this pattern has no recorded cost at all. Unknown money
        // is not zero money — a $0.00 average reads as "this pattern is free",
        // which is a different claim (census rule `unknown-money-as-zero`).
        avg_cost_usd: row.get::<_, Option<f64>>("avg_cost_usd")?,
        avg_duration_ms: row.get::<_, Option<f64>>("avg_duration_ms")?.unwrap_or(0.0),
        confidence: row.get::<_, Option<f64>>("confidence")?.unwrap_or(0.0),
        last_execution_id: row.get("last_execution_id")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        scope_type: row
            .get::<_, Option<String>>("scope_type")?
            .unwrap_or_else(|| "persona".to_string()),
        scope_id: row.get("scope_id")?,
        annotation_text: row.get("annotation_text")?,
        annotation_source: row.get("annotation_source")?,
        is_verified: row.get::<_, Option<bool>>("is_verified")?.unwrap_or(false),
    })
}

/// Upsert a knowledge entry -- update counts and averages if the unique key exists.
/// Also maintains a `recentResults` array (last 10 booleans) in pattern_data for sparkline display.
#[allow(clippy::too_many_arguments)]
pub fn upsert(
    pool: &DbPool,
    persona_id: &str,
    use_case_id: Option<&str>,
    knowledge_type: &str,
    pattern_key: &str,
    pattern_data: &str,
    success: bool,
    cost_usd: f64,
    duration_ms: f64,
    execution_id: &str,
) -> Result<(), AppError> {
    timed_query!("knowledge_entries", "knowledge_entries::upsert", {
        let mut conn = pool.conn("knowledge::upsert")?;
        let now = chrono::Utc::now().to_rfc3339();
        let id = uuid::Uuid::new_v4().to_string();

        // Serialize the recentResults read-modify-write with the upsert: a SELECT
        // on one pooled connection followed by an INSERT...ON CONFLICT on another
        // races concurrent executions of the same (persona, type, key), silently
        // dropping one outcome from the sparkline and desyncing it from the
        // success/failure counters. IMMEDIATE takes the write lock up front so the
        // read + write land as one atomic step.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        // Merge recentResults into pattern_data (keep last 10 execution outcomes)
        let merged_pattern_data = {
            let mut new_data: serde_json::Value = serde_json::from_str(pattern_data)
                .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));

            // Only a missing row starts a fresh history; a real read error aborts.
            let existing: Option<String> = tx
            .query_row(
                "SELECT pattern_data FROM execution_knowledge WHERE persona_id = ?1 AND knowledge_type = ?2 AND pattern_key = ?3",
                params![persona_id, knowledge_type, pattern_key],
                |row| row.get(0),
            )
            .optional()?;

            let mut recent: Vec<bool> = existing
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v.get("recentResults").cloned())
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();

            recent.push(success);
            if recent.len() > 10 {
                let start = recent.len() - 10;
                recent = recent[start..].to_vec();
            }

            new_data["recentResults"] = serde_json::json!(recent);
            new_data.to_string()
        };

        // Use INSERT OR REPLACE with computed running averages
        tx.execute(
            "INSERT INTO execution_knowledge
            (id, persona_id, use_case_id, knowledge_type, pattern_key, pattern_data,
             success_count, failure_count, avg_cost_usd, avg_duration_ms,
             confidence, last_execution_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)
         ON CONFLICT(persona_id, knowledge_type, pattern_key) DO UPDATE SET
            pattern_data = ?6,
            success_count = success_count + ?7,
            failure_count = failure_count + ?8,
            -- Exponential moving average (alpha = 0.2) instead of a cumulative
            -- running average. The old (avg*N + new)/(N+1) form shrank each new
            -- sample's weight to 1/(N+1), so after many executions early outcomes
            -- dominated forever and the figures never tracked recent reality.
            -- EMA gives recent outcomes constant weight; seeded by the INSERT's
            -- first value above.
            avg_cost_usd = avg_cost_usd * 0.8 + ?9 * 0.2,
            avg_duration_ms = avg_duration_ms * 0.8 + ?10 * 0.2,
            -- ?7 is the success indicator (1 on success, 0 on failure), so this
            -- is a recency-weighted success rate in [0,1].
            confidence = confidence * 0.8 + CAST(?7 AS REAL) * 0.2,
            last_execution_id = ?12,
            updated_at = ?13",
            params![
                id,
                persona_id,
                use_case_id,
                knowledge_type,
                pattern_key,
                merged_pattern_data,
                if success { 1i64 } else { 0i64 },
                if success { 0i64 } else { 1i64 },
                cost_usd,
                duration_ms,
                if success { 1.0f64 } else { 0.0f64 },
                execution_id,
                now,
            ],
        )?;

        tx.commit()?;

        Ok(())
    })
}

/// Upsert a knowledge annotation -- cross-persona knowledge scoped to a tool, connector, or global.
#[allow(clippy::too_many_arguments)]
pub fn upsert_annotation(
    pool: &DbPool,
    persona_id: &str,
    scope_type: &str,
    scope_id: Option<&str>,
    annotation_text: &str,
    annotation_source: &str,
    execution_id: Option<&str>,
) -> Result<ExecutionKnowledge, AppError> {
    timed_query!(
        "knowledge_entries",
        "knowledge_entries::upsert_annotation",
        {
            let conn = pool.conn("knowledge::upsert_annotation")?;
            let now = chrono::Utc::now().to_rfc3339();
            let id = uuid::Uuid::new_v4().to_string();

            // For annotations, the knowledge_type is based on source
            let knowledge_type = match annotation_source {
                "user" => "user_annotation",
                _ => "agent_annotation",
            };

            // Pattern key: scope_type:scope_id:hash_of_text for dedup
            let scope_key = scope_id.unwrap_or("_global");
            let pattern_key = format!(
                "{}:{}:{}",
                scope_type,
                scope_key,
                &format!("{:x}", fnv1a_hash(annotation_text))[..8]
            );

            let pattern_data = serde_json::json!({
                "scope_type": scope_type,
                "scope_id": scope_id,
            })
            .to_string();

            conn.execute(
                "INSERT INTO execution_knowledge
            (id, persona_id, knowledge_type, pattern_key, pattern_data,
             success_count, failure_count, avg_cost_usd, avg_duration_ms,
             confidence, last_execution_id, created_at, updated_at,
             scope_type, scope_id, annotation_text, annotation_source, is_verified)
         VALUES (?1, ?2, ?3, ?4, ?5, 1, 0, 0.0, 0.0, 0.5, ?6, ?7, ?7,
                 ?8, ?9, ?10, ?11, 0)
         ON CONFLICT(persona_id, knowledge_type, pattern_key) DO UPDATE SET
            annotation_text = ?10,
            annotation_source = ?11,
            success_count = success_count + 1,
            confidence = CASE
                WHEN is_verified = 1 THEN 1.0
                ELSE MIN(0.9, confidence + 0.1)
            END,
            last_execution_id = ?6,
            updated_at = ?7",
                params![
                    id,
                    persona_id,
                    knowledge_type,
                    pattern_key,
                    pattern_data,
                    execution_id,
                    now,
                    scope_type,
                    scope_id,
                    annotation_text,
                    annotation_source,
                ],
            )?;

            // Return the upserted row
            let row = conn.query_row(
        "SELECT * FROM execution_knowledge WHERE persona_id = ?1 AND knowledge_type = ?2 AND pattern_key = ?3",
        params![persona_id, knowledge_type, pattern_key],
        row_to_knowledge,
    )?;
            Ok(row)
        }
    )
}

/// FNV-1a hash for deduplication (not cryptographic).
fn fnv1a_hash(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// The annotation doors only touch annotation rows; zero affected rows means
/// the id is unknown or names a learned pattern, which is not theirs to change.
fn require_annotation_hit(changed: usize, knowledge_id: &str) -> Result<(), AppError> {
    if changed == 0 {
        return Err(AppError::NotFound(format!(
            "Knowledge annotation {knowledge_id}"
        )));
    }
    Ok(())
}

/// Mark a knowledge annotation as verified by a user.
pub fn verify_annotation(pool: &DbPool, knowledge_id: &str) -> Result<(), AppError> {
    timed_query!(
        "knowledge_entries",
        "knowledge_entries::verify_annotation",
        {
            let conn = pool.conn("knowledge::verify_annotation")?;
            let now = chrono::Utc::now().to_rfc3339();
            let changed = conn.execute(
            "UPDATE execution_knowledge SET is_verified = 1, confidence = 1.0, updated_at = ?1              WHERE id = ?2 AND knowledge_type IN ('user_annotation', 'agent_annotation')",
            params![now, knowledge_id],
        )?;
            require_annotation_hit(changed, knowledge_id)
        }
    )
}

/// Dismiss (delete) a knowledge annotation.
pub fn dismiss_annotation(pool: &DbPool, knowledge_id: &str) -> Result<(), AppError> {
    timed_query!(
        "knowledge_entries",
        "knowledge_entries::dismiss_annotation",
        {
            let conn = pool.conn("knowledge::dismiss_annotation")?;
            let changed = conn.execute(
                "DELETE FROM execution_knowledge                  WHERE id = ?1 AND knowledge_type IN ('user_annotation', 'agent_annotation')",
                params![knowledge_id],
            )?;
            require_annotation_hit(changed, knowledge_id)
        }
    )
}

/// List knowledge by scope (cross-persona). Returns entries from any persona
/// that match the given scope type and optional scope ID.
pub fn list_by_scope(
    pool: &DbPool,
    scope_type: &str,
    scope_id: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<ExecutionKnowledge>, AppError> {
    timed_query!("knowledge_entries", "knowledge_entries::list_by_scope", {
        let conn = pool.conn("knowledge::list_by_scope")?;

        let mut qb = crate::query_builder::QueryBuilder::new();
        qb.where_eq("scope_type", scope_type.to_string());
        if let Some(sid) = scope_id {
            qb.where_eq("scope_id", sid.to_string());
        }
        qb.order_by_multiple(&[
            ("is_verified", "DESC"),
            ("confidence", "DESC"),
            ("updated_at", "DESC"),
        ]);
        qb.limit(limit.unwrap_or(50));

        let sql = qb.build_select("SELECT * FROM execution_knowledge");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(qb.params_ref().as_slice(), row_to_knowledge)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(AppError::Database)
    })
}

/// Get cross-persona knowledge for prompt injection based on tool/connector assignments.
/// Returns high-confidence, tool/connector/global scoped knowledge entries.
///
/// Uses batched IN clauses instead of per-item queries to avoid N+1 overhead.
pub fn get_shared_injection(
    pool: &DbPool,
    tool_names: &[&str],
    connector_types: &[&str],
) -> Result<Vec<ExecutionKnowledge>, AppError> {
    timed_query!(
        "knowledge_entries",
        "knowledge_entries::get_shared_injection",
        {
            let conn = pool.conn("knowledge::get_shared_injection")?;

            let mut results = Vec::new();

            // Helper: build a batched query with dynamic IN clause placeholders
            fn fetch_scoped(
                conn: &rusqlite::Connection,
                scope_type: &str,
                scope_ids: &[&str],
                min_confidence: f64,
            ) -> Result<Vec<ExecutionKnowledge>, AppError> {
                if scope_ids.is_empty() {
                    return Ok(Vec::new());
                }
                let placeholders: Vec<String> = (0..scope_ids.len())
                    .map(|i| format!("?{}", i + 3))
                    .collect();
                let sql = format!(
                    "SELECT * FROM execution_knowledge
             WHERE scope_type = ?1 AND scope_id IN ({})
               AND confidence >= ?2
               AND (success_count + failure_count) >= 2
             ORDER BY is_verified DESC, confidence DESC",
                    placeholders.join(", "),
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> =
                    Vec::with_capacity(scope_ids.len() + 2);
                param_values.push(Box::new(scope_type.to_string()));
                param_values.push(Box::new(min_confidence));
                for id in scope_ids {
                    param_values.push(Box::new(id.to_string()));
                }
                let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                    param_values.iter().map(|p| p.as_ref()).collect();
                let rows = stmt.query_map(param_refs.as_slice(), row_to_knowledge)?;
                Ok(rows
                    .filter_map(|r| match r {
                        Ok(v) => Some(v),
                        Err(e) => {
                            warn!(scope = scope_type, error = %e, "Failed to read knowledge row");
                            None
                        }
                    })
                    .collect())
            }

            // Tool-scoped knowledge (single batched query)
            results.extend(fetch_scoped(&conn, "tool", tool_names, 0.5)?);

            // Connector-scoped knowledge (single batched query)
            results.extend(fetch_scoped(&conn, "connector", connector_types, 0.5)?);

            // Global knowledge
            let mut stmt = conn.prepare(
                "SELECT * FROM execution_knowledge
         WHERE scope_type = 'global'
           AND confidence >= 0.6
         ORDER BY is_verified DESC, confidence DESC
         LIMIT 10",
            )?;
            let rows = stmt.query_map([], row_to_knowledge)?;
            results.extend(rows.filter_map(|r| match r {
                Ok(v) => Some(v),
                Err(e) => {
                    warn!(scope = "global", error = %e, "Failed to read knowledge row");
                    None
                }
            }));

            // Dedup by pattern_key
            let mut seen = std::collections::HashSet::new();
            results.retain(|e| seen.insert(e.pattern_key.clone()));

            Ok(results)
        }
    )
}

/// List knowledge entries for a persona, optionally filtered by type.
pub fn list_for_persona(
    pool: &DbPool,
    persona_id: &str,
    knowledge_type: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<ExecutionKnowledge>, AppError> {
    timed_query!(
        "knowledge_entries",
        "knowledge_entries::list_for_persona",
        {
            let conn = pool.conn("knowledge::list_for_persona")?;

            let mut qb = crate::query_builder::QueryBuilder::new();
            qb.where_eq("persona_id", persona_id.to_string());
            if let Some(kt) = knowledge_type {
                qb.where_eq("knowledge_type", kt.to_string());
            }
            qb.order_by_multiple(&[("confidence", "DESC"), ("updated_at", "DESC")]);
            qb.limit(limit.unwrap_or(50));

            let sql = qb.build_select("SELECT * FROM execution_knowledge");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(qb.params_ref().as_slice(), row_to_knowledge)?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(AppError::Database)
        }
    )
}

/// A failure pattern is injected once it has been seen this many times...
const FAILURE_PATTERN_MIN_OBSERVATIONS: i64 = 3;
/// ...and only while it is still happening: a pattern not seen for this long
/// is treated as fixed and stops being repeated to the model.
const FAILURE_PATTERN_RECENCY_DAYS: i64 = 14;
/// Failure patterns get their own slot so the success rows cannot crowd them out.
const FAILURE_PATTERN_INJECTION_LIMIT: i64 = 5;

/// Get knowledge for injection into execution prompts.
///
/// Two admission criteria, one per kind of row:
/// - success-shaped rows (tool sequences, model performance, ...) by
///   `confidence`, which the upsert maintains as a recency-weighted SUCCESS
///   RATE;
/// - `failure_pattern` rows by observation count and recency. Their writer
///   (`engine::knowledge::extract_failure_pattern`) only ever records a
///   failure, so their confidence is seeded 0.0 and its EMA stays 0.0 forever:
///   a `confidence >= 0.5` gate admitted none of them, ever.
pub fn get_injection_guidance(
    pool: &DbPool,
    persona_id: &str,
    use_case_id: Option<&str>,
) -> Result<Vec<ExecutionKnowledge>, AppError> {
    timed_query!(
        "knowledge_entries",
        "knowledge_entries::get_injection_guidance",
        {
            let conn = pool.conn("knowledge::get_injection_guidance")?;
            let use_case = use_case_id.unwrap_or("");

            let mut stmt = conn.prepare(
                "SELECT * FROM execution_knowledge
             WHERE persona_id = ?1
               AND (use_case_id IS NULL OR use_case_id = ?2)
               AND knowledge_type != 'failure_pattern'
               AND confidence >= 0.5
               AND (success_count + failure_count) >= 3
             ORDER BY confidence DESC
             LIMIT 20",
            )?;
            let mut out = stmt
                .query_map(params![persona_id, use_case], row_to_knowledge)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(AppError::Database)?;

            // `updated_at` is written by the upsert as UTC RFC 3339, so a cutoff
            // in the same format compares correctly as text.
            let cutoff = (chrono::Utc::now()
                - chrono::Duration::days(FAILURE_PATTERN_RECENCY_DAYS))
            .to_rfc3339();
            let mut stmt = conn.prepare(&format!(
                "SELECT {KNOWLEDGE_COLUMNS} FROM execution_knowledge
             WHERE persona_id = ?1
               AND (use_case_id IS NULL OR use_case_id = ?2)
               AND knowledge_type = 'failure_pattern'
               AND failure_count >= ?3
               AND updated_at >= ?4
             ORDER BY failure_count DESC, updated_at DESC
             LIMIT ?5",
            ))?;
            let failures = stmt
                .query_map(
                    params![
                        persona_id,
                        use_case,
                        FAILURE_PATTERN_MIN_OBSERVATIONS,
                        cutoff,
                        FAILURE_PATTERN_INJECTION_LIMIT
                    ],
                    row_to_knowledge,
                )?
                .collect::<Result<Vec<_>, _>>()
                .map_err(AppError::Database)?;
            out.extend(failures);
            Ok(out)
        }
    )
}

/// Query execution_knowledge with an optional persona_id filter, returning mapped rows.
fn query_with_optional_persona(
    conn: &rusqlite::Connection,
    sql: &str,
    persona_id: Option<&str>,
) -> Result<Vec<ExecutionKnowledge>, AppError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = if let Some(pid) = persona_id {
        stmt.query_map(params![pid], row_to_knowledge)?
    } else {
        stmt.query_map([], row_to_knowledge)?
    };
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// Maps the `get_summary` aggregate-count row (6 columns: total + 5 category
/// sub-counts) to a tuple. Shared by the persona-filtered and unfiltered
/// branches of `get_summary`'s `count_sql` query, which previously carried a
/// byte-for-byte copy of this closure differing only in the bound params.
type SummaryCounts = (i64, i64, i64, i64, i64, i64);
fn map_summary_count_row(row: &rusqlite::Row) -> rusqlite::Result<SummaryCounts> {
    Ok((
        row.get::<_, i64>(0)?,
        row.get::<_, Option<i64>>(1)?.unwrap_or(0),
        row.get::<_, Option<i64>>(2)?.unwrap_or(0),
        row.get::<_, Option<i64>>(3)?.unwrap_or(0),
        row.get::<_, Option<i64>>(4)?.unwrap_or(0),
        row.get::<_, Option<i64>>(5)?.unwrap_or(0),
    ))
}

/// Get a summary of the knowledge graph for dashboard display.
pub fn get_summary(
    pool: &DbPool,
    persona_id: Option<&str>,
) -> Result<KnowledgeGraphSummary, AppError> {
    timed_query!("knowledge_entries", "knowledge_entries::get_summary", {
        let conn = pool.conn("knowledge::get_summary")?;

        let where_clause = if persona_id.is_some() {
            "WHERE persona_id = ?1"
        } else {
            ""
        };

        let count_sql = format!(
        "SELECT
            COUNT(*) as total,
            SUM(CASE WHEN knowledge_type = 'tool_sequence' THEN 1 ELSE 0 END),
            SUM(CASE WHEN knowledge_type = 'failure_pattern' THEN 1 ELSE 0 END),
            SUM(CASE WHEN knowledge_type = 'model_performance' THEN 1 ELSE 0 END),
            SUM(CASE WHEN knowledge_type IN ('agent_annotation','user_annotation') THEN 1 ELSE 0 END),
            SUM(CASE WHEN knowledge_type IN ('agent_annotation','user_annotation') AND is_verified = 0 THEN 1 ELSE 0 END)
         FROM execution_knowledge {where_clause}"
    );

        let (total, tool_seq, fail_pat, model_perf, annotation_cnt, unverified_cnt) =
            if let Some(pid) = persona_id {
                conn.query_row(&count_sql, params![pid], map_summary_count_row)?
            } else {
                conn.query_row(&count_sql, [], map_summary_count_row)?
            };

        let top_sql = format!(
            "SELECT * FROM execution_knowledge {where_clause}
         ORDER BY confidence DESC, (success_count + failure_count) DESC
         LIMIT 10"
        );
        let top_patterns = query_with_optional_persona(&conn, &top_sql, persona_id)?;

        let recent_sql = format!(
            "SELECT * FROM execution_knowledge {where_clause}
         ORDER BY updated_at DESC
         LIMIT 10"
        );
        let recent_learnings = query_with_optional_persona(&conn, &recent_sql, persona_id)?;

        Ok(KnowledgeGraphSummary {
            total_entries: total,
            tool_sequence_count: tool_seq,
            failure_pattern_count: fail_pat,
            model_performance_count: model_perf,
            annotation_count: annotation_cnt,
            unverified_annotation_count: unverified_cnt,
            top_patterns,
            recent_learnings,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init_test_db;
    use crate::models::CreatePersonaInput;
    use crate::repos::core::personas;

    fn setup() -> (DbPool, String) {
        let pool = init_test_db().unwrap();
        let persona = personas::create(
            &pool,
            CreatePersonaInput {
                name: "Knowledge Agent".into(),
                system_prompt: "You are a test agent.".into(),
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
        let id = persona.id.clone();
        (pool, id)
    }

    /// A real read error on the prior row (here: a BLOB stored where the
    /// `pattern_data` TEXT is read) must abort the upsert. Only a missing row
    /// starts a fresh `recentResults` window; mapping every error to "no row"
    /// restarted the sparkline while the counters kept accumulating.
    #[test]
    fn a_prior_row_read_error_aborts_the_upsert_instead_of_resetting_history() {
        let (pool, persona_id) = setup();
        for i in 0..3 {
            upsert(
                &pool,
                &persona_id,
                None,
                "tool_sequence",
                "k",
                "{}",
                true,
                0.0,
                1.0,
                &format!("exec-{i}"),
            )
            .unwrap();
        }
        {
            let conn = pool.conn("test:knowledge-blob").unwrap();
            conn.execute(
                "UPDATE execution_knowledge SET pattern_data = x'DEADBEEF' WHERE pattern_key = 'k'",
                [],
            )
            .unwrap();
        }
        let res = upsert(
            &pool,
            &persona_id,
            None,
            "tool_sequence",
            "k",
            "{}",
            false,
            0.0,
            1.0,
            "exec-3",
        );
        assert!(
            res.is_err(),
            "a read error must propagate, not restart the window"
        );
        let conn = pool.conn("test:knowledge-blob-after").unwrap();
        let (succ, fail): (i64, i64) = conn
            .query_row(
                "SELECT success_count AS s, failure_count AS f FROM execution_knowledge WHERE pattern_key = 'k'",
                [],
                |r| Ok((r.get("s")?, r.get("f")?)),
            )
            .unwrap();
        assert_eq!(
            (succ, fail),
            (3, 0),
            "counters must not advance on an aborted upsert"
        );
    }

    #[test]
    fn annotation_doors_refuse_learned_patterns_and_unknown_ids() {
        let (pool, persona_id) = setup();
        upsert(
            &pool,
            &persona_id,
            None,
            "tool_sequence",
            "learned",
            "{}",
            true,
            0.0,
            1.0,
            "exec-1",
        )
        .unwrap();
        let learned_id = list_for_persona(&pool, &persona_id, None, None).unwrap()[0]
            .id
            .clone();

        assert!(matches!(
            dismiss_annotation(&pool, &learned_id),
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            verify_annotation(&pool, &learned_id),
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            dismiss_annotation(&pool, "no-such-id"),
            Err(AppError::NotFound(_))
        ));
        let rows = list_for_persona(&pool, &persona_id, None, None).unwrap();
        assert_eq!(rows.len(), 1, "learned pattern must survive dismiss");
        assert!(!rows[0].is_verified, "learned pattern must not be verified");
    }

    /// Now that an annotation row can exist (e71 widened the type CHECK), the
    /// positive path of the annotation doors: verify marks it verified at full
    /// confidence, dismiss deletes it, and neither touches a learned pattern.
    #[test]
    fn annotation_doors_verify_and_dismiss_a_real_annotation_row() {
        let (pool, persona_id) = setup();
        upsert(
            &pool,
            &persona_id,
            None,
            "tool_sequence",
            "learned",
            "{}",
            true,
            0.0,
            1.0,
            "exec-1",
        )
        .unwrap();
        let note = upsert_annotation(
            &pool,
            &persona_id,
            "global",
            None,
            "prefer retries",
            "user",
            None,
        )
        .unwrap();
        assert_eq!(note.knowledge_type, "user_annotation");
        assert!(!note.is_verified);

        verify_annotation(&pool, &note.id).unwrap();
        let verified = list_for_persona(&pool, &persona_id, Some("user_annotation"), None).unwrap();
        assert_eq!(verified.len(), 1);
        assert!(verified[0].is_verified);
        assert!((verified[0].confidence - 1.0).abs() < f64::EPSILON);

        dismiss_annotation(&pool, &note.id).unwrap();
        let rest = list_for_persona(&pool, &persona_id, None, None).unwrap();
        assert_eq!(rest.len(), 1, "only the annotation is dismissed");
        assert_eq!(rest[0].knowledge_type, "tool_sequence");
        assert!(matches!(
            dismiss_annotation(&pool, &note.id),
            Err(AppError::NotFound(_))
        ));
    }

    /// The first test this file has ever had, and it FAILED on its first run
    /// with `NOT NULL constraint failed: execution_knowledge.avg_cost_usd` —
    /// which is the finding, not an accident.
    ///
    /// `row_to_knowledge` collapsed a NULL `avg_cost_usd` to `0.0`, and the
    /// mapper now carries `Option<f64>` instead (unknown money is not zero
    /// money). But **this column is NOT NULL**, so a NULL is unreachable from
    /// the migrated schema: an unrecorded pattern cost is written as a literal
    /// `0.0` by the write path, and no mapper can tell it apart from a pattern
    /// that genuinely cost nothing. The mapper is no longer where the fact is
    /// destroyed; the COLUMN is. Widening it (plus the upsert's EMA, which
    /// arithmetic on NULL would turn to NULL) is a separate change with its
    /// own migration.
    ///
    /// So this test pins both halves: the constraint that makes the absence
    /// unrepresentable today, and the real zero that must keep round-tripping
    /// as `Some(0.0)` once it is.
    #[test]
    fn an_unrecorded_pattern_cost_is_unrepresentable_and_a_real_zero_round_trips() {
        let (pool, persona_id) = setup();

        upsert(
            &pool,
            &persona_id,
            None,
            "tool_sequence",
            "unpriced",
            "{}",
            true,
            0.0,
            1_000.0,
            "exec-1",
        )
        .unwrap();
        upsert(
            &pool,
            &persona_id,
            None,
            "tool_sequence",
            "free",
            "{}",
            true,
            0.0,
            1_000.0,
            "exec-2",
        )
        .unwrap();

        // The storage layer refuses the absence outright.
        {
            let conn = pool.conn("knowledge::test").unwrap();
            let err = conn
                .execute(
                    "UPDATE execution_knowledge SET avg_cost_usd = NULL WHERE pattern_key = 'unpriced'",
                    [],
                )
                .expect_err("avg_cost_usd is NOT NULL — if this now succeeds, widen this test");
            assert!(
                err.to_string().contains("NOT NULL"),
                "expected a NOT NULL violation, got {err}"
            );
        }

        let rows = list_for_persona(&pool, &persona_id, None, None).unwrap();
        assert_eq!(rows.len(), 2);
        let by_key = |key: &str| {
            rows.iter()
                .find(|r| r.pattern_key == key)
                .unwrap_or_else(|| panic!("missing {key}"))
        };
        // Both read as a real zero, because that is what is on disk. The
        // mapper's `Option` is what makes the absence expressible the day the
        // column allows it — it is not what makes it true today.
        assert_eq!(by_key("unpriced").avg_cost_usd, Some(0.0));
        assert_eq!(by_key("free").avg_cost_usd, Some(0.0));
    }

    /// The upsert is an exponential moving average (alpha = 0.2), not a
    /// cumulative one, and it runs inside an IMMEDIATE transaction so the
    /// `recentResults` read-modify-write cannot interleave with a concurrent
    /// upsert of the same key. Both properties are asserted from the values
    /// that come back out rather than from the SQL text.
    ///
    /// Seed 1.00, then a 0.00 sample: EMA gives 1.00*0.8 + 0.00*0.2 = 0.80.
    /// A cumulative average would give 0.50, which is what this test would
    /// have caught had it existed when the form changed.
    #[test]
    fn the_ema_upsert_round_trips_and_weights_the_recent_sample() {
        let (pool, persona_id) = setup();

        upsert(
            &pool,
            &persona_id,
            None,
            "model_performance",
            "sonnet",
            "{}",
            true,
            1.00,
            2_000.0,
            "exec-1",
        )
        .unwrap();

        let seeded = &list_for_persona(&pool, &persona_id, None, None).unwrap()[0];
        assert_eq!(seeded.avg_cost_usd, Some(1.00));
        assert_eq!(seeded.success_count, 1);
        assert_eq!(seeded.failure_count, 0);

        upsert(
            &pool,
            &persona_id,
            None,
            "model_performance",
            "sonnet",
            "{}",
            false,
            0.00,
            0.0,
            "exec-2",
        )
        .unwrap();

        let rows = list_for_persona(&pool, &persona_id, None, None).unwrap();
        assert_eq!(rows.len(), 1, "the unique key must upsert, not duplicate");
        let row = &rows[0];
        assert_eq!(row.success_count, 1);
        assert_eq!(row.failure_count, 1);
        let cost = row.avg_cost_usd.expect("a seeded cost is never unknown");
        assert!(
            (cost - 0.80).abs() < 1e-9,
            "EMA(alpha=0.2) over 1.00 then 0.00 is 0.80, got {cost}"
        );
        assert!((row.avg_duration_ms - 1_600.0).abs() < 1e-9);
        assert!((row.confidence - 0.80).abs() < 1e-9);

        // The read-modify-write inside the IMMEDIATE transaction kept both
        // outcomes in the sparkline, in order.
        let recent: Vec<bool> = serde_json::from_str::<serde_json::Value>(&row.pattern_data)
            .unwrap()
            .get("recentResults")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .expect("recentResults must survive the merge");
        assert_eq!(recent, vec![true, false]);
        assert_eq!(row.last_execution_id.as_deref(), Some("exec-2"));
    }

    fn record_failure(pool: &DbPool, persona_id: &str, key: &str, exec: &str) {
        upsert(
            pool,
            persona_id,
            None,
            "failure_pattern",
            key,
            r#"{"sample_error":"Rate limit exceeded for tool X"}"#,
            false,
            0.0,
            10.0,
            exec,
        )
        .unwrap();
    }

    /// failure-patterns-never-injected: a failure pattern is written with
    /// confidence 0.0 and its EMA can only stay there, so a confidence gate
    /// never admitted one. Three failures with one pattern must reach the
    /// injection query, in their own slot beside the success rows.
    #[test]
    fn a_repeated_failure_pattern_is_injected_despite_zero_confidence() {
        let (pool, persona_id) = setup();
        for i in 0..3 {
            record_failure(&pool, &persona_id, "rate limit exceeded", &format!("f-{i}"));
        }
        // One sighting is not a pattern yet.
        record_failure(&pool, &persona_id, "one-off", "f-x");
        // 20+ strong success rows must not crowd the failure out.
        for k in 0..22 {
            for i in 0..3 {
                upsert(
                    &pool,
                    &persona_id,
                    None,
                    "tool_sequence",
                    &format!("seq-{k}"),
                    "{}",
                    true,
                    0.0,
                    1.0,
                    &format!("s-{k}-{i}"),
                )
                .unwrap();
            }
        }

        let stored = list_for_persona(&pool, &persona_id, Some("failure_pattern"), None).unwrap();
        let repeated = stored
            .iter()
            .find(|r| r.pattern_key == "rate limit exceeded")
            .unwrap();
        assert_eq!(repeated.failure_count, 3);
        assert!(
            repeated.confidence.abs() < f64::EPSILON,
            "the writer keeps a failure pattern at confidence 0.0"
        );

        let injected = get_injection_guidance(&pool, &persona_id, None).unwrap();
        let failures: Vec<&str> = injected
            .iter()
            .filter(|e| e.knowledge_type == "failure_pattern")
            .map(|e| e.pattern_key.as_str())
            .collect();
        assert_eq!(failures, vec!["rate limit exceeded"]);
        assert_eq!(
            injected
                .iter()
                .filter(|e| e.knowledge_type == "tool_sequence")
                .count(),
            20,
            "the success slot keeps its own cap"
        );
    }

    /// A pattern not seen inside the recency window is treated as fixed.
    #[test]
    fn a_stale_failure_pattern_is_not_injected() {
        let (pool, persona_id) = setup();
        for i in 0..4 {
            record_failure(&pool, &persona_id, "old failure", &format!("f-{i}"));
        }
        let stale = (chrono::Utc::now() - chrono::Duration::days(FAILURE_PATTERN_RECENCY_DAYS + 1))
            .to_rfc3339();
        pool.conn("test:knowledge-stale")
            .unwrap()
            .execute(
                "UPDATE execution_knowledge SET updated_at = ?1 WHERE pattern_key = 'old failure'",
                params![stale],
            )
            .unwrap();

        let injected = get_injection_guidance(&pool, &persona_id, None).unwrap();
        assert!(
            injected
                .iter()
                .all(|e| e.knowledge_type != "failure_pattern"),
            "{injected:?}"
        );
    }
}
