//! Usage accounting (moved verbatim from store.rs, T00 Q5).

use super::errors::err;
use super::{
    DayUsage, Db, ModelUsage, NewMessageUsage, SqliteStoreError, UsageTotals,
    MAX_PENDING_USAGE_PER_THREAD,
};
use rusqlite::params;
use std::collections::VecDeque;

impl Db {
    /// Persist one provider-reported usage row for the message at
    /// `(thread_id, ord)`. Called by `append_messages` (same transaction
    /// as the message insert) and directly by tests/callers that already
    /// know the `ord`.
    pub fn record_usage(
        &self,
        thread_id: &str,
        ord: i64,
        usage: &NewMessageUsage,
    ) -> Result<(), SqliteStoreError> {
        fn tok(v: Option<u64>) -> Option<i64> {
            v.map(|n| i64::try_from(n).unwrap_or(i64::MAX))
        }
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO message_usage (thread_id, ord, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_usd, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                thread_id,
                ord,
                usage.model,
                tok(usage.input_tokens),
                tok(usage.output_tokens),
                tok(usage.cache_read_tokens),
                tok(usage.cache_write_tokens),
                tok(usage.reasoning_tokens),
                usage.cost_usd,
                usage.created_at,
            ],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Queue usage captured at `StreamChunk::Final` for `thread_id`. The
    /// assistant message (and its `ord`) does not exist yet at that point;
    /// `append_messages` persists entries from the head of this FIFO inside
    /// the message transaction and consumes them only after commit.
    /// Best-effort by construction (in-memory); a process exit before the
    /// flush loses the pending entry together with the unflushed message.
    /// Bounded to `MAX_PENDING_USAGE_PER_THREAD` per thread: on overflow
    /// the oldest entry is dropped with a warning.
    pub fn queue_pending_usage(&self, thread_id: &str, usage: NewMessageUsage) {
        if let Ok(mut guard) = self.pending_usage.lock() {
            let queue = guard.entry(thread_id.to_string()).or_default();
            if queue.len() >= MAX_PENDING_USAGE_PER_THREAD {
                queue.pop_front();
                eprintln!(
                    "ember: pending usage queue full for thread {thread_id}; \
                     dropping oldest entry (cap {MAX_PENDING_USAGE_PER_THREAD})"
                );
            }
            queue.push_back(usage);
        }
    }

    /// Snapshot (clone) up to `max` head entries for `thread_id` WITHOUT
    /// removing them. `append_messages` uses these inside its transaction
    /// and calls `consume_pending_usage` only after a successful commit,
    /// so a failed append leaves the queue untouched and a retry pairs
    /// the same entries with the same messages.
    pub(crate) fn peek_pending_usage(
        &self,
        thread_id: &str,
        max: usize,
    ) -> VecDeque<NewMessageUsage> {
        let mut out = VecDeque::new();
        if max == 0 {
            return out;
        }
        if let Ok(guard) = self.pending_usage.lock() {
            if let Some(queue) = guard.get(thread_id) {
                out = queue.iter().take(max).cloned().collect();
            }
        }
        out
    }

    /// Remove up to `count` head entries for `thread_id` after the
    /// transaction that persisted them committed. Entries queued behind
    /// them (concurrent completions) are untouched.
    pub(crate) fn consume_pending_usage(&self, thread_id: &str, count: usize) {
        if count == 0 {
            return;
        }
        if let Ok(mut guard) = self.pending_usage.lock() {
            if let Some(queue) = guard.get_mut(thread_id) {
                for _ in 0..count {
                    if queue.pop_front().is_none() {
                        break;
                    }
                }
                if queue.is_empty() {
                    guard.remove(thread_id);
                }
            }
        }
    }

    fn usage_totals_where(
        &self,
        where_sql: &str,
        thread_id: Option<&str>,
    ) -> Result<UsageTotals, SqliteStoreError> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_write_tokens),0), COALESCE(SUM(reasoning_tokens),0), SUM(cost_usd) FROM message_usage {where_sql}"
        );
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<f64>>(6)?,
            ))
        };
        let row = match thread_id {
            Some(tid) => conn.query_row(&sql, params![tid], map_row),
            None => conn.query_row(&sql, [], map_row),
        }
        .map_err(err)?;
        Ok(UsageTotals {
            api_calls: row.0,
            input_tokens: row.1,
            output_tokens: row.2,
            cache_read_tokens: row.3,
            cache_write_tokens: row.4,
            reasoning_tokens: row.5,
            cost_usd: row.6,
        })
    }

    /// Global usage sums over all recorded calls. Historical messages
    /// recorded before usage persistence have no rows and contribute 0.
    pub fn usage_totals(&self) -> Result<UsageTotals, SqliteStoreError> {
        self.usage_totals_where("", None)
    }

    /// Usage sums for one thread.
    pub fn usage_for_thread(&self, thread_id: &str) -> Result<UsageTotals, SqliteStoreError> {
        self.usage_totals_where("WHERE thread_id=?1", Some(thread_id))
    }

    /// Per-model usage sums (all calls), busiest first.
    pub fn usage_by_model(&self) -> Result<Vec<ModelUsage>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(model,''), COUNT(*), COUNT(DISTINCT thread_id), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_write_tokens),0), COALESCE(SUM(reasoning_tokens),0), SUM(cost_usd) FROM message_usage GROUP BY model ORDER BY COALESCE(SUM(input_tokens),0)+COALESCE(SUM(output_tokens),0) DESC, model ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ModelUsage {
                    model: r.get(0)?,
                    api_calls: r.get(1)?,
                    sessions: r.get(2)?,
                    input_tokens: r.get(3)?,
                    output_tokens: r.get(4)?,
                    cache_read_tokens: r.get(5)?,
                    cache_write_tokens: r.get(6)?,
                    reasoning_tokens: r.get(7)?,
                    cost_usd: r.get(8)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// Per-day usage buckets (epoch day) for calls at or after `since`
    /// (epoch seconds).
    pub fn usage_by_day(&self, since: f64) -> Result<Vec<DayUsage>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT CAST(created_at/86400.0 AS INTEGER), COUNT(*), COUNT(DISTINCT thread_id), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_write_tokens),0), COALESCE(SUM(reasoning_tokens),0), SUM(cost_usd) FROM message_usage WHERE created_at>=?1 GROUP BY 1 ORDER BY 1 ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![since], |r| {
                Ok(DayUsage {
                    day: r.get(0)?,
                    api_calls: r.get(1)?,
                    sessions: r.get(2)?,
                    input_tokens: r.get(3)?,
                    output_tokens: r.get(4)?,
                    cache_read_tokens: r.get(5)?,
                    cache_write_tokens: r.get(6)?,
                    reasoning_tokens: r.get(7)?,
                    cost_usd: r.get(8)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }
}
