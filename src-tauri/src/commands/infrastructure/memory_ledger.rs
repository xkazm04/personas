//! Project Memory Ledger — graph-shaped project working memory
//! (docs/plans/skill-memory-unification.md P0).
//!
//! Dispatched Fleet sessions have no DB access, so they write append-only
//! JSONL to `<repo>/.personas/memory-outbox.jsonl`; this module is the only
//! door into `memory_nodes`/`memory_edges` and validates everything it lets
//! through (the kpi-sim result-file doctrine, generalized):
//!
//! - `dev_tools_memory_ingest`   — parse + dedupe the outbox into the ledger,
//!   delete the file on success. Wired to session-exit on the frontend and
//!   safe to call any time (missing outbox = zero-work success).
//! - `dev_tools_memory_list`     — fresh-first active nodes (optionally
//!   context-filtered) for MEMORY BLOCK composition + future UI.
//! - `dev_tools_memory_coverage` — how many of the project's dev_contexts
//!   have fresh (≤30d) memory — the coverage instrument.
//!
//! Dedupe is content-hash based: re-ingesting an identical note refreshes its
//! `updated_at` (keeps coverage honest) instead of duplicating it.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::State;

use crate::db::repos::dev_tools as repo;
use crate::error::AppError;
use crate::ipc_auth::require_auth_sync;
use crate::AppState;

/// Coverage freshness window (operator decision 2026-07-26).
const FRESH_DAYS: i64 = 30;
/// Outbox sanity caps — anything bigger is a malformed producer, not memory.
const MAX_OUTBOX_BYTES: u64 = 524_288;
const MAX_OUTBOX_LINES: usize = 200;
const MAX_TITLE_CHARS: usize = 200;
const MAX_BODY_CHARS: usize = 4_000;
const NODE_KINDS: [&str; 5] = ["fact", "progress", "decision", "gotcha", "map"];
const EDGE_RELS: [&str; 5] = ["relates", "supersedes", "blocks", "covers", "derived_from"];
/// Findings-door caps (scan-sweep lines): a sweep emits well under this; more
/// is a runaway producer, not a scan.
const MAX_FINDING_LINES: usize = 30;
const MAX_EVIDENCE_CHARS: usize = 600;
/// List cap — the MEMORY BLOCK carries at most 8; UI readers stay bounded too.
const MAX_LIST: i64 = 50;

// ── outbox line shape (lenient: unknown fields ignored, bad lines counted) ──

#[derive(Debug, Deserialize)]
struct OutboxLine {
    #[serde(rename = "type")]
    line_type: String,
    // node fields
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    /// Context by dev_contexts NAME (what skills see in context-map.json).
    #[serde(default)]
    context: Option<String>,
    /// Writing skill's name — attribution for per-skill context coverage.
    #[serde(default)]
    skill: Option<String>,
    // edge fields
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    rel: Option<String>,
    // finding / escalation fields (scan-sweep — the backlog door)
    #[serde(default)]
    lens: Option<String>,
    #[serde(default)]
    evidence: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    effort: Option<i64>,
    #[serde(default)]
    impact: Option<i64>,
    #[serde(default)]
    risk: Option<i64>,
    // scan-finding/1 (Seam A2): the same fields the HTTP door takes, snake_case.
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    impact_why: Option<String>,
    #[serde(default)]
    confidence: Option<String>,
    #[serde(default)]
    score: Option<f64>,
    #[serde(default)]
    score_parts: Option<serde_json::Value>,
    #[serde(default)]
    band: Option<String>,
    #[serde(default)]
    mvp: Option<bool>,
    #[serde(default)]
    mvp_rule: Option<String>,
    #[serde(default)]
    mvp_why: Option<String>,
    #[serde(default)]
    predicted_verdict: Option<String>,
    #[serde(default)]
    predicted_why: Option<String>,
    #[serde(default)]
    predicted_by: Option<String>,
    #[serde(default)]
    proof: Option<serde_json::Value>,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    lane: Option<String>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    gate: Option<String>,
    #[serde(default)]
    disposition: Option<String>,
    #[serde(default)]
    sweep_run_id: Option<String>,
}

impl OutboxLine {
    fn raw_finding(&self) -> super::scan_contract::RawFinding<'_> {
        super::scan_contract::RawFinding {
            lens: self.lens.as_deref(),
            impact_why: self.impact_why.as_deref(),
            confidence: self.confidence.as_deref(),
            score: self.score,
            score_parts: self.score_parts.as_ref(),
            band: self.band.as_deref(),
            mvp: self.mvp,
            mvp_rule: self.mvp_rule.as_deref(),
            mvp_why: self.mvp_why.as_deref(),
            predicted_verdict: self.predicted_verdict.as_deref(),
            predicted_why: self.predicted_why.as_deref(),
            predicted_by: self.predicted_by.as_deref(),
            proof: self.proof.as_ref(),
            size: self.size.as_deref(),
            lane: self.lane.as_deref(),
            result: self.result.as_deref(),
            method: self.method.as_deref(),
            gate: self.gate.as_deref(),
            disposition: self.disposition.as_deref(),
            sweep_run_id: self.sweep_run_id.as_deref(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryIngestResult {
    pub nodes_inserted: i32,
    pub nodes_refreshed: i32,
    pub edges_inserted: i32,
    pub skipped: i32,
    /// False when no outbox file existed (nothing to do).
    pub outbox_found: bool,
    /// `map`-kind nodes seen this pass (inserted or refreshed) — the signal a
    /// skill observed structure drift; the frontend reacts with a delta
    /// context scan (P2 reconciler).
    pub map_nodes: i32,
    /// Scan findings routed into `dev_ideas` (origin `scan_sweep`).
    pub findings_created: i32,
    /// Findings absorbed by the dedup guard (already known in any status).
    pub findings_deduped: i32,
    /// Findings dropped by backpressure (pending backlog at cap) or line caps,
    /// or whose scan-finding/1 fields failed validation.
    pub findings_skipped: i32,
    /// `disposition: carry` findings: owed to the sweep's next round, so
    /// deliberately NOT filed as a pending decision.
    pub findings_carried: i32,
    /// NEWLY created deep-scan escalations — the frontend auto-dispatches a
    /// focused `/scan-<lens> <context>` per entry (bounded). Duplicates are
    /// never re-listed: the escalation finding's dedup key acts as the
    /// cooldown until the operator resolves or archives it.
    pub escalations: Vec<IngestEscalation>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestEscalation {
    /// Lens key (sanitized) — dispatch as `/scan-<lens>`.
    pub lens: String,
    /// Context NAME as the outbox spelled it (None = whole repo).
    pub context: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryNodeRow {
    pub id: String,
    pub project_id: String,
    pub context_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub body: Option<String>,
    pub source: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCoverage {
    /// Total dev_contexts for the project.
    pub contexts: i32,
    /// Contexts with ≥1 active node fresh within the window.
    pub covered: i32,
    pub window_days: i32,
    /// Active nodes not anchored to any context (excluded from coverage math).
    pub unanchored: i32,
    /// Fresh node count for every context that has one (same window);
    /// `covered` is this list's length.
    pub per_context: Vec<ContextFreshCount>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextFreshCount {
    pub context_id: String,
    pub fresh_nodes: i32,
}

fn outbox_path(root: &str) -> PathBuf {
    PathBuf::from(root)
        .join(".personas")
        .join("memory-outbox.jsonl")
}

/// Skill-name sanitizer for attribution sources — mirrors valid skill dir
/// names (lowercase alnum / '-' / '_'), capped.
fn sanitize_skill_name(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .map(|c| c.to_ascii_lowercase())
        .take(60)
        .collect()
}

fn content_hash(kind: &str, title: &str, body: &str, context_id: &str) -> String {
    let mut h = Sha256::new();
    h.update(kind.as_bytes());
    h.update([0]);
    h.update(title.as_bytes());
    h.update([0]);
    h.update(body.as_bytes());
    h.update([0]);
    h.update(context_id.as_bytes());
    format!("{:x}", h.finalize())
}

/// Ingest the project's memory outbox. Missing file → success with
/// `outbox_found: false`. The file is deleted only after a clean pass.
#[tauri::command]
pub fn dev_tools_memory_ingest(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<MemoryIngestResult, AppError> {
    require_auth_sync(&state)?;
    ingest_outbox(&state.db, &project_id)
}

/// The ingest itself, reachable without a Tauri `State` so it can be tested.
pub(crate) fn ingest_outbox(
    db: &crate::db::DbPool,
    project_id: &str,
) -> Result<MemoryIngestResult, AppError> {
    let project_id = project_id.to_string();
    let project = repo::get_project_by_id(db, &project_id)?;
    let path = outbox_path(&project.root_path);

    let mut out = MemoryIngestResult {
        nodes_inserted: 0,
        nodes_refreshed: 0,
        edges_inserted: 0,
        skipped: 0,
        outbox_found: false,
        map_nodes: 0,
        findings_created: 0,
        findings_deduped: 0,
        findings_skipped: 0,
        findings_carried: 0,
        escalations: Vec::new(),
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return Ok(out);
    };
    out.outbox_found = true;
    if meta.len() > MAX_OUTBOX_BYTES {
        // Refuse oversized outboxes wholesale — and remove them so a runaway
        // producer can't wedge every future ingest.
        let _ = std::fs::remove_file(&path);
        return Err(AppError::Validation(format!(
            "memory outbox exceeds {MAX_OUTBOX_BYTES} bytes — discarded"
        )));
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| AppError::Internal(format!("read outbox failed: {e}")))?;

    let conn = db.get().map_err(|e| AppError::Internal(e.to_string()))?;

    // Context NAME → id map (case-insensitive) for anchoring.
    let mut ctx_by_name = std::collections::HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, name FROM dev_contexts WHERE project_id = ?1")
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let rows = stmt
            .query_map([&project_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| AppError::Internal(e.to_string()))?;
        for row in rows.flatten() {
            ctx_by_name.insert(row.1.to_lowercase(), row.0);
        }
    }

    // Outbox-local id → real node id (nodes minted this pass), so edges in the
    // same outbox can reference their own nodes.
    let mut local_ids: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    // Findings backpressure — mirror the idea scanner's saturation gate: never
    // pour findings into a pending queue nobody is draining. Counted once and
    // tracked across this pass's own inserts.
    let mut pending_ideas: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM dev_ideas WHERE project_id = ?1 AND status = 'pending'",
            [&project_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut finding_lines = 0usize;

    for line in text.lines().take(MAX_OUTBOX_LINES) {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<OutboxLine>(t) else {
            out.skipped += 1;
            continue;
        };
        match parsed.line_type.as_str() {
            "node" => {
                let Some(title) = parsed
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    out.skipped += 1;
                    continue;
                };
                let title: String = title.chars().take(MAX_TITLE_CHARS).collect();
                let kind = parsed
                    .kind
                    .as_deref()
                    .filter(|k| NODE_KINDS.contains(k))
                    .unwrap_or("fact");
                let body: Option<String> = parsed
                    .body
                    .as_deref()
                    .map(|b| b.chars().take(MAX_BODY_CHARS).collect());
                let context_id = parsed
                    .context
                    .as_deref()
                    .and_then(|n| ctx_by_name.get(&n.trim().to_lowercase()))
                    .cloned();
                let hash = content_hash(
                    kind,
                    &title,
                    body.as_deref().unwrap_or(""),
                    context_id.as_deref().unwrap_or(""),
                );
                // Identical active note → freshness touch, not a duplicate.
                let existing: Option<String> = conn
                    .query_row(
                        "SELECT id FROM memory_nodes
                         WHERE project_id = ?1 AND content_hash = ?2 AND status = 'active'",
                        rusqlite::params![project_id, hash],
                        |r| r.get(0),
                    )
                    .ok();
                if let Some(existing_id) = existing {
                    conn.execute(
                        "UPDATE memory_nodes SET updated_at = datetime('now') WHERE id = ?1",
                        [&existing_id],
                    )
                    .map_err(|e| AppError::Internal(e.to_string()))?;
                    if let Some(local) = parsed.id {
                        local_ids.insert(local, existing_id);
                    }
                    out.nodes_refreshed += 1;
                    if kind == "map" {
                        out.map_nodes += 1;
                    }
                    continue;
                }
                let node_id = uuid::Uuid::new_v4().to_string();
                // Attribution: `skill:<name>` when the writer names itself
                // (drives per-skill context coverage); bare `skill:outbox`
                // for anonymous writers.
                let source = parsed
                    .skill
                    .as_deref()
                    .map(sanitize_skill_name)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("skill:{s}"))
                    .unwrap_or_else(|| "skill:outbox".to_string());
                conn.execute(
                    "INSERT INTO memory_nodes (id, project_id, context_id, kind, title, body, source, content_hash)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![
                        node_id,
                        project_id,
                        context_id,
                        kind,
                        title,
                        body,
                        source,
                        hash
                    ],
                )
                .map_err(|e| AppError::Internal(e.to_string()))?;
                if let Some(local) = parsed.id {
                    local_ids.insert(local, node_id);
                }
                out.nodes_inserted += 1;
                if kind == "map" {
                    out.map_nodes += 1;
                }
            }
            "edge" => {
                let (Some(from), Some(to)) = (parsed.from.as_deref(), parsed.to.as_deref()) else {
                    out.skipped += 1;
                    continue;
                };
                let rel = parsed
                    .rel
                    .as_deref()
                    .filter(|r| EDGE_RELS.contains(r))
                    .unwrap_or("relates");
                // Resolve outbox-local ids first, then accept real node ids —
                // both endpoints must exist in THIS project's ledger.
                let resolve = |raw: &str| -> Option<String> {
                    let id = local_ids
                        .get(raw)
                        .cloned()
                        .unwrap_or_else(|| raw.to_string());
                    conn.query_row(
                        "SELECT id FROM memory_nodes WHERE id = ?1 AND project_id = ?2",
                        rusqlite::params![id, project_id],
                        |r| r.get(0),
                    )
                    .ok()
                };
                let (Some(f), Some(t2)) = (resolve(from), resolve(to)) else {
                    out.skipped += 1;
                    continue;
                };
                let n = conn
                    .execute(
                        "INSERT OR IGNORE INTO memory_edges (from_id, to_id, rel) VALUES (?1, ?2, ?3)",
                        rusqlite::params![f, t2, rel],
                    )
                    .map_err(|e| AppError::Internal(e.to_string()))?;
                out.edges_inserted += n as i32;
            }
            // Scan-sweep findings — routed into `dev_ideas` through the same
            // guarded door every generated idea uses (origin `scan_sweep`,
            // dedup honors rejected/archived, backlog-cap backpressure).
            "finding" => {
                let Some(title) = parsed
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    out.skipped += 1;
                    continue;
                };
                let lens = parsed
                    .lens
                    .as_deref()
                    .map(sanitize_skill_name)
                    .filter(|s| !s.is_empty());
                let Some(lens) = lens else {
                    out.skipped += 1;
                    continue;
                };
                // A `carry` is approved and owed to the sweep's next round on
                // this context: the contract forbids presenting it for a
                // decision, so it is counted and never filed `pending`.
                if super::scan_contract::is_carry(parsed.disposition.as_deref()) {
                    out.findings_carried += 1;
                    continue;
                }
                // The outbox is lenient (bad lines are counted, not fatal): a
                // finding whose contract fields fail validation is skipped.
                let Ok(finding) = super::scan_contract::finding_fields(&parsed.raw_finding())
                else {
                    out.findings_skipped += 1;
                    continue;
                };
                finding_lines += 1;
                if finding_lines > MAX_FINDING_LINES
                    || pending_ideas >= crate::engine::dispatch::IDEA_BACKLOG_CAP
                {
                    out.findings_skipped += 1;
                    continue;
                }
                let title: String = title.chars().take(MAX_TITLE_CHARS).collect();
                let body: Option<String> = parsed
                    .body
                    .as_deref()
                    .map(|b| b.chars().take(MAX_BODY_CHARS).collect());
                // Stored as a JSON object so the triage card's evidence
                // popover renders it (the column contract is a JSON blob).
                let evidence: Option<String> = parsed
                    .evidence
                    .as_deref()
                    .map(|e| e.chars().take(MAX_EVIDENCE_CHARS).collect::<String>())
                    .map(|e| serde_json::json!({ "evidence": e }).to_string());
                let context_id = parsed
                    .context
                    .as_deref()
                    .and_then(|n| ctx_by_name.get(&n.trim().to_lowercase()))
                    .cloned();
                let score = |v: Option<i64>| v.map(|n| n.clamp(1, 10) as i32);
                let dedup = repo::scan_dedup_key(&lens, context_id.as_deref(), &title);
                match repo::create_finding(
                    db,
                    &project_id,
                    "scan_sweep",
                    &title,
                    body.as_deref(),
                    super::scan_contract::row_category(parsed.category.as_deref()),
                    context_id.as_deref(),
                    None,
                    evidence.as_deref(),
                    &dedup,
                    score(parsed.effort),
                    score(parsed.impact),
                    score(parsed.risk),
                )? {
                    Some(idea) => {
                        out.findings_created += 1;
                        pending_ideas += 1;
                        super::scan_contract::record_finding(db, &idea.id, &finding)?;
                    }
                    None => {
                        out.findings_deduped += 1;
                        // A re-sweep re-scores: the row the guard matched takes
                        // this pass's contract fields (absent ones keep theirs).
                        if let Some(existing) =
                            repo::find_idea_by_dedup_key(db, &project_id, &dedup)?
                        {
                            super::scan_contract::record_finding(db, &existing.id, &finding)?;
                        }
                    }
                }
            }
            // Deep-scan escalation: creates a visible backlog finding AND
            // signals the frontend to auto-dispatch `/scan-<lens> <context>`.
            // Only a NEWLY created finding is returned as an escalation — the
            // dedup key is the cooldown, so a re-escalated lens×context stays
            // silent until the operator resolves or archives the finding.
            "escalation" => {
                let lens = parsed
                    .lens
                    .as_deref()
                    .map(sanitize_skill_name)
                    .filter(|s| !s.is_empty());
                let Some(lens) = lens else {
                    out.skipped += 1;
                    continue;
                };
                if pending_ideas >= crate::engine::dispatch::IDEA_BACKLOG_CAP {
                    out.findings_skipped += 1;
                    continue;
                }
                let context_name = parsed
                    .context
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(MAX_TITLE_CHARS).collect::<String>());
                let context_id = context_name
                    .as_deref()
                    .and_then(|n| ctx_by_name.get(&n.to_lowercase()))
                    .cloned();
                let scope = context_id
                    .clone()
                    .or_else(|| context_name.as_ref().map(|n| n.to_lowercase()))
                    .unwrap_or_else(|| "all".to_string());
                let title = format!(
                    "Deep scan recommended: {lens} on {}",
                    context_name.as_deref().unwrap_or("the whole repo")
                );
                let reason: Option<String> = parsed
                    .reason
                    .as_deref()
                    .map(|r| r.chars().take(MAX_EVIDENCE_CHARS).collect());
                let dedup = format!("scan:escalation:{lens}:{scope}");
                if repo::create_finding(
                    db,
                    &project_id,
                    "scan_sweep",
                    &title,
                    reason.as_deref(),
                    None,
                    context_id.as_deref(),
                    None,
                    None,
                    &dedup,
                    None,
                    None,
                    None,
                )?
                .is_some()
                {
                    pending_ideas += 1;
                    out.escalations.push(IngestEscalation {
                        lens,
                        context: context_name,
                    });
                } else {
                    out.findings_deduped += 1;
                }
            }
            _ => out.skipped += 1,
        }
    }

    let _ = std::fs::remove_file(&path);
    Ok(out)
}

/// Fresh-first active nodes; `context_id` narrows to one context. Backs the
/// MEMORY BLOCK (cap 8 there) and any future ledger UI (cap 50 here).
#[tauri::command]
pub fn dev_tools_memory_list(
    state: State<'_, Arc<AppState>>,
    project_id: String,
    context_id: Option<String>,
    limit: Option<i64>,
) -> Result<Vec<MemoryNodeRow>, AppError> {
    require_auth_sync(&state)?;
    let conn = state
        .db
        .get()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let limit = limit.unwrap_or(MAX_LIST).clamp(1, MAX_LIST);
    let mut sql = String::from(
        "SELECT id, project_id, context_id, kind, title, body, source, updated_at
         FROM memory_nodes WHERE project_id = ?1 AND status = 'active'",
    );
    if context_id.is_some() {
        sql.push_str(" AND context_id = ?2");
    }
    sql.push_str(" ORDER BY updated_at DESC LIMIT ");
    sql.push_str(&limit.to_string());

    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<MemoryNodeRow> {
        Ok(MemoryNodeRow {
            id: r.get(0)?,
            project_id: r.get(1)?,
            context_id: r.get(2)?,
            kind: r.get(3)?,
            title: r.get(4)?,
            body: r.get(5)?,
            source: r.get(6)?,
            updated_at: r.get(7)?,
        })
    };
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let rows: Vec<MemoryNodeRow> = match &context_id {
        Some(cid) => stmt
            .query_map(rusqlite::params![project_id, cid], map_row)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .flatten()
            .collect(),
        None => stmt
            .query_map([&project_id], map_row)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .flatten()
            .collect(),
    };
    Ok(rows)
}

// ── Obsidian projection (P3 — optional, reuses the Brain plugin's vault) ────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryVaultProjectResult {
    /// False = no Obsidian vault configured (Brain plugin) — nothing happened.
    pub vault_configured: bool,
    pub written: i32,
    /// Stale projection files removed (their node is no longer active).
    pub removed: i32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryVaultImportResult {
    pub vault_configured: bool,
    /// Hand-authored notes turned into new ledger nodes (file gets stamped).
    pub imported: i32,
    /// Projected notes whose vault edits flowed back into their node.
    pub updated: i32,
}

/// Vault root from the Obsidian Brain plugin's config — the memory ledger
/// deliberately has NO vault setting of its own (§2.3: optional component;
/// users who configured the Brain plugin get projection, others lose nothing).
fn vault_root(state: &AppState) -> Option<PathBuf> {
    let json = crate::db::repos::core::settings::get(
        &state.db,
        crate::db::settings_keys::OBSIDIAN_BRAIN_CONFIG,
    )
    .ok()??;
    let cfg: crate::db::models::ObsidianVaultConfig = serde_json::from_str(&json).ok()?;
    let p = cfg.vault_path.trim();
    if p.is_empty() {
        return None;
    }
    let root = PathBuf::from(p);
    root.is_dir().then_some(root)
}

/// Per-project projection subtree (operator decision: per project).
fn vault_project_dir(root: &Path, project_name: &str) -> PathBuf {
    root.join("personas").join(slug(project_name))
}

/// Filesystem-safe slug: alnum kept, runs of everything else collapse to '-'.
fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    trimmed.chars().take(60).collect::<String>()
}

/// Frontmatter `key:` value of a note (mirror of skill_files' scanner).
fn note_frontmatter(content: &str, key: &str) -> Option<String> {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return None;
    }
    let prefix = format!("{key}:");
    for line in lines {
        let t = line.trim();
        if t == "---" {
            break;
        }
        if let Some(rest) = t.strip_prefix(&prefix) {
            return Some(rest.trim().trim_matches(['"', '\'']).trim().to_string());
        }
    }
    None
}

/// Note body: content after the closing frontmatter delimiter, with the
/// projection-owned trailing "## Links" section stripped (it round-trips from
/// edges, not from text).
fn note_body(content: &str) -> String {
    let after = if content.trim_start().starts_with("---") {
        let mut seen = 0usize;
        let mut idx = 0usize;
        for (i, line) in content.lines().enumerate() {
            if line.trim() == "---" {
                seen += 1;
                if seen == 2 {
                    idx = i + 1;
                    break;
                }
            }
        }
        content.lines().skip(idx).collect::<Vec<_>>().join("\n")
    } else {
        content.to_string()
    };
    match after.find("\n## Links") {
        Some(pos) => after[..pos].trim().to_string(),
        None => after.trim().to_string(),
    }
}

/// Project the ledger into the vault: one note per active node
/// (`<vault>/personas/<project>/<title-slug>--<id8>.md`, frontmatter carries
/// identity), one wikilink per edge. Idempotent full rewrite of the subtree;
/// projection files whose node is gone are removed (hand-authored notes —
/// no `personas_id` — are never touched).
#[tauri::command]
pub fn dev_tools_memory_project_vault(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<MemoryVaultProjectResult, AppError> {
    require_auth_sync(&state)?;
    let Some(root) = vault_root(&state) else {
        return Ok(MemoryVaultProjectResult {
            vault_configured: false,
            written: 0,
            removed: 0,
        });
    };
    let project = repo::get_project_by_id(&state.db, &project_id)?;
    let dir = vault_project_dir(&root, &project.name);
    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::Internal(format!("create vault dir failed: {e}")))?;

    let conn = state
        .db
        .get()
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Context id → name for readable frontmatter.
    let mut ctx_name = std::collections::HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, name FROM dev_contexts WHERE project_id = ?1")
            .map_err(|e| AppError::Internal(e.to_string()))?;
        for row in stmt
            .query_map([&project_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| AppError::Internal(e.to_string()))?
            .flatten()
        {
            ctx_name.insert(row.0, row.1);
        }
    }

    struct N {
        id: String,
        context_id: Option<String>,
        kind: String,
        title: String,
        body: Option<String>,
        updated_at: String,
    }
    let nodes: Vec<N> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, context_id, kind, title, body, updated_at FROM memory_nodes
                 WHERE project_id = ?1 AND status = 'active'
                 ORDER BY updated_at DESC LIMIT 500",
            )
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let rows = stmt
            .query_map([&project_id], |r| {
                Ok(N {
                    id: r.get(0)?,
                    context_id: r.get(1)?,
                    kind: r.get(2)?,
                    title: r.get(3)?,
                    body: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            })
            .map_err(|e| AppError::Internal(e.to_string()))?;
        rows.flatten().collect()
    };

    // Edges grouped by from-node; wikilinks target the other note's file stem.
    let stem_of = |n: &N| format!("{}--{}", slug(&n.title), &n.id[..n.id.len().min(8)]);
    let stems: std::collections::HashMap<String, String> =
        nodes.iter().map(|n| (n.id.clone(), stem_of(n))).collect();
    let mut links: std::collections::HashMap<String, Vec<(String, String)>> =
        std::collections::HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT e.from_id, e.to_id, e.rel FROM memory_edges e
                 JOIN memory_nodes f ON f.id = e.from_id WHERE f.project_id = ?1",
            )
            .map_err(|e| AppError::Internal(e.to_string()))?;
        for row in stmt
            .query_map([&project_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| AppError::Internal(e.to_string()))?
            .flatten()
        {
            links.entry(row.0).or_default().push((row.2, row.1));
        }
    }

    let mut out = MemoryVaultProjectResult {
        vault_configured: true,
        written: 0,
        removed: 0,
    };
    let active_ids: std::collections::HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();

    for n in &nodes {
        let mut md = String::new();
        md.push_str("---\n");
        md.push_str(&format!("personas_id: {}\n", n.id));
        md.push_str(&format!("kind: {}\n", n.kind));
        md.push_str(&format!("title: \"{}\"\n", n.title.replace('"', "'")));
        if let Some(cn) = n.context_id.as_ref().and_then(|c| ctx_name.get(c)) {
            md.push_str(&format!("context: \"{}\"\n", cn.replace('"', "'")));
        }
        md.push_str(&format!("updated: {}\n", n.updated_at));
        md.push_str("---\n\n");
        if let Some(b) = &n.body {
            md.push_str(b);
            md.push('\n');
        }
        if let Some(ls) = links.get(&n.id) {
            let lines: Vec<String> = ls
                .iter()
                .filter_map(|(rel, to)| stems.get(to).map(|s| format!("- {rel} [[{s}]]")))
                .collect();
            if !lines.is_empty() {
                md.push_str("\n## Links\n");
                md.push_str(&lines.join("\n"));
                md.push('\n');
            }
        }
        std::fs::write(dir.join(format!("{}.md", stem_of(n))), md)
            .map_err(|e| AppError::Internal(format!("write vault note failed: {e}")))?;
        out.written += 1;
    }

    // Remove projections of no-longer-active nodes; never touch hand-authored
    // notes (no personas_id frontmatter).
    if let Ok(read) = std::fs::read_dir(&dir) {
        for entry in read.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(pid) = note_frontmatter(&content, "personas_id") {
                if !active_ids.contains(pid.as_str()) {
                    let _ = std::fs::remove_file(&path);
                    out.removed += 1;
                }
            }
        }
    }
    Ok(out)
}

/// Explicit vault → ledger import (a scan, not a watcher — §3.5): projected
/// notes edited in Obsidian update their node; hand-authored notes in the
/// project subtree become new nodes and the file is stamped with its
/// `personas_id` so the next import is idempotent.
#[tauri::command]
pub fn dev_tools_memory_import_vault(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<MemoryVaultImportResult, AppError> {
    require_auth_sync(&state)?;
    let Some(root) = vault_root(&state) else {
        return Ok(MemoryVaultImportResult {
            vault_configured: false,
            imported: 0,
            updated: 0,
        });
    };
    let project = repo::get_project_by_id(&state.db, &project_id)?;
    let dir = vault_project_dir(&root, &project.name);
    let mut out = MemoryVaultImportResult {
        vault_configured: true,
        imported: 0,
        updated: 0,
    };
    let Ok(read) = std::fs::read_dir(&dir) else {
        return Ok(out); // no subtree yet — nothing to import
    };

    let conn = state
        .db
        .get()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let mut ctx_by_name = std::collections::HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, name FROM dev_contexts WHERE project_id = ?1")
            .map_err(|e| AppError::Internal(e.to_string()))?;
        for row in stmt
            .query_map([&project_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| AppError::Internal(e.to_string()))?
            .flatten()
        {
            ctx_by_name.insert(row.1.to_lowercase(), row.0);
        }
    }

    for entry in read.flatten().take(200) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let body = note_body(&content);
        let body_capped: String = body.chars().take(MAX_BODY_CHARS).collect();

        if let Some(pid) = note_frontmatter(&content, "personas_id") {
            // Projected note — flow vault edits back into the node.
            let title = note_frontmatter(&content, "title").unwrap_or_default();
            let title: String = title.chars().take(MAX_TITLE_CHARS).collect();
            if title.is_empty() {
                continue;
            }
            let changed = conn
                .execute(
                    "UPDATE memory_nodes SET title = ?1, body = ?2, updated_at = datetime('now')
                     WHERE id = ?3 AND project_id = ?4 AND status = 'active'
                       AND (title != ?1 OR COALESCE(body, '') != ?2)",
                    rusqlite::params![title, body_capped, pid, project_id],
                )
                .map_err(|e| AppError::Internal(e.to_string()))?;
            out.updated += changed as i32;
        } else {
            // Hand-authored note — new node, then stamp the file.
            let title = note_frontmatter(&content, "title")
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| {
                    path.file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default()
                });
            let title: String = title.chars().take(MAX_TITLE_CHARS).collect();
            if title.is_empty() {
                continue;
            }
            let kind = note_frontmatter(&content, "kind")
                .filter(|k| NODE_KINDS.contains(&k.as_str()))
                .unwrap_or_else(|| "fact".to_string());
            let context_id = note_frontmatter(&content, "context")
                .and_then(|n| ctx_by_name.get(&n.to_lowercase()).cloned());
            let hash = content_hash(
                &kind,
                &title,
                &body_capped,
                context_id.as_deref().unwrap_or(""),
            );
            let node_id = uuid::Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO memory_nodes (id, project_id, context_id, kind, title, body, source, content_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'import:obsidian', ?7)",
                rusqlite::params![node_id, project_id, context_id, kind, title, body_capped, hash],
            )
            .map_err(|e| AppError::Internal(e.to_string()))?;
            // Stamp so the next import updates instead of re-importing.
            let stamped = if content.trim_start().starts_with("---") {
                content.replacen("---", &format!("---\npersonas_id: {node_id}"), 1)
            } else {
                format!(
                    "---\npersonas_id: {node_id}\ntitle: \"{}\"\n---\n\n{content}",
                    title.replace('"', "'")
                )
            };
            let _ = std::fs::write(&path, stamped);
            out.imported += 1;
        }
    }
    Ok(out)
}

// ── Per-skill context coverage (Skills Management UI) ───────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillCoverageRow {
    /// Skill name (from `skill:<name>` attribution).
    pub skill: String,
    /// Distinct contexts with ≥1 fresh (≤30d) node from THIS skill.
    pub covered_contexts: i32,
    /// Fresh nodes total from this skill (anchored or not).
    pub fresh_nodes: i32,
    pub latest_at: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillContextRow {
    pub context_id: String,
    pub name: String,
    /// Fresh (≤30d) active nodes from the skill in this context.
    pub fresh_nodes: i32,
    pub latest_at: Option<String>,
}

/// Per-skill coverage rollup for a project — one row per attributed skill
/// (`skill:<name>`, anonymous `skill:outbox` excluded), 30d window. The UI's
/// coverage %, together with `dev_tools_memory_coverage().contexts` as the
/// denominator.
#[tauri::command]
pub fn dev_tools_memory_skill_coverage(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<Vec<SkillCoverageRow>, AppError> {
    require_auth_sync(&state)?;
    let conn = state
        .db
        .get()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let mut stmt = conn
        .prepare(
            "SELECT SUBSTR(source, 7) AS skill,
                    COUNT(DISTINCT CASE WHEN context_id IS NOT NULL THEN context_id END),
                    COUNT(*),
                    MAX(updated_at)
             FROM memory_nodes
             WHERE project_id = ?1 AND status = 'active'
               AND source LIKE 'skill:%' AND source != 'skill:outbox'
               AND datetime(updated_at) >= datetime('now', ?2)
             GROUP BY source ORDER BY skill",
        )
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let rows = stmt
        .query_map(
            rusqlite::params![project_id, format!("-{FRESH_DAYS} days")],
            |r| {
                Ok(SkillCoverageRow {
                    skill: r.get(0)?,
                    covered_contexts: r.get(1)?,
                    fresh_nodes: r.get(2)?,
                    latest_at: r.get(3)?,
                })
            },
        )
        .map_err(|e| AppError::Internal(e.to_string()))?
        .flatten()
        .collect();
    Ok(rows)
}

/// Per-context progress for ONE skill (the context-detail modal): every
/// dev_context with the skill's fresh node count — 0-count contexts included
/// so the modal shows the uncovered remainder honestly.
#[tauri::command]
pub fn dev_tools_memory_skill_contexts(
    state: State<'_, Arc<AppState>>,
    project_id: String,
    skill: String,
) -> Result<Vec<SkillContextRow>, AppError> {
    require_auth_sync(&state)?;
    let conn = state
        .db
        .get()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let source = format!("skill:{}", sanitize_skill_name(&skill));
    let mut stmt = conn
        .prepare(
            "SELECT c.id, c.name,
                    COUNT(n.id),
                    MAX(n.updated_at)
             FROM dev_contexts c
             LEFT JOIN memory_nodes n
               ON n.context_id = c.id AND n.project_id = c.project_id
              AND n.status = 'active' AND n.source = ?2
              AND datetime(n.updated_at) >= datetime('now', ?3)
             WHERE c.project_id = ?1
             GROUP BY c.id, c.name ORDER BY c.name",
        )
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let rows = stmt
        .query_map(
            rusqlite::params![project_id, source, format!("-{FRESH_DAYS} days")],
            |r| {
                Ok(SkillContextRow {
                    context_id: r.get(0)?,
                    name: r.get(1)?,
                    fresh_nodes: r.get(2)?,
                    latest_at: r.get(3)?,
                })
            },
        )
        .map_err(|e| AppError::Internal(e.to_string()))?
        .flatten()
        .collect();
    Ok(rows)
}

/// One (skill, context) pair with fresh coverage.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillContextPair {
    /// Skill name, from `skill:<name>` attribution.
    pub skill: String,
    pub context_id: String,
}

/// Every (skill, context) pair in a project that carries fresh insight.
///
/// The two neighbours above answer "how much has each skill covered" and "which
/// contexts has ONE skill covered". Neither answers "which contexts are covered,
/// by which skills" in one read, and the Ship layer's `skill-coverage` exit
/// criterion needs exactly that: it intersects these pairs with the milestone's
/// derived footprint, which is a different set of contexts on every milestone.
///
/// Doing it with the per-skill command would mean one IPC round trip per skill
/// on every Ship render — and the skill list is itself a query result, so the
/// count is not even knowable in advance.
///
/// DISTINCT pairs, not counts: the criterion asks whether a context is covered
/// at all, and a context with forty nodes from one skill is no more covered than
/// one with a single node. Counting here would invite a threshold nobody has
/// measured. Same 30-day freshness window as its neighbours — coverage is a
/// claim about what is known NOW, and a two-year-old scan is not that.
#[tauri::command]
pub fn dev_tools_memory_skill_context_pairs(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<Vec<SkillContextPair>, AppError> {
    require_auth_sync(&state)?;
    let conn = state
        .db
        .get()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT SUBSTR(source, 7) AS skill, context_id
             FROM memory_nodes
             WHERE project_id = ?1 AND status = 'active'
               AND context_id IS NOT NULL
               AND source LIKE 'skill:%' AND source != 'skill:outbox'
               AND datetime(updated_at) >= datetime('now', ?2)
             ORDER BY skill, context_id",
        )
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let rows = stmt
        .query_map(
            rusqlite::params![project_id, format!("-{FRESH_DAYS} days")],
            |r| {
                Ok(SkillContextPair {
                    // BY NAME, not by index. The neighbours in this file read
                    // positionally and are baselined for it; a new one does not
                    // get to join them. `SUBSTR(...) AS skill` is what makes the
                    // first one addressable.
                    skill: r.get("skill")?,
                    context_id: r.get("context_id")?,
                })
            },
        )
        .map_err(|e| AppError::Internal(e.to_string()))?
        .flatten()
        .collect();
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_skill_name_keeps_dir_safe_charset() {
        assert_eq!(sanitize_skill_name("Passport-Onboard"), "passport-onboard");
        assert_eq!(sanitize_skill_name("  kpi sim! "), "kpisim");
        assert_eq!(sanitize_skill_name("../../evil"), "evil");
        assert_eq!(sanitize_skill_name(""), "");
    }

    #[test]
    fn note_body_strips_frontmatter_and_links_section() {
        let md = "---\npersonas_id: x\ntitle: \"T\"\n---\n\nBody text here.\n\n## Links\n- relates [[other]]\n";
        assert_eq!(note_body(md), "Body text here.");
        assert_eq!(
            note_body("Plain body, no frontmatter."),
            "Plain body, no frontmatter."
        );
    }

    #[test]
    fn coverage_counts_every_fresh_node_per_context_in_the_window() -> Result<(), AppError> {
        let pool = crate::db::init_test_db()?;
        let conn = pool.get().map_err(|e| AppError::Internal(e.to_string()))?;
        conn.execute(
            "INSERT INTO dev_projects (id, name, root_path, status, created_at, updated_at)
             VALUES ('p1', 'P', '/tmp/p', 'active', datetime('now'), datetime('now'))",
            [],
        )
        .map_err(|e| AppError::Internal(e.to_string()))?;
        // 60 fresh nodes over three contexts (more than the list cap of 50)...
        for i in 0..60 {
            let ctx = ["ctx_a", "ctx_b", "ctx_c"][i % 3];
            conn.execute(
                "INSERT INTO memory_nodes (id, project_id, context_id, title, updated_at)
                 VALUES (?1, 'p1', ?2, 't', datetime('now', ?3))",
                rusqlite::params![format!("n{i}"), ctx, format!("-{} minutes", i)],
            )
            .map_err(|e| AppError::Internal(e.to_string()))?;
        }
        // ...and a fourth context whose only node is 40 days old.
        conn.execute(
            "INSERT INTO memory_nodes (id, project_id, context_id, title, updated_at)
             VALUES ('old', 'p1', 'ctx_old', 't', datetime('now', '-40 days'))",
            [],
        )
        .map_err(|e| AppError::Internal(e.to_string()))?;

        let counts = fresh_nodes_by_context(&conn, "p1")?;
        let got: Vec<(&str, i32)> = counts
            .iter()
            .map(|c| (c.context_id.as_str(), c.fresh_nodes))
            .collect();
        assert_eq!(got, vec![("ctx_a", 20), ("ctx_b", 20), ("ctx_c", 20)]);
        Ok(())
    }

    #[test]
    fn slug_collapses_and_caps() {
        assert_eq!(slug("Hello, World!"), "hello-world");
        assert_eq!(slug("  --x--  "), "x");
    }

    #[test]
    fn outbox_finding_and_escalation_lines_parse_leniently() {
        let f: OutboxLine = serde_json::from_str(
            r#"{"type":"finding","skill":"scan-sweep","lens":"security-auditor","context":"Vault","title":"T","body":"B","evidence":"a.rs:1 proof","effort":3,"impact":11,"risk":0,"unknown_field":true}"#,
        )
        .expect("finding line parses (unknown fields ignored)");
        assert_eq!(f.line_type, "finding");
        assert_eq!(f.lens.as_deref(), Some("security-auditor"));
        assert_eq!(f.evidence.as_deref(), Some("a.rs:1 proof"));
        assert_eq!(
            f.impact,
            Some(11),
            "raw value kept; ingest clamps to 1..=10"
        );

        let e: OutboxLine = serde_json::from_str(
            r#"{"type":"escalation","lens":"security-auditor","context":"Vault","reason":"3 auth findings"}"#,
        )
        .expect("escalation line parses");
        assert_eq!(e.line_type, "escalation");
        assert_eq!(e.reason.as_deref(), Some("3 auth findings"));
    }
}

/// Coverage: contexts with ≥1 fresh (≤30d) active node / all contexts.
#[tauri::command]
pub fn dev_tools_memory_coverage(
    state: State<'_, Arc<AppState>>,
    project_id: String,
) -> Result<MemoryCoverage, AppError> {
    require_auth_sync(&state)?;
    let conn = state
        .db
        .get()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let q = |sql: &str| -> Result<i32, AppError> {
        conn.query_row(sql, [&project_id], |r| r.get::<_, i32>(0))
            .map_err(|e| AppError::Internal(e.to_string()))
    };
    let contexts = q("SELECT COUNT(*) FROM dev_contexts WHERE project_id = ?1")?;
    // One grouped read over the window; `covered` is its row count, so the
    // headline and the per-context ranking can never disagree.
    let per_context = fresh_nodes_by_context(&conn, &project_id)?;
    let covered = i32::try_from(per_context.len()).unwrap_or(i32::MAX);
    let unanchored = q("SELECT COUNT(*) FROM memory_nodes
         WHERE project_id = ?1 AND status = 'active' AND context_id IS NULL")?;
    Ok(MemoryCoverage {
        contexts,
        covered,
        window_days: FRESH_DAYS as i32,
        unanchored,
        per_context,
    })
}

/// Fresh (window) active node count per context, one row per context that
/// has any. The Coverage pipeline ranks from this; it used to count the 50
/// newest nodes of `dev_tools_memory_list` client-side, with no window, so
/// every context outside those 50 read 0 and an old-only context read covered.
fn fresh_nodes_by_context(
    conn: &rusqlite::Connection,
    project_id: &str,
) -> Result<Vec<ContextFreshCount>, AppError> {
    let mut stmt = conn
        .prepare(
            "SELECT context_id, COUNT(id) AS fresh_nodes FROM memory_nodes
             WHERE project_id = ?1 AND status = 'active' AND context_id IS NOT NULL
               AND datetime(updated_at) >= datetime('now', ?2)
             GROUP BY context_id ORDER BY context_id",
        )
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let rows = stmt
        .query_map(
            rusqlite::params![project_id, format!("-{FRESH_DAYS} days")],
            |r| {
                Ok(ContextFreshCount {
                    context_id: r.get("context_id")?,
                    fresh_nodes: r.get("fresh_nodes")?,
                })
            },
        )
        .map_err(|e| AppError::Internal(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(rows)
}
