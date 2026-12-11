//! Thread-scope accounting (moved verbatim from store.rs, T00 Q5).

use super::errors::err;
use super::{now_unix, Db, SqliteStoreError, ThreadScope};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;

impl Db {
    pub(crate) fn ancestor_count(
        conn: &Connection,
        thread_id: &str,
    ) -> Result<i64, SqliteStoreError> {
        let mut count: i64 = 0;
        let mut current = thread_id.to_string();
        let mut visited: HashSet<String> = HashSet::new();
        loop {
            if !visited.insert(current.clone()) {
                break;
            }
            let parent = conn
                .query_row(
                    "SELECT parent_thread_id FROM threads WHERE thread_id=?1",
                    params![current],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(err)?
                .flatten();
            match parent {
                Some(p) => {
                    count += 1;
                    current = p;
                }
                None => break,
            }
        }
        Ok(count)
    }

    pub(crate) fn ensure_scope_row(
        conn: &Connection,
        thread_id: &str,
        role: &str,
    ) -> Result<(), SqliteStoreError> {
        let row = conn
            .query_row(
                "SELECT parent_thread_id, root_thread_id FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(err)?;
        let (parent, root, depth) = match row {
            Some((p, r)) => {
                let d = Self::ancestor_count(conn, thread_id)?;
                (p, Some(r), d)
            }
            None => (None, None, 0),
        };
        conn.execute(
            "INSERT OR IGNORE INTO thread_scopes (thread_id, parent_thread_id, root_thread_id, role, depth, spawned_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![thread_id, parent, root, role, depth, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn thread_parent(&self, thread_id: &str) -> Result<Option<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let v = conn
            .query_row(
                "SELECT parent_thread_id FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(err)?;
        Ok(v.flatten())
    }

    pub fn is_worker_thread(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        Ok(self.thread_parent(thread_id)?.is_some())
    }

    pub fn thread_scope(&self, thread_id: &str) -> Result<Option<ThreadScope>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT thread_id, parent_thread_id, root_thread_id, role, depth, rounds, total_tokens, tool_calls, spawned_at, stopped_reason FROM thread_scopes WHERE thread_id=?1",
                params![thread_id],
                |r| {
                    Ok(ThreadScope {
                        thread_id: r.get(0)?,
                        parent_thread_id: r.get(1)?,
                        root_thread_id: r.get(2)?,
                        role: r.get(3)?,
                        depth: r.get(4)?,
                        rounds: r.get::<_, i64>(5)?.max(0) as u64,
                        total_tokens: r.get::<_, i64>(6)?.max(0) as u64,
                        tool_calls: r.get::<_, i64>(7)?.max(0) as u64,
                        spawned_at: r.get(8)?,
                        stopped_reason: r.get(9)?,
                    })
                },
            )
            .optional()
            .map_err(err)?;
        Ok(row)
    }

    pub fn bump_tool_calls(&self, thread_id: &str) -> Result<u64, SqliteStoreError> {
        let conn = self.lock()?;
        Self::ensure_scope_row(&conn, thread_id, "worker")?;
        conn.execute(
            "UPDATE thread_scopes SET tool_calls=tool_calls+1 WHERE thread_id=?1",
            params![thread_id],
        )
        .map_err(err)?;
        let n: i64 = conn
            .query_row(
                "SELECT tool_calls FROM thread_scopes WHERE thread_id=?1",
                params![thread_id],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n.max(0) as u64)
    }

    pub fn add_child_usage(
        &self,
        thread_id: &str,
        rounds: u64,
        total_tokens: u64,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE thread_scopes SET rounds=rounds+?2, total_tokens=total_tokens+?3 WHERE thread_id=?1",
            params![
                thread_id,
                i64::try_from(rounds).unwrap_or(i64::MAX),
                i64::try_from(total_tokens).unwrap_or(i64::MAX)
            ],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Slice-5 deletion = tombstone (Q6): keep the `threads` row with
    /// `closed=1` + `deleted_at` so the parent's spawn resolution
    /// (`get_thread_parent_info`) still works, but purge this thread's
    /// messages/processed ids/compactions/subscriptions/choices/skill
    /// activations and tombstone its memory rows. Ancestors' and
    /// siblings' rows are untouched.
    pub fn purge_thread_scope(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(err)?;
        let now = now_unix();
        let n = tx
            .execute(
                "UPDATE threads SET closed=1, deleted_at=?2 WHERE thread_id=?1",
                params![thread_id, now],
            )
            .map_err(err)?;
        if n != 1 {
            return Ok(false);
        }
        for sql in [
            "DELETE FROM messages WHERE thread_id=?1",
            "DELETE FROM message_usage WHERE thread_id=?1",
            "DELETE FROM processed_ids WHERE thread_id=?1",
            "DELETE FROM compactions WHERE thread_id=?1",
            "DELETE FROM subscriptions WHERE thread_id=?1",
            "DELETE FROM pending_choices WHERE thread_id=?1",
            "DELETE FROM skill_activations WHERE thread_id=?1",
        ] {
            tx.execute(sql, params![thread_id]).map_err(err)?;
        }
        tx.execute(
            "UPDATE memory SET deleted_at=?2 WHERE scope_thread_id=?1 AND deleted_at IS NULL",
            params![thread_id, now],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(true)
    }

    // ---- skill registry + activations (P1 slice 6) ----
}
