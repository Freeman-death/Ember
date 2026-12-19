//! Thread listing/lifecycle (moved verbatim from store.rs, T00 Q5).

use super::{Db, SqliteStoreError, ThreadSummary};
use infinity_agent_core::message::InfinityMessage;
use rusqlite::{params, OptionalExtension};
use std::collections::{hash_map::Entry, HashMap, HashSet};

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
                 AND NOT EXISTS (SELECT 1 FROM thread_scopes s WHERE s.thread_id=t.thread_id AND s.run_id IS NOT NULL) \
                 GROUP BY t.thread_id ORDER BY COALESCE(MAX(m.rowid),0) DESC, t.thread_id ASC",
            )
            ?;
        let rows = stmt.query_map([], |r| {
            Ok(ThreadSummary {
                thread_id: r.get(0)?,
                msg_count: r.get(1)?,
                last_rowid: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                first_message_json: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn is_selectable_root(&self, id: &str) -> Result<bool, SqliteStoreError> {
        Ok(self.lock()?.query_row(
            "SELECT EXISTS (SELECT 1 FROM threads WHERE thread_id = ?1
             AND parent_thread_id IS NULL AND root_thread_id = thread_id
             AND deleted_at IS NULL AND is_compaction = 0
             AND NOT EXISTS (SELECT 1 FROM thread_scopes s WHERE s.thread_id=?1 AND s.run_id IS NOT NULL))",
            [id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn recent_thread_messages(
        &self,
        id: &str,
    ) -> Result<Vec<InfinityMessage>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT message_json FROM (
                 SELECT message_json, ord FROM messages
                 WHERE thread_id = ?1 AND json_extract(message_json, '$.kind') IN ('user','assistant')
                 ORDER BY ord DESC LIMIT 64
             ) ORDER BY ord",
        )?;
        let rows = stmt.query_map([id], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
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
            ?;
        let rows = stmt.query_map(params![root_thread_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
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
            ?;
        let rows = stmt.query_map(params![root_thread_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Filter a closed-child snapshot against persisted report history,
    /// retaining spawn order and reading each parent history once.
    pub(crate) fn closed_children_missing_report(
        &self,
        closed: Vec<(String, String)>,
    ) -> Result<Vec<(String, String)>, SqliteStoreError> {
        let mut deliveries = HashMap::new();
        let mut missing = Vec::new();
        for (child_id, parent_id) in closed {
            let children = match deliveries.entry(parent_id.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(self.parent_report_children(&parent_id)?),
            };
            if !children.contains(&child_id) {
                missing.push((child_id, parent_id));
            }
        }
        Ok(missing)
    }

    /// True when the parent's persisted history carries a report for this child.
    pub fn parent_report_delivered(
        &self,
        parent_thread_id: &str,
        child_thread_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        Ok(self
            .parent_report_children(parent_thread_id)?
            .contains(child_thread_id))
    }

    fn parent_report_children(
        &self,
        parent_thread_id: &str,
    ) -> Result<HashSet<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare("SELECT dedup_id, message_json FROM messages WHERE thread_id=?1")?;
        let mut rows = stmt.query(params![parent_thread_id])?;
        let mut children = HashSet::new();
        while let Some(row) = rows.next()? {
            let json: String = row.get(1)?;
            match serde_json::from_str::<InfinityMessage>(&json)? {
                InfinityMessage::SubscriptionEvent {
                    child_thread_id: Some(child_id),
                    ..
                } => {
                    children.insert(child_id.as_str().to_owned());
                }
                InfinityMessage::ToolResult { result, .. }
                    if result.id.is_empty() && result.call_id.is_none() =>
                {
                    // Ember's untagged fallback has no associated call.
                    // Ordinary results can use their tool call ID for dedup.
                    let dedup_id: String = row.get(0)?;
                    if let Some(child_id) = dedup_id
                        .strip_prefix("stop-")
                        .or_else(|| dedup_id.strip_prefix("restart-report-"))
                    {
                        children.insert(child_id.to_owned());
                    }
                }
                _ => {}
            }
        }
        Ok(children)
    }

    pub fn record_stop(&self, thread_id: &str, reason: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE thread_scopes SET stopped_reason=?2 WHERE thread_id=?1 AND stopped_reason IS NULL",
                params![thread_id, reason],
            )
            ?;
        Ok(n == 1)
    }

    pub fn close_thread_if_open(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE threads SET closed=1 WHERE thread_id=?1 AND closed=0",
            params![thread_id],
        )?;
        Ok(n == 1)
    }

    // ---- scoped memory (Ember-owned, P1 slice 5) ----

    pub fn thread_exists_row(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM threads WHERE thread_id=?1",
            params![thread_id],
            |r| r.get(0),
        )?;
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
            .optional()?;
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
            .optional()?;
        Ok(v.flatten().is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinity_provider_protocol::message::{ToolResult, UserContent};
    use infinity_provider_protocol::Message;
    use std::time::Instant;

    #[test]
    fn closed_report_scan_matches_legacy_replay_ids_across_large_history() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("reports.db")).unwrap();
        let closed: Vec<_> = (0..100)
            .map(|i| (format!("child-{i}"), "parent".to_owned()))
            .collect();
        let quoted = InfinityMessage::from_message(Message::user(format!(
            "Child thread with ID child-0 has shut down {}",
            "x".repeat(512)
        )));
        let legacy = InfinityMessage::from_message(Message::User {
            content: vec![UserContent::ToolResult(ToolResult {
                id: String::new(),
                call_id: None,
                content: Vec::new(),
            })],
        });
        let ordinary = InfinityMessage::from_message(Message::User {
            content: vec![UserContent::ToolResult(ToolResult {
                id: "ordinary-call".to_owned(),
                call_id: Some("provider-call".to_owned()),
                content: Vec::new(),
            })],
        });
        let ordinary_json = serde_json::to_string(&ordinary).unwrap();
        let quoted_json = serde_json::to_string(&quoted).unwrap();
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        let conn = db.lock().unwrap();
        conn.execute(
            "WITH RECURSIVE seq(n) AS (
                VALUES (0) UNION ALL SELECT n + 1 FROM seq WHERE n < 9996
             )
             INSERT INTO messages (thread_id, ord, dedup_id, message_json)
             SELECT 'parent', n, 'quote-' || n, ?1 FROM seq",
            [&quoted_json],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (thread_id, ord, dedup_id, message_json) VALUES
             ('parent', 9997, 'stop-child-0', ?2),
             ('parent', 9998, 'stop-child-1', ?1),
             ('parent', 9999, 'restart-report-child-2', ?1),
             ('other-parent', 0, 'restart-report-child-0', ?1)",
            [&legacy_json, &ordinary_json],
        )
        .unwrap();
        drop(conn);

        let start = Instant::now();
        let missing = db.closed_children_missing_report(closed.clone()).unwrap();
        eprintln!(
            "100 closed children, 10,000 parent messages: {:?}",
            start.elapsed()
        );
        assert_eq!(missing, [&closed[..1], &closed[3..]].concat());
    }
}
