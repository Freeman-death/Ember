//! The isolated agent worker waits without holding SQLite or the dispatcher.
//! Persist the exact call before notifying the owner. A lost worker cannot
//! replay a decision, even if a provider reuses a tool call ID.
use super::{Approver, Decision};
use crate::store::{now_unix, Db, SqliteStoreError};
use rusqlite::{params, TransactionBehavior};
use serde_json::{json, Value};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

static SIGNAL: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());
const LIVE: &str =
    "SELECT EXISTS(SELECT 1 FROM live_agent_calls WHERE thread_id=?1 AND deadline>?2)";
pub struct WorkflowApprover {
    db: Db,
}
impl WorkflowApprover {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    fn request(
        &self,
        tool: &str,
        summary: &str,
        thread: &str,
        call: &str,
    ) -> Result<Decision, SqliteStoreError> {
        if call.is_empty() || summary.len() > 4096 || !matches!(tool, "write" | "edit") {
            return Ok(Decision::Deny);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let start = Instant::now();
        let inserted = self.db.lock()?.execute(
            &format!(
                "INSERT INTO agent_call_approvals
            (thread_id,created_at,request_id,tool,summary,call_id)
            SELECT ?1,?2,?3,?4,?5,?6 WHERE ({LIVE})"
            ),
            params![thread, now_unix(), id, tool, summary, call],
        )?;
        if inserted != 1 {
            return Ok(Decision::Deny);
        }
        loop {
            let timeout = start.elapsed() >= Duration::from_secs(300);
            if let Some(decision) = self.consume(&id, thread, timeout)? {
                return Ok(decision);
            }
            let Ok(guard) = SIGNAL.0.lock() else {
                return Ok(Decision::Deny);
            };
            if SIGNAL
                .1
                .wait_timeout(guard, Duration::from_secs(1))
                .is_err()
            {
                return Ok(Decision::Deny);
            }
        }
    }

    fn consume(
        &self,
        id: &str,
        thread: &str,
        timeout: bool,
    ) -> Result<Option<Decision>, SqliteStoreError> {
        let mut conn = self.db.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let now = now_unix();
        let live: bool = tx.query_row(LIVE, params![thread, now], |r| r.get(0))?;
        let decision: Option<bool> = tx.query_row(
            "SELECT decision FROM agent_call_approvals
            WHERE request_id=?1 AND consumed_at IS NULL",
            [id],
            |r| r.get(0),
        )?;
        if decision.is_none() && live && !timeout {
            return Ok(None);
        }
        let consumed = tx.execute(
            "UPDATE agent_call_approvals SET consumed_at=?2
             WHERE request_id=?1 AND thread_id=?3 AND consumed_at IS NULL",
            params![id, now, thread],
        )?;
        if consumed != 1 {
            return Ok(Some(Decision::Deny));
        }
        tx.commit()?;
        Ok(Some(if live && !timeout && decision == Some(true) {
            Decision::Allow
        } else {
            Decision::Deny
        }))
    }
}
impl Approver for WorkflowApprover {
    fn approve(&self, _: &str, _: &str) -> Decision {
        Decision::Deny
    }
    fn approve_bound(&self, tool: &str, summary: &str, thread: &str, call: &str) -> Decision {
        self.request(tool, summary, thread, call)
            .unwrap_or(Decision::Deny)
    }
}

impl Db {
    pub(crate) fn pending_workflow_approvals(&self) -> Result<Value, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT a.request_id,a.thread_id,a.tool,a.summary,a.call_id,
            s.run_id,s.node_key FROM agent_call_approvals a JOIN live_agent_calls s USING(thread_id)
            WHERE a.decision IS NULL AND a.consumed_at IS NULL AND a.created_at>?1-300
            AND s.deadline>?1 ORDER BY a.created_at LIMIT 8",
        )?;
        let rows = stmt.query_map([now_unix()], |r| {
            let get = |i| r.get::<_, String>(i);
            Ok(
                json!({"taint":"workflow brief may contain external or upstream model text","request_id":get(0)?,"thread_id":get(1)?,"tool":get(2)?,"summary":get(3)?,
                "call_id":get(4)?,"run_id":get(5)?,"node_key":get(6)?}),
            )
        })?;
        Ok(Value::Array(rows.collect::<Result<_, _>>()?))
    }
    pub(crate) fn decide_workflow_approval(
        &self,
        id: &str,
        allow: bool,
    ) -> Result<bool, SqliteStoreError> {
        let changed=self.lock()?.execute("UPDATE agent_call_approvals SET decision=?2,decided_at=?3
            WHERE request_id=?1 AND decision IS NULL AND consumed_at IS NULL AND created_at>?3-300
            AND EXISTS(SELECT 1 FROM live_agent_calls s WHERE s.thread_id=agent_call_approvals.thread_id AND s.deadline>?3)",params![id,allow,now_unix()])?;
        if changed == 1 {
            SIGNAL.1.notify_all();
        }
        Ok(changed == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn active_attempt() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("approval.db")).unwrap();
        db.lock().unwrap().execute_batch("
        INSERT INTO runs(run_id,def_id,def_version,status,created_by,created_at,updated_at)
        VALUES('r','legacy-app',1,'running','owner',1,1);
        INSERT INTO node_runs(run_id,def_id,def_version,node_key,attempt,status,thread_id,role,role_version)
        SELECT 'r','legacy-app',1,node_key,1,'running','t','engineer',1
        FROM workflow_nodes WHERE def_id='legacy-app' AND version=1 LIMIT 1;
        INSERT INTO thread_scopes(thread_id,role,agent_role,agent_role_version,run_id,node_key,branch_id,attempt)
        SELECT 't','root',role,role_version,run_id,node_key,branch_id,attempt FROM node_runs;
        INSERT INTO workflow_agent_jobs(run_id,node_key,branch_id,attempt,state,deadline,brief)
        SELECT run_id,node_key,branch_id,attempt,'started',unixepoch()+20,'test' FROM node_runs;
        ").unwrap();
        (dir, db)
    }

    #[test]
    fn failed_call_record_or_consumption_denies_and_cannot_replay() {
        let (dir, db) = active_attempt();
        let broker = WorkflowApprover::new(db.clone());
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_request BEFORE INSERT ON agent_call_approvals
             BEGIN SELECT RAISE(ABORT, 'private-marker'); END;",
            )
            .unwrap();
        assert_eq!(
            broker.approve_bound("write", "x", "t", "call"),
            Decision::Deny
        );
        assert!(db
            .pending_workflow_approvals()
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty());
        db.lock()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER fail_request;
             CREATE TRIGGER synthetic_allow AFTER INSERT ON agent_call_approvals
             BEGIN UPDATE agent_call_approvals SET decision=1,decided_at=unixepoch()
             WHERE request_id=NEW.request_id; END;
             CREATE TRIGGER fail_consume BEFORE UPDATE OF consumed_at ON agent_call_approvals
             BEGIN SELECT RAISE(ABORT, 'private-marker'); END;",
            )
            .unwrap();
        assert_eq!(
            broker.approve_bound("write", "x", "t", "call"),
            Decision::Deny
        );
        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_consume;")
            .unwrap();
        drop(broker);
        drop(db);
        let db = Db::open(&dir.path().join("approval.db")).unwrap();
        let state: (String, String, bool, Option<i64>) = db
            .lock()
            .unwrap()
            .query_row(
                "SELECT tool, summary, decision, consumed_at FROM agent_call_approvals
             WHERE thread_id='t' AND call_id='call'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(state, ("write".into(), "x".into(), true, None));
        let broker = WorkflowApprover::new(db);
        assert_eq!(
            broker.approve_bound("write", "x", "t", "call"),
            Decision::Deny
        );
        assert_eq!(
            broker.approve_bound("edit", "y", "t", "call"),
            Decision::Deny
        );
        assert_eq!(
            broker.approve_bound("write", "x", "t", "fresh"),
            Decision::Allow
        );
    }

    #[test]
    fn skipped_consumption_cannot_authorize_a_mutation() {
        let (_dir, db) = active_attempt();
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER synthetic_allow AFTER INSERT ON agent_call_approvals
                 BEGIN UPDATE agent_call_approvals SET decision=1,decided_at=unixepoch()
                 WHERE request_id=NEW.request_id; END;
                 CREATE TRIGGER skip_consume BEFORE UPDATE OF consumed_at ON agent_call_approvals
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        let broker = WorkflowApprover::new(db.clone());
        assert_eq!(
            broker.approve_bound("write", "x", "t", "call"),
            Decision::Deny
        );
        let conn = db.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM agent_call_approvals
                 WHERE call_id='call' AND decision=1 AND consumed_at IS NULL",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            1
        );
        conn.execute_batch("DROP TRIGGER skip_consume;").unwrap();
        drop(conn);
        assert_eq!(
            broker.approve_bound("write", "x", "t", "call"),
            Decision::Deny
        );
        assert_eq!(
            broker.approve_bound("write", "x", "t", "fresh"),
            Decision::Allow
        );
    }

    #[test]
    fn unattended_approval_waits_for_bound_decision() {
        let (_dir, db) = active_attempt();
        let broker = WorkflowApprover::new(db.clone());
        assert_eq!(
            broker.approve_bound("write", "x", "unknown", "call"),
            Decision::Deny
        );
        let worker = std::thread::spawn(move || broker.approve_bound("write", "x", "t", "call"));
        let start = Instant::now();
        let id = loop {
            let rows = db.pending_workflow_approvals().unwrap();
            if let Some(id) = rows[0]["request_id"].as_str() {
                assert_eq!(rows[0]["summary"], "x");
                break id.to_owned();
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::yield_now();
        };
        assert!(!worker.is_finished());
        assert!(!db.decide_workflow_approval("wrong", true).unwrap());
        assert!(db.decide_workflow_approval(&id, true).unwrap());
        assert_eq!(worker.join().unwrap(), Decision::Allow);
        assert!(!db.decide_workflow_approval(&id, true).unwrap());
        let broker = WorkflowApprover::new(db);
        assert_eq!(
            broker.approve_bound("write", "changed", "t", "call"),
            Decision::Deny
        );
    }
}
