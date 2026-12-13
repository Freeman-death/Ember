//! Preflight for persisted data used to build socket session snapshots.

use super::{Db, SqliteStoreError};
use rusqlite::Connection;

impl Db {
    /// Charge input bytes in SQLite before the overlay and context readers
    /// copy rows into Rust. This work budget includes the raw sources of
    /// derived titles and measurements, separately from the wire budget.
    pub(crate) fn check_snapshot_sources(
        &self,
        thread_id: &str,
        remaining: usize,
    ) -> Result<(), SqliteStoreError> {
        // Snapshot values are serialized into a JSON string field. Each
        // source byte can expand to six escaped bytes (for example, a
        // control character), so preflight against that worst case before
        // any of the source readers materialize whole collections.
        let mut remaining = remaining / 6;
        let conn = self.lock()?;
        charge(&conn, ROOT_SUMMARIES, [], &mut remaining)?;
        charge(&conn, SCOPED_MEMORY, [thread_id], &mut remaining)?;
        charge(&conn, SKILLS, [], &mut remaining)?;
        charge(&conn, ACTIVATIONS, [thread_id], &mut remaining)?;
        charge(&conn, CONTEXT_MESSAGES, [thread_id], &mut remaining)?;
        charge(&conn, COMPACTIONS, [thread_id], &mut remaining)?;
        charge(&conn, USAGE_MODELS, [], &mut remaining)
    }
}

fn charge(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    remaining: &mut usize,
) -> Result<(), SqliteStoreError> {
    let size = usize::try_from(conn.query_row(sql, params, |row| row.get::<_, i64>(0))?)
        .map_err(|_| SqliteStoreError::ResponseTooLarge)?;
    *remaining = remaining
        .checked_sub(size)
        .ok_or(SqliteStoreError::ResponseTooLarge)?;
    Ok(())
}

// Cast text to BLOB so SQLite reports bytes independent of UTF-8
// character width. Include a fixed charge per row to cover collections
// even when persisted strings are empty. Only scalar sizes cross into Rust.
const ROOT_SUMMARIES: &str = "
    SELECT coalesce(sum(64 + length(CAST(t.thread_id AS BLOB)) + coalesce(
        (SELECT length(CAST(message_json AS BLOB)) FROM messages
         WHERE thread_id=t.thread_id ORDER BY ord ASC LIMIT 1), 0)), 0)
    FROM threads t
    WHERE t.parent_thread_id IS NULL AND t.deleted_at IS NULL AND t.is_compaction=0";

const SCOPED_MEMORY: &str = "
    SELECT coalesce(sum(64 + length(CAST(scope_thread_id AS BLOB)) +
        length(CAST(key AS BLOB)) + length(CAST(value AS BLOB))), 0)
    FROM memory WHERE deleted_at IS NULL AND root_thread_id=coalesce(
        (SELECT root_thread_id FROM threads WHERE thread_id=?1), ?1)";

const SKILLS: &str = "
    SELECT coalesce(sum(64 + length(CAST(name AS BLOB)) +
        length(CAST(path AS BLOB)) + length(CAST(description AS BLOB)) +
        length(CAST(body_hash AS BLOB))), 0)
    FROM skills";

const ACTIVATIONS: &str = "
    SELECT coalesce(sum(64 + length(CAST(skill_name AS BLOB)) +
        length(CAST(path AS BLOB)) + length(CAST(body_hash AS BLOB))), 0)
    FROM skill_activations WHERE thread_id=?1";

const CONTEXT_MESSAGES: &str = "
    SELECT coalesce(sum(64 + length(CAST(message_json AS BLOB))), 0)
    FROM messages WHERE thread_id=?1";

const COMPACTIONS: &str = "
    SELECT coalesce(sum(64 + length(CAST(summary AS BLOB))), 0)
    FROM compactions WHERE thread_id=?1";

const USAGE_MODELS: &str = "
    SELECT coalesce(sum(64 + coalesce(length(CAST(model AS BLOB)), 0)), 0)
    FROM (SELECT DISTINCT model FROM message_usage)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_source_preflight_rejects_large_persisted_memory() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("snapshot.db")).unwrap();
        db.upsert_memory("root", "root", "large", &"x".repeat(4096))
            .unwrap();

        assert!(matches!(
            db.check_snapshot_sources("root", 1024),
            Err(SqliteStoreError::ResponseTooLarge)
        ));
    }
}
