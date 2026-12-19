use super::{configured_event_max_attempts, EnqueueResult, NewEvent, SqliteStoreError};
use rusqlite::{params, Connection};

pub(in crate::store) fn enqueue_event_on(
    conn: &Connection,
    ev: &NewEvent,
) -> Result<EnqueueResult, SqliteStoreError> {
    let n = conn.prepare_cached("INSERT OR IGNORE INTO events \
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
    Ok(if n == 1 {
        EnqueueResult::Inserted(conn.last_insert_rowid())
    } else {
        EnqueueResult::Duplicate
    })
}
