//! One-release P2 adapter. Only the submitting process holds the operands.
//! An expired event is never sufficient authority to replay shell or file I/O.
use super::events::enqueue_event_on;
use super::{Db, EnqueueResult, NewEvent, SqliteStoreError};
use crate::store::now_unix;
use rusqlite::{params, TransactionBehavior};
use uuid::Uuid;

const INVALID: SqliteStoreError = SqliteStoreError::Database {
    operation: "legacy workflow command",
    kind: "invalid claim",
};

impl Db {
    /// Atomically queue and reserve this specific event, even with a daemon
    /// polling the same DB. Never hold a SQLite lock during the operation.
    pub fn dispatch_legacy_command<T, E>(
        &self,
        verb: &str,
        run: &str,
        handle: impl FnOnce(&str, &str) -> Result<T, E>,
    ) -> Result<Result<T, E>, SqliteStoreError> {
        if !matches!(
            verb,
            "create"
                | "snapshot"
                | "test"
                | "review"
                | "approve"
                | "promote"
                | "preview"
                | "external"
                | "status"
                | "verify-staging"
        ) {
            return Err(INVALID);
        }
        let run = if verb == "create" {
            Uuid::new_v4().to_string()
        } else {
            run.to_owned()
        };
        let now = now_unix();
        let mut ev = NewEvent::new(
            Some(run.clone()),
            "user.command",
            serde_json::json!({"legacy_workflow":verb}).to_string(),
            format!("legacy-workflow:{}", Uuid::new_v4()),
            now,
        );
        ev.max_attempts = Some(1);
        let (claim, command) = {
            let mut conn = self.lock()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let EnqueueResult::Inserted(id) = enqueue_event_on(&tx, &ev)? else {
                return Err(INVALID);
            };
            let command: String = tx.query_row(
                "UPDATE events SET status='claimed',claimed_at=?2,lease_until=?3
                 WHERE id=?1 AND status='pending' AND run_id=?4 AND payload_json=?5
                 RETURNING json_extract(payload_json,'$.legacy_workflow')",
                params![id, now, now.saturating_add(86400), run, ev.payload_json],
                |r| r.get(0),
            )?;
            let claim = super::EventClaim::issue(&tx, id)?;
            tx.commit()?;
            (claim, command)
        };
        let result = handle(&command, &run);
        let settled = if result.is_ok() {
            self.complete_event(claim, now_unix())?
        } else {
            self.fail_event(claim, "legacy_workflow_failed")?
        };
        if !settled {
            return Err(INVALID);
        }
        Ok(result)
    }
}
