//! Thread listing/lifecycle (moved verbatim from store.rs, T00 Q5).

use super::errors::err;
use super::{Db, SqliteStoreError, ThreadSummary};
use rusqlite::{params, OptionalExtension};

impl Db {
    /// Root-thread summaries for the TUI `/sessions` overlay: every
    /// non-tombstoned root (no parent, not a compaction child), most
    /// recently active first (by max messages rowid).
    pub fn list_root_threads(&self) -> Result<Vec<ThreadSummary>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT t.thread_id, COUNT(m.ord), MAX(m.rowid), \
                 (SELECT message_json FROM messages WHERE thread_id=t.thread_id ORDER BY ord ASC LIMIT 1) \
                 FROM threads t LEFT JOIN messages m ON m.thread_id=t.thread_id \
                 WHERE t.parent_thread_id IS NULL AND t.deleted_at IS NULL AND t.is_compaction=0 \
                 GROUP BY t.thread_id ORDER BY COALESCE(MAX(m.rowid),0) DESC, t.thread_id ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ThreadSummary {
                    thread_id: r.get(0)?,
                    msg_count: r.get(1)?,
                    last_rowid: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    first_message_json: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    pub fn open_children_of_root(
        &self,
        root_thread_id: &str,
    ) -> Result<Vec<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT thread_id FROM threads WHERE root_thread_id=?1 AND parent_thread_id IS NOT NULL AND closed=0 AND deleted_at IS NULL ORDER BY spawn_message_order ASC, rowid ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![root_thread_id], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// Closed children of `root_thread_id` as `(thread_id, parent_thread_id)`
    /// pairs, in spawn order. Used by startup reconciliation to find
    /// children whose genuine report may have been lost with the previous
    /// process (closed=1 but no report in the parent's history, T6).
    /// Tombstoned (purged) children are excluded: slice-5 deletion is
    /// final and must not resurrect a report on restart.
    pub fn closed_children_of_root(
        &self,
        root_thread_id: &str,
    ) -> Result<Vec<(String, String)>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, parent_thread_id FROM threads WHERE root_thread_id=?1 AND parent_thread_id IS NOT NULL AND closed=1 AND deleted_at IS NULL ORDER BY spawn_message_order ASC, rowid ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![root_thread_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// True when `parent_thread_id`'s persisted history already carries a
    /// report for `child_thread_id` — either the genuine close report
    /// ("Child thread with ID <id> has shut down. Report from child
    /// thread: ...") or Ember's synthesized stop report ("... was
    /// stopped by Ember ..."). Startup reconciliation uses this to stay
    /// exactly-once: a delivered report is never re-synthesized.
    pub fn parent_report_delivered(
        &self,
        parent_thread_id: &str,
        child_thread_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let genuine = format!("Child thread with ID {child_thread_id} has shut down");
        let stopped = format!("Child thread with ID {child_thread_id} was stopped by Ember");
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE thread_id=?1 AND (message_json LIKE ?2 OR message_json LIKE ?3)",
                params![
                    parent_thread_id,
                    format!("%{genuine}%"),
                    format!("%{stopped}%")
                ],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n > 0)
    }

    pub fn record_stop(&self, thread_id: &str, reason: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE thread_scopes SET stopped_reason=?2 WHERE thread_id=?1 AND stopped_reason IS NULL",
                params![thread_id, reason],
            )
            .map_err(err)?;
        Ok(n == 1)
    }

    pub fn close_thread_if_open(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE threads SET closed=1 WHERE thread_id=?1 AND closed=0",
                params![thread_id],
            )
            .map_err(err)?;
        Ok(n == 1)
    }

    // ---- scoped memory (Ember-owned, P1 slice 5) ----

    pub fn thread_exists_row(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n > 0)
    }

    pub fn thread_root(&self, thread_id: &str) -> Result<Option<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let v = conn
            .query_row(
                "SELECT root_thread_id FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(err)?;
        Ok(v.flatten())
    }

    pub fn is_thread_deleted(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let v = conn
            .query_row(
                "SELECT deleted_at FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(err)?;
        Ok(v.flatten().is_some())
    }
}
