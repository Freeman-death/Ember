//! Durable daemon event queue (T01 slice 2): the store primitives the
//! slice-3 dispatcher will consume. No dispatcher, daemon, socket, or
//! ingress behaviour lives here.
//!
//! All timestamp columns (`available_at`, `claimed_at`, `lease_until`,
//! `created_at`, `done_at`) are unix epoch seconds, matching
//! [`super::now_unix`] and every other store table. Callers pass
//! `now` explicitly to the time-dependent transitions so behaviour is
//! deterministic under test; enqueue takes its timestamps on
//! [`NewEvent`] for the same reason (mirroring how callers build a
//! [`super::JobRecord`] with `created_at: now_unix()`).
//!
//! Status transitions (the only ones this module performs):
//!
//! ```text
//! enqueue:            (new row)  -> pending    attempts=0, no lease
//! claim_batch:        pending    -> claimed    claimed_at=now,
//!                                              lease_until=now+lease_secs
//!                         (only when available_at <= now; attempts unchanged)
//! complete_event:     claimed    -> done       done_at=now, lease cleared
//! retry_event:        claimed    -> pending    attempts+=1, last_error set,
//!                                              available_at=caller-supplied
//!                                              (lease cleared)
//!                   claimed    -> dead         same, when the incremented
//!                                              attempts reaches max_attempts
//!                                              (available_at left unchanged;
//!                                              dead is never claimed again)
//! fail_event:         claimed    -> failed     attempts+=1, last_error set,
//!                                              lease cleared (terminal, no retry)
//! release_claimed_event:
//!                     claimed    -> pending    lease cleared, attempts and
//!                                              available_at unchanged
//! reclaim_expired_leases:
//!                     claimed    -> pending    when lease_until <= now,
//!                                              lease cleared, attempts unchanged
//! ```
//!
//! `done`, `failed`, and `dead` are terminal: no transition leaves
//! them, and `claim_batch` never returns them. Every transition is
//! guarded on its source status (`WHERE status='claimed'` etc.) and
//! reports whether it fired (`bool`), so a stale caller cannot
//! resurrect or double-advance a row — the same persist-intent →
//! act → mark-delivered discipline as the job ledger in
//! [`super::jobs`], with `dedup_key UNIQUE` providing the
//! at-least-once + idempotent-handler dedup of T01 D3.

use super::{Db, SqliteStoreError};
use rusqlite::{params, OptionalExtension};

mod enqueue;
mod pause;
pub(super) use enqueue::enqueue_event_on;

pub const EVENT_STATUS_PENDING: &str = "pending";
pub const EVENT_STATUS_CLAIMED: &str = "claimed";
pub const EVENT_STATUS_DONE: &str = "done";
pub const EVENT_STATUS_FAILED: &str = "failed";
pub const EVENT_STATUS_DEAD: &str = "dead";

/// Card default for `events.max_attempts` (`EMBER_EVENT_MAX_ATTEMPTS`).
pub const DEFAULT_EVENT_MAX_ATTEMPTS: i64 = 5;
/// Card default lease (`EMBER_EVENT_LEASE_SECS`, T01 config section).
pub const DEFAULT_EVENT_LEASE_SECS: i64 = 300;
/// Backoff base: `min(2^attempt * 5s, 10min)` (T01 config section).
pub const EVENT_BACKOFF_BASE_SECS: i64 = 5;
pub const EVENT_BACKOFF_MAX_SECS: i64 = 600;

/// One row of the `events` table (migration 0004).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventRecord {
    pub id: i64,
    /// NULL for global/system events. No FK: `runs` is T03.
    pub run_id: Option<String>,
    pub kind: String,
    pub payload_json: String,
    pub dedup_key: String,
    pub status: String, // pending|claimed|done|failed|dead
    pub attempts: i64,
    pub max_attempts: i64,
    pub available_at: i64,
    pub claimed_at: Option<i64>,
    pub lease_until: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub done_at: Option<i64>,
}

/// A not-yet-persisted event. `available_at: None` means "due at
/// `created_at`"; `max_attempts: None` uses the configured limit (default 5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEvent {
    pub run_id: Option<String>,
    pub kind: String,
    pub payload_json: String,
    pub dedup_key: String,
    pub max_attempts: Option<i64>,
    pub available_at: Option<i64>,
    pub created_at: i64,
}

impl NewEvent {
    /// An event due immediately at `now` with default attempts.
    pub fn new(
        run_id: Option<String>,
        kind: impl Into<String>,
        payload_json: impl Into<String>,
        dedup_key: impl Into<String>,
        now: i64,
    ) -> Self {
        NewEvent {
            run_id,
            kind: kind.into(),
            payload_json: payload_json.into(),
            dedup_key: dedup_key.into(),
            max_attempts: None,
            available_at: None,
            created_at: now,
        }
    }
}

/// Outcome of [`Db::enqueue_event`]: the row was inserted (with its
/// id), or a row with the same `dedup_key` already existed in some
/// status and nothing was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnqueueResult {
    Inserted(i64),
    Duplicate,
}

/// Event kind for an authenticated ingress callback (T01 slice 7).
pub const WEBHOOK_CALLBACK_KIND: &str = "webhook.callback";
/// Event kind for a Telegram webhook delivery (T01 slice 7).
pub const WEBHOOK_TELEGRAM_KIND: &str = "webhook.telegram";

/// Outcome of [`Db::enqueue_webhook_event`]: the slice-7
/// tenant-aware enqueue. Same dedup key + same tenant is a
/// `Duplicate`; same key under a different tenant is a `Conflict`
/// (the legacy ledger's semantics, which plain `INSERT OR IGNORE`
/// cannot distinguish).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebhookEnqueueResult {
    Inserted(i64),
    Duplicate,
    Conflict,
}

/// Retry backoff in seconds: `min(2^attempts * 5s, 10min)` where
/// `attempts` is the attempts count *after* the increment performed
/// by [`Db::retry_event`] (so the first failure, attempts=1, waits
/// 10s; attempts 2..=6 wait 20/40/80/160/320s; 7+ is capped at 600s).
/// Attempts <= 0 (not producible by `retry_event`) yields the base 5s.
pub fn event_retry_backoff_secs(attempts: i64) -> i64 {
    if attempts <= 0 {
        return EVENT_BACKOFF_BASE_SECS;
    }
    if attempts >= 7 {
        // 2^7 * 5 = 640 already exceeds the 10-minute cap; larger
        // exponents stay capped (and cannot overflow).
        return EVENT_BACKOFF_MAX_SECS;
    }
    EVENT_BACKOFF_BASE_SECS << attempts
}

/// `available_at` for an event whose attempts count just became
/// `attempts`: `now + event_retry_backoff_secs(attempts)`.
pub fn event_retry_available_at(now: i64, attempts: i64) -> i64 {
    now.saturating_add(event_retry_backoff_secs(attempts))
}

fn parse_positive_setting(value: Option<&str>, fallback: i64) -> i64 {
    value
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(fallback)
}

/// Pure parse of `EMBER_EVENT_LEASE_SECS` (default 300): a missing,
/// unparsable, or non-positive value falls back to the default.
pub fn event_lease_secs_setting(value: Option<&str>) -> i64 {
    parse_positive_setting(value, DEFAULT_EVENT_LEASE_SECS)
}

/// Pure parse of `EMBER_EVENT_MAX_ATTEMPTS` (default 5).
pub fn event_max_attempts_setting(value: Option<&str>) -> i64 {
    parse_positive_setting(value, DEFAULT_EVENT_MAX_ATTEMPTS)
}

/// `EMBER_EVENT_LEASE_SECS` from the environment (default 300).
pub fn configured_event_lease_secs() -> i64 {
    event_lease_secs_setting(std::env::var("EMBER_EVENT_LEASE_SECS").ok().as_deref())
}

/// `EMBER_EVENT_MAX_ATTEMPTS` from the environment (default 5).
pub fn configured_event_max_attempts() -> i64 {
    event_max_attempts_setting(std::env::var("EMBER_EVENT_MAX_ATTEMPTS").ok().as_deref())
}

const EVENT_COLUMNS: &str = "id, run_id, kind, payload_json, dedup_key, status, \
     attempts, max_attempts, available_at, claimed_at, lease_until, last_error, \
     created_at, done_at";

static CLAIM_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "UPDATE events SET status='claimed', claimed_at=?1, lease_until=?2 \
         WHERE id IN (\
             SELECT id FROM events \
             WHERE status='pending' AND available_at<=?1 \
             ORDER BY available_at ASC, id ASC LIMIT ?3\
         ) \
         RETURNING {EVENT_COLUMNS}"
    )
});

/// Prepare without stepping. A busy connection or preparation error leaves
/// the first claim to prepare normally and report any persistent error.
pub(crate) fn prewarm_claim(db: &Db) -> bool {
    db.conn
        .try_lock()
        .is_ok_and(|conn| conn.prepare_cached(&CLAIM_SQL).is_ok())
}

fn event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRecord> {
    Ok(EventRecord {
        id: row.get(0)?,
        run_id: row.get(1)?,
        kind: row.get(2)?,
        payload_json: row.get(3)?,
        dedup_key: row.get(4)?,
        status: row.get(5)?,
        attempts: row.get(6)?,
        max_attempts: row.get(7)?,
        available_at: row.get(8)?,
        claimed_at: row.get(9)?,
        lease_until: row.get(10)?,
        last_error: row.get(11)?,
        created_at: row.get(12)?,
        done_at: row.get(13)?,
    })
}

impl Db {
    /// Persist a new event as `pending`. `INSERT OR IGNORE` against
    /// the `dedup_key UNIQUE` constraint makes re-enqueueing the same
    /// key (in any status, including after a claim) a no-op reported
    /// as [`EnqueueResult::Duplicate`] — at-least-once producers stay
    /// safe, handlers stay idempotent (T01 D3).
    pub fn enqueue_event(&self, ev: &NewEvent) -> Result<EnqueueResult, SqliteStoreError> {
        let conn = self.lock()?;
        let result = enqueue_event_on(&conn, ev)?;
        drop(conn);
        if matches!(result, EnqueueResult::Inserted(_)) {
            self.event_ready.notify_one();
        }
        Ok(result)
    }

    /// Tenant-aware webhook enqueue (T01 slice 7): `ev.dedup_key` is
    /// exactly the legacy ingress idempotency key and
    /// `ev.payload_json` must carry the recording tenant as a
    /// top-level `"tenant"` string. Under the store lock this checks
    /// any existing row for the key first: same tenant (including
    /// after a claim) is [`WebhookEnqueueResult::Duplicate`], a
    /// different — or unparsable — tenant is
    /// [`WebhookEnqueueResult::Conflict`], and no row inserts.
    /// A payload with no tenant string is a caller contract
    /// violation and errors instead of guessing.
    pub fn enqueue_webhook_event(
        &self,
        ev: &NewEvent,
    ) -> Result<WebhookEnqueueResult, SqliteStoreError> {
        let tenant = payload_tenant(&ev.payload_json).ok_or(SqliteStoreError::Database {
            operation: "webhook enqueue",
            kind: "missing tenant",
        })?;
        let conn = self.lock()?;
        let existing: Option<String> = conn
            .prepare_cached("SELECT payload_json FROM events WHERE dedup_key=?1")?
            .query_row(params![ev.dedup_key], |r| r.get(0))
            .optional()?;
        if let Some(payload) = existing {
            return Ok(
                if payload_tenant(&payload).as_deref() == Some(tenant.as_str()) {
                    WebhookEnqueueResult::Duplicate
                } else {
                    WebhookEnqueueResult::Conflict
                },
            );
        }
        conn.prepare_cached("INSERT INTO events \
             (run_id, kind, payload_json, dedup_key, status, attempts, max_attempts, available_at, created_at) \
             VALUES (?1,?2,?3,?4,'pending',0,?5,?6,?7)")?.execute(
            params![
                ev.run_id,
                ev.kind,
                ev.payload_json,
                ev.dedup_key,
                ev.max_attempts.unwrap_or_else(configured_event_max_attempts),
                ev.available_at.unwrap_or(ev.created_at),
                ev.created_at,
            ],
        )?;
        let id = conn.last_insert_rowid();
        drop(conn);
        self.event_ready.notify_one();
        Ok(WebhookEnqueueResult::Inserted(id))
    }

    /// Number of webhook events (`webhook.callback` +
    /// `webhook.telegram`): the `GET /v1/callbacks` count for the
    /// daemon-hosted listener (T01 slice 7).
    pub fn count_webhook_events(&self) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT COUNT(*) FROM events WHERE kind IN (?1, ?2)",
            params![WEBHOOK_CALLBACK_KIND, WEBHOOK_TELEGRAM_KIND],
            |r| r.get(0),
        )
        .map_err(SqliteStoreError::from)
    }

    /// Webhook dedup keys, oldest first (`GET /v1/callbacks` keys).
    pub fn webhook_dedup_keys(&self, limit: usize) -> Result<Vec<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT dedup_key FROM events WHERE kind IN (?1, ?2) \
             ORDER BY created_at ASC, dedup_key ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![WEBHOOK_CALLBACK_KIND, WEBHOOK_TELEGRAM_KIND, limit as i64],
            |r| r.get::<_, String>(0),
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_event(&self, event_id: i64) -> Result<Option<EventRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let sql = format!("SELECT {EVENT_COLUMNS} FROM events WHERE id=?1");
        let row = conn
            .query_row(&sql, params![event_id], event_from_row)
            .optional()?;
        Ok(row)
    }

    /// Claim up to `limit` due events in ONE transaction: a single
    /// `UPDATE … RETURNING` whose `IN` subquery selects only
    /// `pending` rows with `available_at <= now`, ordered by
    /// `(available_at, id)`, and stamps `claimed_at=now` /
    /// `lease_until=now+lease_secs` (T01 D4 leases, not locks).
    /// Because the status flip and the row return are one atomic
    /// statement, two claims can never return the same event.
    /// Attempts are not incremented here — that happens on failure
    /// (`retry_event`/`fail_event`). `limit == 0` claims nothing.
    /// Returned rows are sorted by `(available_at, id)` regardless
    /// of `RETURNING` order.
    pub fn claim_batch(
        &self,
        limit: usize,
        now: i64,
        lease_secs: i64,
    ) -> Result<Vec<EventRecord>, SqliteStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut stmt = tx.prepare_cached(&CLAIM_SQL)?;
        let rows = stmt.query_map(
            params![now, now.saturating_add(lease_secs), limit as i64],
            event_from_row,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        drop(stmt);
        tx.commit()?;
        out.sort_by_key(|ev| (ev.available_at, ev.id));
        Ok(out)
    }

    /// Scan only keys until the active batch fills. An immediate transaction
    /// keeps selection and leasing atomic across independent daemon connections.
    pub(crate) fn claim_eligible(
        &self,
        limit: usize,
        now: i64,
        lease_secs: i64,
        paused: impl Fn(Option<&str>) -> bool,
    ) -> Result<(Vec<EventRecord>, usize), SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut ids = Vec::new();
        let mut skipped = 0;
        {
            let mut stmt = tx.prepare_cached(
                "SELECT id,run_id,
                 kind IN ('node.completed','node.failed','user.command','node.cancel_requested',
                     'run.budget_paused','run.escalated','node.awaiting_continue','node.notify_audit')
                 AND EXISTS (SELECT 1 FROM runs WHERE runs.run_id=events.run_id)
                 FROM events WHERE status='pending' AND available_at<=?1
                 ORDER BY available_at,id",
            )?;
            let mut rows = stmt.query([now])?;
            while ids.len() < limit {
                let Some(row) = rows.next()? else { break };
                if paused(row.get::<_, Option<String>>(1)?.as_deref()) && !row.get::<_, bool>(2)? {
                    skipped += 1;
                } else {
                    ids.push(row.get::<_, i64>(0)?);
                }
            }
        }
        let mut claimed = Vec::with_capacity(ids.len());
        if !ids.is_empty() {
            static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
                format!(
                    "UPDATE events SET status='claimed', claimed_at=?1, lease_until=?2
                WHERE id IN (SELECT value FROM json_each(?3)) AND status='pending'
                RETURNING {EVENT_COLUMNS}"
                )
            });
            let mut stmt = tx.prepare_cached(&SQL)?;
            let rows = stmt.query_map(
                params![
                    now,
                    now.saturating_add(lease_secs),
                    serde_json::to_string(&ids)?
                ],
                event_from_row,
            )?;
            for row in rows {
                claimed.push(row?);
            }
        }
        tx.commit()?;
        claimed.sort_by_key(|ev| (ev.available_at, ev.id));
        Ok((claimed, skipped))
    }

    /// `claimed -> done`: stamps `done_at=now` and clears the lease.
    /// Returns true iff the event was `claimed`.
    pub fn complete_event(&self, event_id: i64, now: i64) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .prepare_cached(
                "UPDATE events SET status='done', done_at=?2, claimed_at=NULL, lease_until=NULL \
             WHERE id=?1 AND status='claimed'",
            )?
            .execute(params![event_id, now])?;
        Ok(n == 1)
    }

    /// `claimed -> pending` (or `-> dead` once the incremented
    /// attempts reach `max_attempts`): records `last_error`, sets
    /// `available_at` to the caller-supplied retry time (typically
    /// [`event_retry_available_at`]), and clears the lease. On the
    /// dead transition `available_at` is left unchanged — dead rows
    /// are never claimed again regardless. Returns true iff the
    /// event was `claimed`.
    pub fn retry_event(
        &self,
        event_id: i64,
        error: &str,
        available_at: i64,
    ) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .prepare_cached(
                "UPDATE events SET \
             status=CASE WHEN attempts+1>=max_attempts THEN 'dead' ELSE 'pending' END, \
             attempts=attempts+1, last_error=?2, \
             available_at=CASE WHEN attempts+1>=max_attempts THEN available_at ELSE ?3 END, \
             claimed_at=NULL, lease_until=NULL \
             WHERE id=?1 AND status='claimed'",
            )?
            .execute(params![event_id, error, available_at])?;
        Ok(n == 1)
    }

    /// `claimed -> failed`: a handler's permanent (non-retryable)
    /// failure. Records `last_error`, counts the attempt, and clears
    /// the lease. `failed` is terminal, like `dead`, but means "not
    /// retryable" rather than "retries exhausted". Returns true iff
    /// the event was `claimed`.
    pub fn fail_event(&self, event_id: i64, error: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .prepare_cached(
                "UPDATE events SET status='failed', attempts=attempts+1, last_error=?2, \
             claimed_at=NULL, lease_until=NULL \
             WHERE id=?1 AND status='claimed'",
            )?
            .execute(params![event_id, error])?;
        Ok(n == 1)
    }

    /// Return every `claimed` event whose `lease_until <= now` to
    /// `pending`, clearing its lease (attempts and `available_at`
    /// unchanged — lease expiry is a crashed claim, not a handler
    /// failure). Returns how many rows were reclaimed; a second call
    /// at the same `now` reclaims 0. Unexpired leases are untouched.
    pub fn reclaim_expired_leases(&self, now: i64) -> Result<usize, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .prepare_cached(
                "UPDATE events SET status='pending', claimed_at=NULL, lease_until=NULL \
             WHERE status='claimed' AND lease_until IS NOT NULL AND lease_until<=?1",
            )?
            .execute(params![now])?;
        Ok(n)
    }

    /// Read a `daemon_state` key (`global_paused`, `instance_pid`,
    /// `instance_started_at`). Used by later slices; the table itself
    /// ships in migration 0004.
    pub fn get_daemon_state(&self, key: &str) -> Result<Option<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT value FROM daemon_state WHERE key=?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(row)
    }

    /// `claimed -> pending` with the lease cleared and attempts /
    /// `available_at` unchanged: hands a claimed event back untouched
    /// (the dispatcher uses this for its pause skip, so a paused
    /// run's events stay `pending`). Returns true iff the event was
    /// `claimed`.
    pub fn release_claimed_event(&self, event_id: i64) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .prepare_cached(
                "UPDATE events SET status='pending', claimed_at=NULL, lease_until=NULL \
             WHERE id=?1 AND status='claimed'",
            )?
            .execute(params![event_id])?;
        Ok(n == 1)
    }

    /// Upsert a `daemon_state` key.
    pub fn set_daemon_state(&self, key: &str, value: &str) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO daemon_state (key, value) VALUES (?1,?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// True when the `global_paused` daemon_state key is set ("1"/"true").
    pub fn is_global_paused(&self) -> Result<bool, SqliteStoreError> {
        Ok(daemon_state_truthy(
            self.get_daemon_state("global_paused")?.as_deref(),
        ))
    }

    pub fn set_global_paused(&self, paused: bool) -> Result<(), SqliteStoreError> {
        self.set_daemon_state("global_paused", if paused { "1" } else { "0" })?;
        if !paused {
            self.event_ready.notify_one();
        }
        Ok(())
    }

    /// An existing workflow always takes precedence over a stale legacy key.
    pub fn is_run_paused(&self, run_id: &str) -> Result<bool, SqliteStoreError> {
        Ok(self.lock()?.query_row(
            "SELECT COALESCE((SELECT status='paused' FROM runs WHERE run_id=?1),
              EXISTS (SELECT 1 FROM daemon_state WHERE key='run_paused:'||?1 AND value IN ('1','true')))",
            [run_id], |r| r.get(0),
        )?)
    }

    pub fn set_run_paused(&self, run_id: &str, paused: bool) -> Result<(), SqliteStoreError> {
        self.apply_run_pause(run_id, paused).map(|_| ())
    }

    /// Single snapshot for the dispatcher and the control socket.
    pub fn paused_runs(&self) -> Result<Vec<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT run_id FROM runs WHERE status='paused'
             UNION ALL SELECT substr(key,12) FROM daemon_state
             WHERE key GLOB 'run_paused:*' AND value IN ('1','true')
               AND NOT EXISTS (SELECT 1 FROM runs WHERE run_id=substr(key,12))
             ORDER BY 1",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ---- read-only views for the control socket (T01 slice 5) ----

    fn control_event_ids(
        conn: &rusqlite::Connection,
        run_id: Option<&str>,
        after_id: Option<i64>,
        limit: usize,
        mut remaining: usize,
    ) -> Result<Vec<i64>, SqliteStoreError> {
        let order = if after_id.is_some() { "ASC" } else { "DESC" };
        let mut stmt = conn.prepare(&format!(
            "SELECT id, 6 * (256 + length(CAST(kind AS BLOB)) + length(CAST(payload_json AS BLOB)) + \
         length(CAST(dedup_key AS BLOB)) + length(CAST(status AS BLOB)) + \
         coalesce(length(CAST(run_id AS BLOB)), 0) + \
         coalesce(length(CAST(last_error AS BLOB)), 0)) \
         FROM events WHERE (?1 IS NULL OR run_id=?1) AND (?2 IS NULL OR id>?2) \
         ORDER BY id {order} LIMIT ?3"
        ))?;
        let mut rows = stmt.query(params![
            run_id,
            after_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ])?;
        let mut selected = Vec::new();
        while let Some(row) = rows.next()? {
            let size = usize::try_from(row.get::<_, i64>(1)?)
                .map_err(|_| SqliteStoreError::ResponseTooLarge)?;
            if let Some(left) = remaining.checked_sub(size) {
                remaining = left;
                selected.push(row.get(0)?);
            } else if after_id.is_some() && !selected.is_empty() {
                // A follow batch can finish at the previous complete event. The
                // next window starts at this same row and checks its own budget.
                break;
            } else {
                return Err(SqliteStoreError::ResponseTooLarge);
            }
        }
        if after_id.is_none() {
            selected.reverse();
        }
        Ok(selected)
    }

    /// Event tallies by status, for `status`.
    pub fn event_status_counts(&self) -> Result<EventStatusCounts, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM events GROUP BY status")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut counts = EventStatusCounts::default();
        for row in rows {
            let (status, n) = row?;
            match status.as_str() {
                EVENT_STATUS_PENDING => counts.pending = n,
                EVENT_STATUS_CLAIMED => counts.claimed = n,
                EVENT_STATUS_DONE => counts.done = n,
                EVENT_STATUS_FAILED => counts.failed = n,
                EVENT_STATUS_DEAD => counts.dead = n,
                _ => {}
            }
        }
        Ok(counts)
    }

    /// Most recent events (newest last), optionally scoped to one run,
    /// for `events.tail` without `--follow`.
    pub fn list_events(
        &self,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EventRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let filter = if run_id.is_some() {
            "WHERE run_id = ?2"
        } else {
            ""
        };
        let sql = format!("SELECT {EVENT_COLUMNS} FROM events {filter} ORDER BY id DESC LIMIT ?1");
        let mut stmt = conn.prepare(&sql)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = match run_id {
            Some(run) => stmt.query_map(params![limit, run], event_from_row)?,
            None => stmt.query_map(params![limit], event_from_row)?,
        };
        let mut events = rows.collect::<Result<Vec<_>, _>>()?;
        events.reverse();
        Ok(events)
    }

    /// Select the same tail window as the public event APIs. Charge the
    /// stored text before fetching any full row, in the same read snapshot.
    pub(crate) fn control_event_window(
        &self,
        run_id: Option<&str>,
        after_id: Option<i64>,
        limit: usize,
        budget: usize,
    ) -> Result<Vec<EventRecord>, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let ids = Self::control_event_ids(&tx, run_id, after_id, limit, budget)?;
        let mut row = tx.prepare(&format!("SELECT {EVENT_COLUMNS} FROM events WHERE id=?1"))?;
        ids.into_iter()
            .map(|id| row.query_row([id], event_from_row).map_err(Into::into))
            .collect()
    }

    /// Events with `id > after_id` (optionally scoped to one run),
    /// oldest first — the `events.tail --follow` cursor.
    pub fn list_events_after(
        &self,
        run_id: Option<&str>,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<EventRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {EVENT_COLUMNS} FROM events \
             WHERE id > ?1 AND (?2 IS NULL OR run_id = ?2) \
             ORDER BY id ASC LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![after_id, run_id, limit as i64], event_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod control_window_tests {
    use super::*;
    use crate::store::now_unix;

    #[test]
    fn escaped_payload_is_rejected_before_event_materialization_budget() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("events.db")).unwrap();
        let payload = serde_json::to_string(&"\"".repeat(5 * 1024 * 1024)).unwrap();
        assert!(serde_json::to_vec(&payload).unwrap().len() > 16 * 1024 * 1024);
        let event = NewEvent::new(None, "oversized", payload, "large", now_unix());
        db.enqueue_event(&event).unwrap();

        assert!(matches!(
            db.control_event_window(None, None, 200, 16 * 1024 * 1024),
            Err(SqliteStoreError::ResponseTooLarge)
        ));
    }

    #[test]
    fn bounded_event_window_preserves_run_filter_and_follow_cursor_order() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("event-window.db")).unwrap();
        let now = now_unix();
        let mut ids = Vec::new();
        for (run_id, key) in [
            (Some("run-a"), "a1"),
            (Some("run-b"), "b1"),
            (Some("run-a"), "a2"),
        ] {
            if let EnqueueResult::Inserted(id) = db
                .enqueue_event(&NewEvent::new(
                    run_id.map(str::to_owned),
                    "fixture",
                    "{}",
                    key,
                    now,
                ))
                .unwrap()
            {
                ids.push(id);
            }
        }
        assert_eq!(ids.len(), 3);

        let recent = db.control_event_window(None, None, 200, 16 * 1024).unwrap();
        assert_eq!(recent.iter().map(|event| event.id).collect::<Vec<_>>(), ids);

        let followed = db
            .control_event_window(Some("run-a"), Some(ids[0]), 200, 16 * 1024)
            .unwrap();
        assert_eq!(
            followed.iter().map(|event| event.id).collect::<Vec<_>>(),
            [ids[2]]
        );
    }
}

/// Event tallies by status (`status.events`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventStatusCounts {
    pub pending: i64,
    pub claimed: i64,
    pub done: i64,
    pub failed: i64,
    pub dead: i64,
}

fn daemon_state_truthy(value: Option<&str>) -> bool {
    matches!(value, Some("1") | Some("true"))
}

/// Top-level `"tenant"` string of an event payload, if the payload
/// parses as a JSON object carrying one. Fail-closed: anything else
/// is `None` (a conflict / contract error upstream, never a match).
fn payload_tenant(payload_json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(payload_json).ok()?;
    value.get("tenant")?.as_str().map(str::to_string)
}
