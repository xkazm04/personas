//! Structured extraction for knowledge bases: turn a document corpus into
//! typed, queryable rows instead of prose to be re-read.
//!
//! Two passes with a human gate between them (see
//! `src/features/vault/shared/vector/DESIGN.md`):
//!   1. `infer_schema` — sample chunks, ask the model what entity types and
//!      fields the corpus contains. Cheap, one CLI call, nothing persisted.
//!   2. (user reviews/edits the proposed schema)
//!   3. `run_extraction` — for each document, extract rows matching the
//!      approved schema and write `kb_entities`, keeping each row's page.
//!
//! Both passes reuse the one-shot CLI helper the rest of the codebase uses
//! (`run_claude_prompt_text_inner`); this module owns only the prompts, the
//! JSON parsing, and the storage.

use rusqlite::params;
use tauri::{AppHandle, Emitter};

use crate::commands::design::n8n_transform::run_claude_prompt_text_inner;
use crate::db::models::{
    KbEntity, KbExtractionProgress, KbExtractionRun, KbExtractionSchema, KbSchemaEntity,
};
use crate::db::UserDbPool;
use crate::engine::ai_helpers;
use crate::engine::cli_process::{headless_claude_args, with_escalation, AttemptError};
use crate::error::AppError;
use personas_core::model_class::{CallClass, ClassRoute};

/// Call class for both passes: pulling typed facts out of document text into
/// a schema. The model and effort come from the class table
/// (`personas_core::model_class`); a parse failure escalates once.
const EXTRACTION_CLASS: CallClass = CallClass::Extract;

/// Chunks sampled for schema inference. A schema is a shape, not a census —
/// a spread across the corpus is enough to see the entity types, and keeping
/// this bounded keeps pass 1 a single cheap call.
const INFER_SAMPLE_CHUNKS: usize = 40;

/// Max characters of document text fed to one extraction call. Documents
/// larger than this are truncated for the pass (a follow-up could window them);
/// the cap is the per-document budget backstop the DESIGN calls for.
const EXTRACT_DOC_CHAR_CAP: usize = 24_000;

const PROGRESS_EVENT: &str = crate::engine::event_registry::event_name::KB_EXTRACTION_PROGRESS;

fn build_args(route: ClassRoute) -> crate::engine::types::CliArgs {
    headless_claude_args(
        route.model,
        route.effort,
        &["--max-turns".to_string(), "1".to_string()],
    )
}

// ── Pass 1: schema inference ────────────────────────────────────────────────

/// Sample chunks across the KB and ask the model to propose an extraction
/// schema. Returns the proposal — it is NOT persisted; the user edits it and
/// hands the approved version to `run_extraction`.
pub async fn infer_schema(
    user_db: &UserDbPool,
    kb_id: &str,
) -> Result<KbExtractionSchema, AppError> {
    let samples = sample_chunks(user_db, kb_id, INFER_SAMPLE_CHUNKS)?;
    if samples.is_empty() {
        return Err(AppError::Validation(
            "This knowledge base has no indexed text to infer a schema from.".into(),
        ));
    }

    let corpus = samples.join("\n---\n");
    let prompt_text = format!(
        "You are designing a database schema to extract structured data from a document corpus.\n\
         Below are sample passages from the corpus, separated by `---`.\n\n\
         Identify the distinct TYPES OF OBJECTS the corpus describes (e.g. for construction \
         drawings: footing, slab, cable_run; for invoices: line_item, party). For each type, \
         list the ATTRIBUTES worth pulling into columns. Prefer a small number of well-chosen \
         types and fields over an exhaustive list.\n\n\
         Respond with ONLY a fenced ```json block of this exact shape:\n\
         {{\"entities\":[{{\"entityType\":\"snake_case_singular\",\"description\":\"one line\",\
         \"fields\":[{{\"name\":\"snake_case\",\"description\":\"what it holds\"}}]}}]}}\n\n\
         Corpus samples:\n\n{corpus}"
    );

    let schema: KbExtractionSchema = with_escalation(EXTRACTION_CLASS, |route| {
        let prompt_text = prompt_text.clone();
        async move {
            let (output, _session, _) = run_claude_prompt_text_inner(
                prompt_text,
                &build_args(route),
                None,
                None,
                None,
                120,
            )
            .await
            .map_err(|e| {
                AttemptError::Fatal(AppError::Internal(format!(
                    "Schema inference call failed: {e}"
                )))
            })?;
            parse_schema_output(&output).map_err(AttemptError::BadOutput)
        }
    })
    .await?;

    if schema.entities.is_empty() {
        return Err(AppError::Validation(
            "The model found no structured entity types in this corpus.".into(),
        ));
    }

    Ok(schema)
}

// ── Pass 2: extraction ──────────────────────────────────────────────────────

/// Create an extraction run and process every document in the KB against the
/// approved schema, writing `kb_entities`. Emits progress on `PROGRESS_EVENT`.
/// Long-running — call from a spawned task, not inline in a command.
///
/// Every run ends in exactly one terminal progress event and one terminal
/// ledger row, whatever happens:
/// - `completed` when at least one attempted document extracted (a partial
///   failure carries `documents_failed`);
/// - `failed` with an `error` when every attempted document's extraction
///   failed (no model call worked: a missing CLI, a rate limit, bad output)
///   or the run aborted (a DB read/write error mid-loop).
pub async fn run_extraction(
    app: AppHandle,
    user_db: UserDbPool,
    kb_id: String,
    run_id: String,
    schema: KbExtractionSchema,
) -> Result<(), AppError> {
    let mut emit = |progress: &KbExtractionProgress| emit_progress(&app, progress);
    run_extraction_with(
        &user_db,
        &kb_id,
        &run_id,
        &schema,
        &mut emit,
        |prompt, title, text| async move { extract_document(&prompt, &title, &text).await },
    )
    .await
}

/// Send one progress event. A dropped event is logged, not fatal: the run
/// ledger row still records the outcome for the tab to read on reopen.
pub fn emit_progress(app: &AppHandle, progress: &KbExtractionProgress) {
    if let Err(e) = app.emit(PROGRESS_EVENT, progress) {
        tracing::warn!(run_id = %progress.run_id, error = %e, "Failed to emit KB extraction progress");
    }
}

/// The terminal `failed` event for a run that never produced its own (it
/// panicked, or it aborted before the first document). Counts are unknown
/// here, so they read zero; the reason is what matters.
pub fn failed_progress(kb_id: &str, run_id: &str, error: &str) -> KbExtractionProgress {
    KbExtractionProgress {
        run_id: run_id.to_string(),
        kb_id: kb_id.to_string(),
        status: "failed".into(),
        error: Some(error.to_string()),
        ..Default::default()
    }
}

/// The run loop with its two side doors injected (event sink, per-document
/// extractor) so the terminal-state contract is testable without a window or
/// a model CLI.
async fn run_extraction_with<F, Fut>(
    user_db: &UserDbPool,
    kb_id: &str,
    run_id: &str,
    schema: &KbExtractionSchema,
    emit: &mut (dyn FnMut(&KbExtractionProgress) + Send),
    extract: F,
) -> Result<(), AppError>
where
    F: Fn(String, String, String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<ExtractedRow>, AppError>>,
{
    let mut progress = KbExtractionProgress {
        run_id: run_id.to_string(),
        kb_id: kb_id.to_string(),
        status: "running".into(),
        ..Default::default()
    };

    let outcome =
        extract_documents(user_db, kb_id, run_id, schema, &mut progress, emit, extract).await;

    progress.current_document = None;
    let error = match outcome {
        Err(e) => Some(e.to_string()),
        Ok((last_error, documents_empty)) => {
            let attempted = progress.documents_done.saturating_sub(documents_empty);
            if attempted > 0 && progress.documents_failed == attempted {
                Some(format!(
                    "Extraction failed for all {attempted} document(s). Last error: {}",
                    last_error.unwrap_or_default()
                ))
            } else {
                None
            }
        }
    };
    // The ledger first, so a tab reopened after this event reads the same
    // outcome. A ledger write that fails is still reported on the event.
    let finalized = finalize_run(
        user_db,
        run_id,
        progress.entities_found as i32,
        error.as_deref(),
    );
    progress.status = if error.is_some() {
        "failed"
    } else {
        "completed"
    }
    .into();
    progress.error = match (&error, &finalized) {
        (Some(e), _) => Some(e.clone()),
        (None, Err(fe)) => Some(fe.to_string()),
        (None, Ok(())) => None,
    };
    emit(&progress);
    finalized?;
    match error {
        Some(e) => Err(AppError::Internal(format!("KB extraction run failed: {e}"))),
        None => Ok(()),
    }
}

/// The per-document loop. `Ok` carries the last per-document extraction
/// error (if any) and how many documents had no text to extract from; `Err`
/// is an abort.
async fn extract_documents<F, Fut>(
    user_db: &UserDbPool,
    kb_id: &str,
    run_id: &str,
    schema: &KbExtractionSchema,
    progress: &mut KbExtractionProgress,
    emit: &mut (dyn FnMut(&KbExtractionProgress) + Send),
    extract: F,
) -> Result<(Option<String>, usize), AppError>
where
    F: Fn(String, String, String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<ExtractedRow>, AppError>>,
{
    let docs = crate::engine::kb_ingest::list_kb_documents(user_db, kb_id, None, None)?;
    let indexed: Vec<_> = docs.into_iter().filter(|d| d.status == "indexed").collect();
    progress.documents_total = indexed.len();

    let schema_prompt = render_schema_for_prompt(&schema.entities);
    let mut last_error: Option<String> = None;
    let mut documents_empty = 0usize;

    for (i, doc) in indexed.iter().enumerate() {
        progress.current_document = Some(doc.title.clone());
        emit(progress);

        let (text, pages) = document_text(user_db, &doc.id, EXTRACT_DOC_CHAR_CAP)?;
        if text.trim().is_empty() {
            progress.documents_done = i + 1;
            documents_empty += 1;
            continue;
        }

        match extract(schema_prompt.clone(), doc.title.clone(), text).await {
            Ok(rows) => {
                let stored = store_entities(user_db, run_id, kb_id, &doc.id, &pages, rows)?;
                progress.entities_found += stored;
            }
            Err(e) => {
                // One bad document should not abort the whole run: count it
                // and keep going, same posture as ingest_files. The count is
                // what lets the run say "N of M failed" instead of a clean
                // finish over an empty table.
                tracing::warn!(doc = %doc.title, error = %e, "Entity extraction failed for document");
                progress.documents_failed += 1;
                last_error = Some(e.to_string());
            }
        }

        progress.documents_done = i + 1;
        emit(progress);
    }
    Ok((last_error, documents_empty))
}

/// Extract rows from one document's text against the schema.
async fn extract_document(
    schema_prompt: &str,
    title: &str,
    text: &str,
) -> Result<Vec<ExtractedRow>, AppError> {
    let prompt_text = format!(
        "Extract structured data from the document below, following this schema:\n\n\
         {schema_prompt}\n\n\
         Rules:\n\
         - Emit one object per real instance you find. Do not invent data.\n\
         - `entityType` must be one of the schema types above.\n\
         - `entityKey` is a short human label for the instance (e.g. \"F10 footing\").\n\
         - `attributes` holds the schema fields you could fill; omit fields not stated.\n\
         - `page` is the page number if the text marks one (look for \"[page N]\"), else null.\n\
         - `confidence` is 0.0-1.0: 1.0 for values stated verbatim, lower when inferred.\n\n\
         Respond with ONLY a fenced ```json block: \
         {{\"rows\":[{{\"entityType\":\"...\",\"entityKey\":\"...\",\"attributes\":{{}},\
         \"page\":null,\"confidence\":1.0}}]}}\n\n\
         Document \"{title}\":\n\n{text}"
    );

    with_escalation(EXTRACTION_CLASS, |route| {
        let prompt_text = prompt_text.clone();
        async move {
            let (output, _session, _) = run_claude_prompt_text_inner(
                prompt_text,
                &build_args(route),
                None,
                None,
                None,
                180,
            )
            .await
            .map_err(|e| {
                AttemptError::Fatal(AppError::Internal(format!("Extraction call failed: {e}")))
            })?;
            parse_extraction_output(&output).map_err(AttemptError::BadOutput)
        }
    })
    .await
}

/// Pass 1's existing validator: a fenced JSON block that deserializes into a
/// schema. `Err` is the rejection reason [`with_escalation`] escalates on.
fn parse_schema_output(output: &str) -> Result<KbExtractionSchema, String> {
    let json = ai_helpers::extract_fenced_block(output, "json")
        .ok_or_else(|| "The model did not return a JSON schema block.".to_string())?;
    serde_json::from_str(&json).map_err(|e| format!("Proposed schema was not valid: {e}"))
}

/// Pass 2's existing validator: a fenced JSON block of `{"rows": [...]}`.
fn parse_extraction_output(output: &str) -> Result<Vec<ExtractedRow>, String> {
    let json = ai_helpers::extract_fenced_block(output, "json")
        .ok_or_else(|| "No JSON block in extraction output.".to_string())?;
    let parsed: ExtractionResponse = serde_json::from_str(&json)
        .map_err(|e| format!("Extraction output was not valid JSON: {e}"))?;
    Ok(parsed.rows)
}

// ── Storage / reads ─────────────────────────────────────────────────────────

/// Create a `kb_extraction_runs` row up front so the UI has a handle to track;
/// status starts `running` and is closed out by `finalize_run`.
pub fn create_run(
    user_db: &UserDbPool,
    kb_id: &str,
    run_id: &str,
    schema: &KbExtractionSchema,
) -> Result<(), AppError> {
    let schema_json = serde_json::to_string(schema)
        .map_err(|e| AppError::Internal(format!("Failed to serialize schema: {e}")))?;
    let conn = user_db.get()?;
    conn.execute(
        "INSERT INTO kb_extraction_runs (id, kb_id, schema_json, status) VALUES (?1, ?2, ?3, 'running')",
        params![run_id, kb_id, schema_json],
    )?;
    Ok(())
}

/// Mark a run terminal. `error` present ⇒ failed; else completed.
pub fn finalize_run(
    user_db: &UserDbPool,
    run_id: &str,
    entity_count: i32,
    error: Option<&str>,
) -> Result<(), AppError> {
    let status = if error.is_some() {
        "failed"
    } else {
        "completed"
    };
    let conn = user_db.get()?;
    conn.execute(
        "UPDATE kb_extraction_runs
         SET status = ?1, entity_count = ?2, error_message = ?3, completed_at = datetime('now')
         WHERE id = ?4",
        params![status, entity_count, error, run_id],
    )?;
    Ok(())
}

fn store_entities(
    user_db: &UserDbPool,
    run_id: &str,
    kb_id: &str,
    document_id: &str,
    doc_pages: &[Option<i32>],
    rows: Vec<ExtractedRow>,
) -> Result<usize, AppError> {
    if rows.is_empty() {
        return Ok(0);
    }
    let conn = user_db.get()?;
    let mut stmt = conn.prepare(
        "INSERT INTO kb_entities
            (id, run_id, kb_id, document_id, source_page, entity_type, entity_key,
             attributes_json, extraction_confidence, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, datetime('now'))",
    )?;
    let mut n = 0;
    for row in rows {
        // Trust the model's page only if it's a page the document actually has;
        // otherwise fall back to the document's first known page (better a real
        // page than a hallucinated one).
        let page = row
            .page
            .filter(|p| doc_pages.contains(&Some(*p)))
            .or_else(|| doc_pages.iter().flatten().next().copied());
        let attrs = serde_json::to_string(&row.attributes).unwrap_or_else(|_| "{}".into());
        let confidence = row.confidence.unwrap_or(1.0).clamp(0.0, 1.0);
        stmt.execute(params![
            uuid::Uuid::new_v4().to_string(),
            run_id,
            kb_id,
            document_id,
            page,
            row.entity_type,
            row.entity_key,
            attrs,
            confidence,
        ])?;
        n += 1;
    }
    Ok(n)
}

/// All extraction runs for a KB, newest first.
pub fn list_runs(user_db: &UserDbPool, kb_id: &str) -> Result<Vec<KbExtractionRun>, AppError> {
    let conn = user_db.get()?;
    let mut stmt = conn.prepare(
        "SELECT id, kb_id, schema_json, status, entity_count, error_message, created_at, completed_at
         FROM kb_extraction_runs WHERE kb_id = ?1 ORDER BY created_at DESC",
    )?;
    let rows = stmt
        .query_map(params![kb_id], |row| {
            Ok(KbExtractionRun {
                id: row.get(0)?,
                kb_id: row.get(1)?,
                schema_json: row.get(2)?,
                status: row.get(3)?,
                entity_count: row.get(4)?,
                error_message: row.get(5)?,
                created_at: row.get(6)?,
                completed_at: row.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Extracted entities for a KB, optionally filtered to one entity type,
/// with the source document title hydrated for display.
pub fn list_entities(
    user_db: &UserDbPool,
    kb_id: &str,
    entity_type: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Vec<KbEntity>, AppError> {
    let conn = user_db.get()?;
    let mut stmt = conn.prepare(
        "SELECT e.id, e.run_id, e.kb_id, e.document_id, d.title, e.source_page,
                e.entity_type, e.entity_key, e.attributes_json, e.extraction_confidence, e.created_at
         FROM kb_entities e
         LEFT JOIN kb_documents d ON d.id = e.document_id
         WHERE e.kb_id = ?1 AND (?2 IS NULL OR e.entity_type = ?2)
         ORDER BY e.entity_type, e.created_at, e.id
         LIMIT CASE WHEN ?3 IS NULL THEN -1 ELSE ?3 END
         OFFSET COALESCE(?4, 0)",
    )?;
    let rows = stmt
        .query_map(
            params![kb_id, entity_type, limit, offset.unwrap_or(0)],
            |row| {
                let attrs_json: String = row.get(8)?;
                Ok(KbEntity {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    kb_id: row.get(2)?,
                    document_id: row.get(3)?,
                    document_title: row.get(4)?,
                    source_page: row.get(5)?,
                    entity_type: row.get(6)?,
                    entity_key: row.get(7)?,
                    attributes: serde_json::from_str(&attrs_json).ok(),
                    extraction_confidence: row.get(9)?,
                    created_at: row.get(10)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

// ── Helpers ─────────────────────────────────────────────────────────────────

/// A spread of chunk contents across the KB for schema inference.
fn sample_chunks(user_db: &UserDbPool, kb_id: &str, limit: usize) -> Result<Vec<String>, AppError> {
    let conn = user_db.get()?;
    // Order by document then chunk so the sample spans documents rather than
    // taking the first N chunks of the first document.
    let mut stmt = conn.prepare(
        "SELECT content FROM kb_chunks WHERE kb_id = ?1 ORDER BY document_id, chunk_index LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![kb_id, limit as i64], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A document's chunk text (page-annotated, capped) plus the distinct pages it
/// spans. The `[page N]` markers let the extractor attribute rows to pages.
fn document_text(
    user_db: &UserDbPool,
    document_id: &str,
    char_cap: usize,
) -> Result<(String, Vec<Option<i32>>), AppError> {
    let conn = user_db.get()?;
    let mut stmt = conn.prepare(
        "SELECT content, source_page FROM kb_chunks WHERE document_id = ?1 ORDER BY chunk_index",
    )?;
    let rows = stmt
        .query_map(params![document_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<i32>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut text = String::new();
    let mut pages: Vec<Option<i32>> = Vec::new();
    for (content, page) in rows {
        if !pages.contains(&page) {
            pages.push(page);
        }
        if let Some(p) = page {
            text.push_str(&format!("[page {p}]\n"));
        }
        text.push_str(&content);
        text.push_str("\n\n");
        if text.len() >= char_cap {
            text.truncate(char_cap);
            break;
        }
    }
    Ok((text, pages))
}

/// Render the schema as a compact description for the extraction prompt.
fn render_schema_for_prompt(entities: &[KbSchemaEntity]) -> String {
    let mut out = String::new();
    for e in entities {
        out.push_str(&format!("- {} ({})\n", e.entity_type, e.description));
        for f in &e.fields {
            out.push_str(&format!("    - {}: {}\n", f.name, f.description));
        }
    }
    out
}

// ── Wire types for the extraction CLI response ──────────────────────────────

#[derive(serde::Deserialize)]
struct ExtractionResponse {
    #[serde(default)]
    rows: Vec<ExtractedRow>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtractedRow {
    entity_type: String,
    entity_key: String,
    #[serde(default)]
    attributes: serde_json::Value,
    #[serde(default)]
    page: Option<i32>,
    #[serde(default)]
    confidence: Option<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_validator_rejects_what_the_escalation_keys_on() {
        assert!(parse_extraction_output("no block here").is_err());
        assert!(parse_extraction_output(
            "```json
{not json
```"
        )
        .is_err());
        let ok = parse_extraction_output(
            "```json
{\"rows\":[{\"entityType\":\"footing\",\"entityKey\":\"F1\",             \"attributes\":{},\"page\":null,\"confidence\":1.0}]}
```",
        )
        .expect("well-formed rows parse");
        assert_eq!(ok.len(), 1);

        assert!(parse_schema_output("prose only").is_err());
    }

    fn seeded_run(docs: &[&str]) -> Result<(UserDbPool, KbExtractionSchema), AppError> {
        let db = crate::db::init_test_user_db()?;
        let conn = db.get()?;
        conn.execute(
            "INSERT INTO knowledge_bases (id, credential_id, name) VALUES ('kb', 'cred', 'KB')",
            [],
        )?;
        for (i, doc) in docs.iter().enumerate() {
            conn.execute(
                "INSERT INTO kb_documents (id, kb_id, source_type, title, content_hash, status)
                 VALUES (?1, 'kb', 'text', ?1, ?1, 'indexed')",
                params![doc],
            )?;
            conn.execute(
                "INSERT INTO kb_chunks (id, kb_id, document_id, chunk_index, content)
                 VALUES (?1, 'kb', ?2, 0, 'footing F1 is 2m wide')",
                params![format!("chunk-{i}"), doc],
            )?;
        }
        let schema = KbExtractionSchema {
            entities: vec![KbSchemaEntity {
                entity_type: "footing".into(),
                description: "a footing".into(),
                fields: vec![],
            }],
        };
        create_run(&db, "kb", "run", &schema)?;
        Ok((db, schema))
    }

    fn run_row(db: &UserDbPool) -> Result<(String, Option<String>), AppError> {
        let conn = db.get()?;
        Ok(conn.query_row(
            "SELECT status, error_message FROM kb_extraction_runs WHERE id = 'run'",
            [],
            |row| Ok((row.get("status")?, row.get("error_message")?)),
        )?)
    }

    fn one_row() -> Vec<ExtractedRow> {
        vec![ExtractedRow {
            entity_type: "footing".into(),
            entity_key: "F1".into(),
            attributes: serde_json::json!({}),
            page: None,
            confidence: None,
        }]
    }

    #[tokio::test]
    async fn every_document_failing_finalizes_failed_not_completed() -> Result<(), AppError> {
        let (db, schema) = seeded_run(&["a", "b"])?;
        let mut events: Vec<KbExtractionProgress> = Vec::new();
        let outcome = run_extraction_with(
            &db,
            "kb",
            "run",
            &schema,
            &mut |p| events.push(p.clone()),
            |_, _, _| async {
                Err::<Vec<ExtractedRow>, _>(AppError::Internal("claude CLI not found".into()))
            },
        )
        .await;
        assert!(outcome.is_err());
        let (status, error) = run_row(&db)?;
        assert_eq!(status, "failed");
        assert!(error.is_some_and(|e| e.contains("claude CLI not found")));
        let last = events
            .last()
            .ok_or_else(|| AppError::Internal("no event".into()))?;
        assert_eq!(last.status, "failed");
        assert_eq!(last.documents_failed, 2);
        assert!(last.error.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_partial_failure_completes_and_counts_the_failed_documents() -> Result<(), AppError> {
        let (db, schema) = seeded_run(&["a", "b"])?;
        let mut events: Vec<KbExtractionProgress> = Vec::new();
        run_extraction_with(
            &db,
            "kb",
            "run",
            &schema,
            &mut |p| events.push(p.clone()),
            |_, title, _| async move {
                if title == "a" {
                    Ok(one_row())
                } else {
                    Err(AppError::Internal("rate limited".into()))
                }
            },
        )
        .await?;
        let (status, error) = run_row(&db)?;
        assert_eq!(status, "completed");
        assert_eq!(error, None);
        let last = events
            .last()
            .ok_or_else(|| AppError::Internal("no event".into()))?;
        assert_eq!(last.status, "completed");
        assert_eq!((last.documents_failed, last.entities_found), (1, 1));
        Ok(())
    }

    #[tokio::test]
    async fn an_aborted_run_emits_a_terminal_failed_event() -> Result<(), AppError> {
        let (db, schema) = seeded_run(&["a"])?;
        // A storage failure mid-loop aborts the run (the `?` on store_entities).
        db.get()?.execute_batch("DROP TABLE kb_entities;")?;
        let mut events: Vec<KbExtractionProgress> = Vec::new();
        let outcome = run_extraction_with(
            &db,
            "kb",
            "run",
            &schema,
            &mut |p| events.push(p.clone()),
            |_, _, _| async { Ok(one_row()) },
        )
        .await;
        assert!(outcome.is_err());
        let last = events
            .last()
            .ok_or_else(|| AppError::Internal("no event".into()))?;
        assert_eq!(last.status, "failed");
        assert!(last.error.is_some());
        assert_eq!(run_row(&db)?.0, "failed");
        Ok(())
    }

    #[test]
    fn both_passes_run_on_the_extract_route() {
        let route = EXTRACTION_CLASS.route();
        assert_eq!(EXTRACTION_CLASS, CallClass::Extract);
        let args = build_args(route).args;
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--model" && w[1] == route.model));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--effort" && w[1] == route.effort));
        assert_eq!(args.iter().filter(|a| *a == "--effort").count(), 1);
    }
}
