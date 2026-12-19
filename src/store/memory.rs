//! Scoped memory (moved verbatim from store.rs, T00 Q5).

use super::{now_unix, Db, MemoryRow, SqliteStoreError};
use rusqlite::{params, Connection, OptionalExtension};

impl Db {
    /// Insert or append one memory fact in `scope_thread_id`'s scope.
    /// Append-only (P1 review @7d7434b): every write is a fresh row with
    /// a new id, so a post-spawn update carries an id above every
    /// already-spawned child's cutoff and cannot leak into its recall
    /// (the child keeps seeing the pre-spawn row); recall resolves
    /// duplicate keys newest-first. Recall itself is gated by the
    /// thread tombstone: a purged thread recalls nothing even if a row
    /// is later written for its scope.
    pub fn upsert_memory(
        &self,
        root_thread_id: &str,
        scope_thread_id: &str,
        key: &str,
        value: &str,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at, deleted_at) VALUES (?1,?2,?3,?4,?5,NULL)",
            params![root_thread_id, scope_thread_id, key, value, now_unix()],
        )
        ?;
        Ok(conn.last_insert_rowid())
    }

    /// Scoped recall for `thread_id`: its own live memory rows plus
    /// ancestors' rows written before the spawn cutoff on each link of
    /// the chain (an inherit child sees up to its spawn point, exactly
    /// like history). A fresh-context thread (or a fresh ancestor)
    /// severs everything above it. A tombstoned thread recalls nothing.
    /// Closest scope wins on duplicate keys; newest row wins within a
    /// scope (writes are append-only, so a scope may hold several rows
    /// per key; the spawn cutoff selects the newest at/under it).
    pub fn recall_memory(&self, thread_id: &str) -> Result<Vec<MemoryRow>, SqliteStoreError> {
        let conn = self.lock()?;
        Self::recall_memory_on_connection(&conn, thread_id)
    }

    pub(crate) fn recall_memory_on_connection(
        conn: &Connection,
        thread_id: &str,
    ) -> Result<Vec<MemoryRow>, SqliteStoreError> {
        let row = conn
            .query_row(
                "SELECT root_thread_id, parent_thread_id, fresh_context, spawn_memory_seq, deleted_at FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .optional()
            ?;
        let Some((root, parent, fresh, link_seq, deleted_at)) = row else {
            // Unknown thread: only rows scoped to itself (its own root).
            let rows = Self::live_memory_rows(conn, thread_id, thread_id)?;
            return Ok(rows);
        };
        if deleted_at.is_some() {
            return Ok(Vec::new());
        }
        let visible = ancestor_visibility(conn, thread_id, parent, fresh, link_seq)?;
        let all = root_memory_rows(conn, &root)?;
        Ok(closest_scope_wins(&all, &visible))
    }

    fn live_memory_rows(
        conn: &Connection,
        root_thread_id: &str,
        scope_thread_id: &str,
    ) -> Result<Vec<MemoryRow>, SqliteStoreError> {
        let mut stmt = conn
            .prepare(
                "SELECT id, root_thread_id, scope_thread_id, key, value, created_at FROM memory WHERE root_thread_id=?1 AND scope_thread_id=?2 AND deleted_at IS NULL ORDER BY id DESC",
            )
            ?;
        let rows = stmt.query_map(params![root_thread_id, scope_thread_id], |r| {
            Ok(MemoryRow {
                id: r.get(0)?,
                root_thread_id: r.get(1)?,
                scope_thread_id: r.get(2)?,
                key: r.get(3)?,
                value: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let row = row?;
            // Append-only writes: newest row per key wins (id DESC).
            if !out.iter().any(|o: &MemoryRow| o.key == row.key) {
                out.push(row);
            }
        }
        Ok(out)
    }
}

/// Visibility chain for scoped recall: `(scope_thread_id, max
/// memory id visible from it)` for the thread itself plus each
/// ancestor up to (not past) a fresh-context link. Extracted
/// verbatim from `recall_memory`.
fn ancestor_visibility(
    conn: &Connection,
    thread_id: &str,
    mut parent: Option<String>,
    fresh: i64,
    link_seq: i64,
) -> Result<Vec<(String, i64)>, SqliteStoreError> {
    let mut visible: Vec<(String, i64)> = vec![(thread_id.to_string(), i64::MAX)];
    let mut current_link_seq = link_seq;
    let mut current_fresh = fresh != 0;
    let mut guard = 0usize;
    while !current_fresh {
        let Some(p) = parent.clone() else { break };
        guard += 1;
        if guard > 10_000 {
            break;
        }
        visible.push((p.clone(), current_link_seq));
        let prow = conn
            .query_row(
                "SELECT parent_thread_id, fresh_context FROM threads WHERE thread_id=?1",
                params![p],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        match prow {
            Some((pparent, pfresh)) => {
                parent = pparent;
                current_fresh = pfresh != 0;
            }
            None => break,
        }
        // The next link up uses the spawn cutoff recorded on the
        // parent node itself.
        let pseq: Option<i64> = conn
            .query_row(
                "SELECT spawn_memory_seq FROM threads WHERE thread_id=?1",
                params![p],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        current_link_seq = current_link_seq.min(pseq.unwrap_or(0));
    }
    Ok(visible)
}

/// All live memory rows for one root, newest first. Extracted
/// verbatim from `recall_memory`.
fn root_memory_rows(conn: &Connection, root: &str) -> Result<Vec<MemoryRow>, SqliteStoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, root_thread_id, scope_thread_id, key, value, created_at FROM memory WHERE root_thread_id=?1 AND deleted_at IS NULL ORDER BY id DESC",
        )
        ?;
    let rows = stmt.query_map(params![root], |r| {
        Ok(MemoryRow {
            id: r.get(0)?,
            root_thread_id: r.get(1)?,
            scope_thread_id: r.get(2)?,
            key: r.get(3)?,
            value: r.get(4)?,
            created_at: r.get(5)?,
        })
    })?;
    let mut all: Vec<MemoryRow> = Vec::new();
    for row in rows {
        all.push(row?);
    }
    Ok(all)
}

/// Closest scope first (`visible[0]` is the thread itself), then
/// newest id first; first row per key wins. Extracted verbatim
/// from `recall_memory`.
fn closest_scope_wins(all: &[MemoryRow], visible: &[(String, i64)]) -> Vec<MemoryRow> {
    let mut out: Vec<MemoryRow> = Vec::new();
    for (scope, cutoff) in visible {
        for row in all
            .iter()
            .filter(|r| &r.scope_thread_id == scope && r.id <= *cutoff)
        {
            if !out.iter().any(|o: &MemoryRow| o.key == row.key) {
                out.push(row.clone());
            }
        }
    }
    out
}
