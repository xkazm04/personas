//! Daily proactive-message budget. Tracked per UTC date; crossing midnight UTC
//! resets cleanly without a cron — the next `today()` call sees fresh rows.
//!
//! Two layers (C2 — per-source attention budgets):
//!   - a **global ceiling** ([`GLOBAL_DAILY_CAP`]) over all proactive deliveries
//!     in a day, counted in `companion_proactive_budget(date, count)`;
//!   - a **per-trigger-kind cap** ([`kind_cap`]) counted in
//!     `companion_attention_budget(date, trigger_kind, count)`, so one noisy leg
//!     (e.g. execution reviews) can't crowd out another's cards within the day.
//!
//! A delivery must claim BOTH (atomically, in one transaction) to surface. The
//! single pre-C2 cap of 3 was both too coarse (every kind shared it) and too
//! tight once the kinds multiplied — the global ceiling now sits at 12 with
//! per-kind sub-budgets underneath.

use chrono::Utc;
use rusqlite::{params, OptionalExtension};

use crate::db::UserDbPool;
use crate::error::AppError;

/// Hard ceiling on total proactive deliveries per UTC day, across all kinds.
pub const GLOBAL_DAILY_CAP: u32 = 12;

/// Per-kind cap when a trigger kind isn't specifically listed.
const FALLBACK_KIND_CAP: u32 = 3;

/// Daily cap for one trigger kind. Chosen so high-value but bursty kinds
/// (incidents) get more room than chatty ones, and a user-consented scheduled
/// check-in is never throttled by its own kind (only the global ceiling).
pub fn kind_cap(kind: &str) -> u32 {
    // Scheduled check-ins were explicitly requested by the user — no per-kind
    // throttle (they still count toward the global ceiling).
    if kind == "athena_scheduled" {
        return u32::MAX;
    }
    // Goal nudges (dev_goal_target / dev_goal_stalled / …) share a small budget.
    if kind.starts_with("dev_goal") {
        return 2;
    }
    match kind {
        "execution_review" => 4,
        "message_digest" => 4,
        "incident_blocker" => 6,
        "message_attention" => 8,
        _ => FALLBACK_KIND_CAP,
    }
}

// ── F4: engagement-modulated caps (spend the profile) ─────────────────────
//
// The static per-kind caps adapt to how the user actually responds: a kind the
// user reliably dismisses gets throttled; one they reliably engage gets a touch
// more room. ±1 only, within hard bounds, requires enough signal to act — and
// it only ever changes how OFTEN cards appear, never the message-triage safety
// floor (high/urgent/critical can't be auto-resolved regardless — that's
// enforced in message_triage, not here) and never the attention tier.

/// Minimum 30-day engage+dismiss samples before modulation kicks in.
const MODULATION_MIN_N: i64 = 5;

/// The ±1 adjustment from engagement: non-action (dismissed + ignored) ≥80% → −1;
/// engaged ≥60% → +1; else 0. Below the sample floor the result is 0.
///
/// `ignored` is a delivered card that aged out untouched (see the lifecycle
/// sweep in `mod.rs`). It is the quiet majority outcome and, sustained, the
/// strongest negative vote — a kind nobody engages with and nobody even
/// dismisses must still decay. It also sits in the denominator of the engaged
/// rate, so recovery is earned against everything delivered, not only against
/// the cards somebody bothered to resolve.
fn adjustment(engaged: i64, dismissed: i64, ignored: i64) -> i64 {
    let total = engaged + dismissed + ignored;
    if total < MODULATION_MIN_N {
        return 0;
    }
    let reject_rate = (dismissed + ignored) as f64 / total as f64;
    let engage_rate = engaged as f64 / total as f64;
    if reject_rate >= 0.80 {
        -1
    } else if engage_rate >= 0.60 {
        1
    } else {
        0
    }
}

/// SQL fragment: the three resolved outcomes. `ignored` is `expired` WITH a
/// delivery stamp; an `expired` row that was never delivered says nothing
/// about the user and is excluded.
const OUTCOME_COLUMNS: &str = "COALESCE(SUM(CASE WHEN status = 'engaged'   THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'dismissed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'expired' AND delivered_at IS NOT NULL THEN 1 ELSE 0 END), 0)";
const OUTCOME_FILTER: &str =
    "(status IN ('engaged', 'dismissed') OR (status = 'expired' AND delivered_at IS NOT NULL))";

/// 30-day engaged / dismissed / ignored for one kind.
///
/// Both 30-day reads here normalize `created_at` with `datetime(..)` for the
/// reason `super::sweep_lifecycle` documents: the column is RFC3339 (`T`
/// separator) and `datetime('now', ..)` is space-separated, so a raw text
/// compare admits every row from the cutoff's calendar day regardless of time.
fn engagement_30d(conn: &rusqlite::Connection, kind: &str) -> (i64, i64, i64) {
    let sql = format!(
        "SELECT {OUTCOME_COLUMNS}
         FROM companion_proactive_message
         WHERE trigger_kind = ?1 AND datetime(created_at) >= datetime('now', '-30 days')
           AND {OUTCOME_FILTER}"
    );
    conn.query_row(&sql, params![kind], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .unwrap_or((0, 0, 0))
}

// ── Fade: a kind the operator keeps ignoring goes quiet ────────────────────
//
// THE one statement of the fade rule (and of its twin, the re-nudge rule).
//
// `adjustment` only ever lowers a cap by one and the clamp keeps it at 1, so a
// kind nobody ever answers still delivered every day. Fade closes that: when
// the last [`FADE_RECENT_OUTCOMES`] resolved outcomes of a kind (within the 30
// day retention) were ALL "delivered and aged out untouched", its effective cap
// is ZERO until [`FADE_COOLING_DAYS`] have passed since its latest delivery.
// After that the cap is 1: one probe. The probe is a delivery, so it restarts
// the cooling clock; if it is engaged OR dismissed the newest outcome is no
// longer "ignored" and the fade lifts. A dismiss is attention; an expiry is
// not. An `expired` row that was never delivered is not an outcome at all
// (same distinction as [`OUTCOME_FILTER`]).
//
// Constants are read off the operator's recorded history (2026-10-08..11-07:
// 98 delivered, 0 engaged, 0 dismissed, 85 aged out). Four straight ignores is
// the smallest run that cannot be a busy afternoon (cards live 7 days before
// they age out, so four outcomes span weeks); 7 days is one expiry window, so
// a probe asks the operator once per week at most.
//
// Exempt, never fades: `athena_scheduled` (the operator asked for it, uncapped)
// and the one-shot kinds (they never restate themselves).

/// How many of the newest resolved outcomes must all be ignores for a kind to fade.
const FADE_RECENT_OUTCOMES: i64 = 4;

/// Days of silence after a faded kind's latest delivery; also how long an
/// unengaged expired `(kind, ref)` is kept from being nudged again.
pub(super) const FADE_COOLING_DAYS: i64 = 7;

/// Kinds that report a LIVE FAULT: ignoring them for a week must never silence
/// the next one. They keep the static cap and the existing -1 modulation.
/// Mirrors the error-severity kinds of `nudgeSeverity` in
/// `src/features/companions/athena/attention/attentionKinds.ts`, MINUS
/// `backlog_aging`: that one is a reminder about a promise, not a fault, so it
/// may fade like any other chatty kind.
const LIVE_FAULT_KINDS: &[&str] = &[
    "incident_blocker",
    "credential_reauth",
    "fleet_failed",
    "fleet_stuck_dispatched",
];

fn fade_exempt(kind: &str) -> bool {
    kind == super::SCHEDULED_TRIGGER_KIND
        || super::ONE_SHOT_KINDS.contains(&kind)
        || LIVE_FAULT_KINDS.contains(&kind)
}

/// Effective cap override from fade: `Some(0)` while cooling, `Some(1)` for the
/// probe, `None` when the kind is not faded (or exempt).
fn fade_cap(conn: &rusqlite::Connection, kind: &str) -> Option<u32> {
    if fade_exempt(kind) {
        return None;
    }
    let sql = "SELECT status, delivered_at FROM companion_proactive_message
         WHERE trigger_kind = ?1 AND datetime(created_at) >= datetime('now', '-30 days')
           AND (status IN ('engaged', 'dismissed') OR (status = 'expired' AND delivered_at IS NOT NULL))
         ORDER BY datetime(COALESCE(delivered_at, created_at)) DESC LIMIT ?2";
    let mut stmt = conn.prepare(sql).ok()?;
    let rows = stmt
        .query_map(params![kind, FADE_RECENT_OUTCOMES], |r| {
            r.get::<_, String>(0)
        })
        .ok()?;
    let statuses: Vec<String> =
        crate::db::repos::utils::collect_rows(rows, "companion_proactive_message::fade_cap");
    if (statuses.len() as i64) < FADE_RECENT_OUTCOMES || statuses.iter().any(|s| s != "expired") {
        return None;
    }
    // Cooling runs from the latest delivery of ANY status, so a probe that is
    // still waiting to age out restarts it.
    let cooling: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM companion_proactive_message
              WHERE trigger_kind = ?1 AND delivered_at IS NOT NULL
                AND datetime(delivered_at) > datetime('now', ?2))",
            params![kind, format!("-{FADE_COOLING_DAYS} days")],
            |r| r.get(0),
        )
        .unwrap_or(true);
    Some(if cooling { 0 } else { 1 })
}

/// Re-nudge rule: true when the newest closed row for `(kind, ref)` expired
/// unengaged within [`FADE_COOLING_DAYS`]. Closed = engaged, dismissed or
/// expired; an engage/dismiss newer than the expiry lifts it. Only rows with a
/// ref are covered (a null ref is a whole kind, which fade handles) and the
/// fade-exempt kinds are not.
///
/// Scope: goal nudges (`dev_goal*`) only. That is where the leak was measured
/// (one goal re-nudged up to 15 times, 125 rows expired undelivered). Other
/// kinds (an incident blocker that lost its slot to a cap) rely on the sweep's
/// "expire and restate" so a real condition is never silenced for a week; they
/// are still covered by fade.
pub(super) fn renudge_blocked(
    conn: &rusqlite::Connection,
    kind: &str,
    trigger_ref: Option<&str>,
) -> bool {
    let Some(r) = trigger_ref else {
        return false;
    };
    if fade_exempt(kind) || !kind.starts_with("dev_goal") {
        return false;
    }
    let latest: Option<(String, bool)> = conn
        .query_row(
            "SELECT status, datetime(COALESCE(delivered_at, created_at)) > datetime('now', ?3)
             FROM companion_proactive_message
             WHERE trigger_kind = ?1 AND trigger_ref = ?2
               AND status IN ('engaged', 'dismissed', 'expired')
             ORDER BY datetime(COALESCE(delivered_at, created_at)) DESC LIMIT 1",
            params![kind, r, format!("-{FADE_COOLING_DAYS} days")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .unwrap_or(None);
    matches!(latest, Some((s, true)) if s == "expired")
}

/// The effective per-kind cap after engagement modulation and fade. Scheduled
/// check-ins (uncapped) and kinds without enough signal return their static cap.
fn effective_kind_cap(conn: &rusqlite::Connection, kind: &str) -> u32 {
    let base = kind_cap(kind);
    if base == u32::MAX {
        return base;
    }
    if let Some(faded) = fade_cap(conn, kind) {
        return faded.min(base);
    }
    let (engaged, dismissed, ignored) = engagement_30d(conn, kind);
    let adj = adjustment(engaged, dismissed, ignored);
    if adj != 0 {
        tracing::debug!(
            kind,
            base,
            adj,
            engaged,
            dismissed,
            ignored,
            "budget: engagement-modulated cap"
        );
    }
    ((base as i64 + adj).clamp(1, base as i64 + 2)) as u32
}

/// One kind's adapted budget, for the transparency surface ("what Athena
/// adapts").
#[derive(Debug, Clone)]
pub struct KindModulation {
    pub kind: String,
    pub base_cap: u32,
    pub effective_cap: u32,
    pub engaged: i64,
    /// Non-action that justified the cap: dismissed PLUS delivered-and-ignored.
    /// (The IPC row has one rejection column; splitting it needs a binding
    /// change, owed as a follow-up.)
    pub dismissed: i64,
}

/// Active engagement modulations — every kind with ≥[`MODULATION_MIN_N`] signal
/// in the last 30 days whose effective cap differs from its base. Best-effort.
pub fn modulations_summary(pool: &UserDbPool) -> Vec<KindModulation> {
    let Ok(conn) = pool.get() else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT trigger_kind, {OUTCOME_COLUMNS}
         FROM companion_proactive_message
         WHERE datetime(created_at) >= datetime('now', '-30 days') AND {OUTCOME_FILTER}
         GROUP BY trigger_kind"
    )) else {
        return Vec::new();
    };
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map(|it| it.filter_map(Result::ok).collect::<Vec<_>>())
        .unwrap_or_default();

    let mut out = Vec::new();
    for (kind, engaged, dismissed, ignored) in rows {
        let base = kind_cap(&kind);
        if base == u32::MAX {
            continue;
        }
        let adj = adjustment(engaged, dismissed, ignored);
        if adj == 0 {
            continue; // only surface kinds we actually adapted
        }
        let effective = ((base as i64 + adj).clamp(1, base as i64 + 2)) as u32;
        out.push(KindModulation {
            kind,
            base_cap: base,
            effective_cap: effective,
            engaged,
            dismissed: dismissed + ignored,
        });
    }
    out.sort_by(|a, b| a.kind.cmp(&b.kind));
    out
}

#[derive(Debug)]
pub struct DailyBudget {
    pub date: String,
    /// Global units consumed today (across all kinds).
    pub used: u32,
    /// Global ceiling ([`GLOBAL_DAILY_CAP`]).
    pub cap: u32,
}

impl DailyBudget {
    pub fn cap(&self) -> u32 {
        self.cap
    }

    /// True once the global ceiling is reached — the evaluate loop breaks here.
    pub fn is_exhausted(&self) -> bool {
        self.used >= self.cap
    }

    /// Atomically claim one unit for `kind`: the delivery must fit under BOTH
    /// the global ceiling and the per-kind cap. Returns `true` if both were
    /// available (and have now been consumed), `false` otherwise. Both
    /// conditional UPDATEs run in one transaction, so the global increment is
    /// rolled back if the per-kind cap blocks the claim — no double-counting,
    /// and concurrent passes can never burst past either cap (the atomic-claim
    /// guarantee from bug-hunt 2026-06-07 companion #2, now per-kind). Call
    /// AFTER a successful enqueue so a transient error doesn't burn budget.
    pub fn try_consume(&mut self, pool: &UserDbPool, kind: &str) -> Result<bool, AppError> {
        let mut conn = pool.get()?;
        let tx = conn.transaction()?;
        // F4: the per-kind cap adapts to how the user responds to this kind.
        let cap_kind = effective_kind_cap(&tx, kind);
        // Ensure both counter rows exist so the conditional UPDATEs have a row.
        tx.execute(
            "INSERT OR IGNORE INTO companion_proactive_budget (date, count) VALUES (?1, 0)",
            params![self.date],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO companion_attention_budget (date, trigger_kind, count) VALUES (?1, ?2, 0)",
            params![self.date, kind],
        )?;
        // Global ceiling first.
        let g = tx.execute(
            "UPDATE companion_proactive_budget SET count = count + 1 WHERE date = ?1 AND count < ?2",
            params![self.date, GLOBAL_DAILY_CAP],
        )?;
        if g != 1 {
            tx.rollback()?;
            self.used = self.cap;
            return Ok(false);
        }
        // Per-kind cap. A failure rolls back the global increment too.
        let k = tx.execute(
            "UPDATE companion_attention_budget SET count = count + 1
             WHERE date = ?1 AND trigger_kind = ?2 AND count < ?3",
            params![self.date, kind, cap_kind],
        )?;
        if k != 1 {
            tx.rollback()?;
            return Ok(false);
        }
        tx.commit()?;
        self.used = self.used.saturating_add(1);
        Ok(true)
    }
}

pub fn today(pool: &UserDbPool) -> Result<DailyBudget, AppError> {
    let date = Utc::now().format("%Y-%m-%d").to_string();
    let conn = pool.get()?;
    let used: u32 = conn
        .query_row(
            "SELECT count FROM companion_proactive_budget WHERE date = ?1",
            params![date],
            |r| r.get::<_, u32>(0),
        )
        .optional()?
        .unwrap_or(0);
    Ok(DailyBudget {
        date,
        used,
        cap: GLOBAL_DAILY_CAP,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use r2d2::Pool;
    use r2d2_sqlite::SqliteConnectionManager;

    fn test_pool() -> UserDbPool {
        // A single private :memory: connection — try_consume opens a write
        // transaction, and shared-cache in-memory mode would dead-lock a second
        // pooled connection on the same table (SQLITE_LOCKED). Production uses a
        // file-backed WAL pool where this isn't an issue; max_size 1 serializes
        // the test cleanly.
        let manager = SqliteConnectionManager::memory();
        let pool = Pool::builder().max_size(1).build(manager).expect("pool");
        pool.get()
            .unwrap()
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS companion_proactive_budget (
                    date TEXT PRIMARY KEY, count INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE IF NOT EXISTS companion_attention_budget (
                    date TEXT NOT NULL, trigger_kind TEXT NOT NULL, count INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (date, trigger_kind));
                 CREATE TABLE IF NOT EXISTS companion_proactive_message (
                    id TEXT, trigger_kind TEXT, trigger_ref TEXT, status TEXT, delivered_at TEXT,
                    created_at TEXT NOT NULL DEFAULT (datetime('now')));",
            )
            .unwrap();
        pool
    }

    #[test]
    fn kind_caps() {
        assert_eq!(kind_cap("athena_scheduled"), u32::MAX);
        assert_eq!(kind_cap("dev_goal_target"), 2);
        assert_eq!(kind_cap("incident_blocker"), 6);
        assert_eq!(kind_cap("something_else"), FALLBACK_KIND_CAP);
    }

    #[test]
    fn per_kind_cap_blocks_before_global() {
        let pool = test_pool();
        let mut b = today(&pool).unwrap();
        // message_digest cap is 4 — the 5th claim fails on the per-kind cap even
        // though the global ceiling (12) still has room.
        for _ in 0..4 {
            assert!(b.try_consume(&pool, "message_digest").unwrap());
        }
        assert!(!b.try_consume(&pool, "message_digest").unwrap());
        // A different kind still has its own budget.
        assert!(b.try_consume(&pool, "incident_blocker").unwrap());
    }

    #[test]
    fn adjustment_rules() {
        assert_eq!(adjustment(0, 0, 0), 0); // no signal
        assert_eq!(adjustment(1, 3, 0), 0); // total < MIN_N
        assert_eq!(adjustment(1, 9, 0), -1); // 90% dismissed
        assert_eq!(adjustment(7, 3, 0), 1); // 70% engaged
        assert_eq!(adjustment(4, 4, 0), 0); // mixed
        assert_eq!(adjustment(0, 0, 10), -1); // nobody acts, nobody even dismisses
        assert_eq!(adjustment(2, 0, 8), -1); // ignored dominates the denominator
        assert_eq!(adjustment(6, 0, 4), 1); // 60% of everything delivered
    }

    #[test]
    fn dismiss_heavy_kind_is_throttled() {
        let pool = test_pool();
        {
            let c = pool.get().unwrap();
            // message_digest (base cap 4) dismissed 9/10 → effective 3.
            for i in 0..9 {
                c.execute(
                    "INSERT INTO companion_proactive_message (id, trigger_kind, status) VALUES (?1, 'message_digest', 'dismissed')",
                    params![format!("d{i}")],
                ).unwrap();
            }
            c.execute(
                "INSERT INTO companion_proactive_message (id, trigger_kind, status) VALUES ('e0', 'message_digest', 'engaged')",
                [],
            ).unwrap();
        }
        // The effective cap is 3, so the 4th claim fails (base would allow 4).
        let mut b = today(&pool).unwrap();
        for _ in 0..3 {
            assert!(b.try_consume(&pool, "message_digest").unwrap());
        }
        assert!(!b.try_consume(&pool, "message_digest").unwrap());

        let mods = modulations_summary(&pool);
        assert_eq!(mods.len(), 1);
        assert_eq!(mods[0].kind, "message_digest");
        assert_eq!(mods[0].base_cap, 4);
        assert_eq!(mods[0].effective_cap, 3);
    }

    #[test]
    fn ignore_heavy_kind_is_throttled_but_undelivered_expiry_is_not() -> Result<(), r2d2::Error> {
        let pool = test_pool();
        {
            let c = pool.get()?;
            for i in 0..10 {
                c.execute(
                    "INSERT INTO companion_proactive_message (id, trigger_kind, status, delivered_at) VALUES (?1, 'message_digest', 'expired', datetime('now'))",
                    params![format!("i{i}")],
                ).unwrap();
            }
            // Never delivered: must not count as a vote.
            for i in 0..10 {
                c.execute(
                    "INSERT INTO companion_proactive_message (id, trigger_kind, status) VALUES (?1, 'incident_blocker', 'expired')",
                    params![format!("u{i}")],
                ).unwrap();
            }
        }
        let c = pool.get()?;
        // Ten straight ignores is past the fade threshold: the old "-1" is now
        // zero until the cooling period ends (the newest ignore is just now).
        assert_eq!(effective_kind_cap(&c, "message_digest"), 0);
        assert_eq!(
            effective_kind_cap(&c, "incident_blocker"),
            kind_cap("incident_blocker")
        );
        Ok(())
    }

    /// Seed one closed row delivered `days_ago` days back with `status`.
    fn seed_delivered(pool: &UserDbPool, id: &str, kind: &str, status: &str, days_ago: i64) {
        let Ok(conn) = pool.get() else {
            panic!("no test connection");
        };
        conn.execute(
            "INSERT INTO companion_proactive_message
                 (id, trigger_kind, status, delivered_at, created_at)
                 VALUES (?1, ?2, ?3, datetime('now', ?4), datetime('now', ?4))",
            params![id, kind, status, format!("-{days_ago} days")],
        )
        .unwrap();
    }

    #[test]
    fn four_ignores_fade_a_kind_to_zero_then_one_probe_after_cooling() -> Result<(), r2d2::Error> {
        let pool = test_pool();
        // Four ignored deliveries, newest 2 days ago: inside the cooling period.
        for (i, d) in [2, 9, 10, 11].iter().enumerate() {
            seed_delivered(&pool, &format!("f{i}"), "dev_goal_stalled", "expired", *d);
        }
        assert_eq!(effective_kind_cap(&*pool.get()?, "dev_goal_stalled"), 0);
        let mut b = today(&pool).unwrap();
        assert!(!b.try_consume(&pool, "dev_goal_stalled").unwrap());

        // Same history but the newest ignore is past the cooling period: probe.
        let pool = test_pool();
        for (i, d) in [8, 15, 16, 17].iter().enumerate() {
            seed_delivered(&pool, &format!("g{i}"), "dev_goal_stalled", "expired", *d);
        }
        let mut b = today(&pool).unwrap();
        assert!(
            b.try_consume(&pool, "dev_goal_stalled").unwrap(),
            "the probe"
        );
        // The probe is a delivery: it restarts the cooling clock.
        seed_delivered(&pool, "probe", "dev_goal_stalled", "delivered", 0);
        assert!(
            !b.try_consume(&pool, "dev_goal_stalled").unwrap(),
            "only one probe"
        );
        Ok(())
    }

    #[test]
    fn engage_or_dismiss_resets_the_fade_and_three_ignores_do_not_fade() -> Result<(), r2d2::Error>
    {
        for newest in ["engaged", "dismissed"] {
            let pool = test_pool();
            seed_delivered(&pool, "n", "dev_goal_stalled", newest, 1);
            for (i, d) in [3, 4, 5].iter().enumerate() {
                seed_delivered(&pool, &format!("i{i}"), "dev_goal_stalled", "expired", *d);
            }
            assert!(
                fade_cap(&*pool.get()?, "dev_goal_stalled").is_none(),
                "{newest} resets"
            );
        }
        let pool = test_pool();
        for (i, d) in [1, 2, 3].iter().enumerate() {
            seed_delivered(&pool, &format!("t{i}"), "dev_goal_stalled", "expired", *d);
        }
        assert!(
            fade_cap(&*pool.get()?, "dev_goal_stalled").is_none(),
            "3 < threshold"
        );
        Ok(())
    }

    #[test]
    fn one_shot_and_scheduled_kinds_never_fade() -> Result<(), r2d2::Error> {
        let pool = test_pool();
        for kind in [
            "athena_scheduled",
            "on_this_day",
            "conversation_resume",
            "ambient_match",
        ] {
            for i in 0..8 {
                seed_delivered(&pool, &format!("{kind}{i}"), kind, "expired", 1 + i);
            }
            assert!(fade_cap(&*pool.get()?, kind).is_none(), "{kind}");
            assert!(effective_kind_cap(&*pool.get()?, kind) > 0, "{kind}");
        }
        Ok(())
    }

    #[test]
    fn live_fault_kinds_never_fade_but_a_chatty_kind_does() -> Result<(), r2d2::Error> {
        let pool = test_pool();
        for kind in LIVE_FAULT_KINDS {
            for (i, d) in [1, 2, 3, 4].iter().enumerate() {
                seed_delivered(&pool, &format!("{kind}{i}"), kind, "expired", *d);
            }
            let c = pool.get()?;
            assert!(fade_cap(&c, kind).is_none(), "{kind}");
            assert!(effective_kind_cap(&c, kind) > 0, "{kind}");
        }
        // backlog_aging is a reminder, not a fault: it fades.
        // (`on_this_day` from the brief is a one-shot kind, exempt by design,
        // so a chatty re-firing kind stands in for it.)
        for (i, d) in [1, 2, 3, 4].iter().enumerate() {
            seed_delivered(&pool, &format!("b{i}"), "backlog_aging", "expired", *d);
        }
        assert_eq!(effective_kind_cap(&*pool.get()?, "backlog_aging"), 0);
        Ok(())
    }

    #[test]
    fn undelivered_expiries_do_not_fade_a_kind() -> Result<(), r2d2::Error> {
        let pool = test_pool();
        for i in 0..8 {
            pool.get()?
                .execute(
                    "INSERT INTO companion_proactive_message (id, trigger_kind, status) VALUES (?1, 'dev_goal_stalled', 'expired')",
                    params![format!("u{i}")],
                )
                .unwrap();
        }
        assert!(fade_cap(&*pool.get()?, "dev_goal_stalled").is_none());
        Ok(())
    }

    #[test]
    fn global_ceiling_blocks_all_kinds() {
        let pool = test_pool();
        let mut b = today(&pool).unwrap();
        // Spend the whole global ceiling across roomy kinds.
        for _ in 0..6 {
            assert!(b.try_consume(&pool, "incident_blocker").unwrap());
        }
        for _ in 0..6 {
            assert!(b.try_consume(&pool, "message_attention").unwrap());
        }
        assert!(b.is_exhausted());
        // Global is full → even a fresh kind can't claim.
        assert!(!b.try_consume(&pool, "execution_review").unwrap());
    }
}
