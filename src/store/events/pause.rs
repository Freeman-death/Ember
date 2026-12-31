//! Workflow runs own their pause state. Older turn IDs use daemon_state.
use super::{Db, SqliteStoreError};
use crate::store::now_unix;
use rusqlite::{params, OptionalExtension, TransactionBehavior};

impl Db {
    /// Return the resulting pause state for workflows so the socket won't interrupt an unrelated
    /// legacy turn. Choose the backing store and write under one lock.
    pub(crate) fn apply_run_pause(
        &self,
        run_id: &str,
        paused: bool,
    ) -> Result<Option<bool>, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status = tx
            .query_row("SELECT status FROM runs WHERE run_id=?1", [run_id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?;
        let now = now_unix();
        match status.as_deref() {
            None => {
                tx.execute(
                    "INSERT INTO daemon_state(key,value) VALUES (?1,?2)
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![
                        format!("run_paused:{run_id}"),
                        if paused { "1" } else { "0" }
                    ],
                )?;
            }
            Some("running" | "waiting_input" | "paused") => {
                if Self::legacy_workflow_on(&tx, run_id)? {
                    return Err(SqliteStoreError::Database {
                        operation: "set workflow pause",
                        kind: "legacy workflow is read-only",
                    });
                }
                tx.execute(
                    "UPDATE runs SET updated_at=?2, status=CASE WHEN ?3 THEN 'paused'
                     WHEN EXISTS (SELECT 1 FROM node_runs WHERE run_id=?1 AND status='awaiting_continue')
                     THEN 'waiting_input' ELSE 'running' END WHERE run_id=?1",
                    params![run_id, now, paused],
                )?;
            }
            Some(_) => {
                return Err(SqliteStoreError::Database {
                    operation: "set workflow pause",
                    kind: "invalid run status",
                })
            }
        }
        let workflow_pause = match status {
            None => None,
            Some(_) if paused => Some(true),
            Some(_) => Some(
                crate::store::runs::refresh_run_budget(&tx, run_id, now).map_err(|_| {
                    SqliteStoreError::Database {
                        operation: "resume workflow",
                        kind: "budget refresh failed",
                    }
                })?,
            ),
        };
        tx.commit()?;
        if !paused && workflow_pause != Some(true) {
            self.event_ready.notify_one();
        }
        Ok(workflow_pause)
    }
}
