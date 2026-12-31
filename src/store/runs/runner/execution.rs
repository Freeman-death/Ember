//! Evaluate admitted nodes outside the database lock. The reducer alone
//! applies the queued result and advances the workflow.
mod agents;
mod commands;
use super::*;
use crate::dispatcher::HandlerOutcome;
use crate::store::runs::{node_run_record, NodeRunRecord};
use crate::store::EventClaim;
use crate::workflow::def::NodeConfig;
use crate::workflow::executors::{ExecutionError, NodeExecutor, RunCtx, StartOutcome};
use crate::workflow::runner::branches::producer;
pub(crate) use agents::AgentJob;
pub(super) use commands::defer_live_cancel;
use std::collections::BTreeMap;

pub(super) fn require_current(
    conn: &Connection,
    claim: Option<EventClaim>,
) -> Result<(), WorkflowRunError> {
    if let Some(receipt) = claim {
        if !receipt.current(conn)? {
            return Err(WorkflowRunError::InvalidTransition);
        }
    }
    Ok(())
}

struct Work {
    attempt: NodeRunRecord,
    config: NodeConfig,
    input: Value,
    run_input: Value,
    outputs: BTreeMap<String, Value>,
}

pub(super) fn execution_key(run_id: &str, a: &NodeAttempt) -> Result<String, WorkflowRunError> {
    Ok(format!(
        "workflow:execution:v1:{}",
        serde_json::to_string(&(run_id, a))?
    ))
}

impl Db {
    /// Evaluate an already admitted attempt. Calling this again after a crash
    /// cannot queue another settlement for the same identity.
    pub async fn execute_workflow_node(
        &self,
        run_id: &str,
        node_key: &str,
        branch_id: &str,
        attempt: i64,
        now: i64,
    ) -> Result<WorkflowEventApplication, WorkflowRunError> {
        let a = NodeAttempt {
            node_key: node_key.into(),
            branch_id: branch_id.into(),
            attempt,
        };
        self.execute_attempt(run_id, a, now, None).await
    }

    async fn execute_attempt(
        &self,
        run_id: &str,
        a: NodeAttempt,
        now: i64,
        claim: Option<EventClaim>,
    ) -> Result<WorkflowEventApplication, WorkflowRunError> {
        let key = execution_key(run_id, &a)?;
        let work = {
            let mut conn = self.lock()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_current(&tx, claim)?;
            let Some((run, row)) = eligible(&tx, run_id, &a)? else {
                return Ok(WorkflowEventApplication::Unchanged);
            };
            let work = prepare(&tx, &run, row)?;
            if let NodeConfig::Agent(cfg) = &work.config {
                if let Some(result) = agents::enqueue(&tx, &work, cfg, now)? {
                    tx.commit()?;
                    return Ok(result);
                }
            }
            tx.commit()?;
            work
        };
        if let NodeConfig::Gate(cfg) = &work.config {
            if self.command_workspace.is_some() {
                let db = self.clone();
                let cfg = cfg.clone();
                return tokio::task::spawn_blocking(move || {
                    gates::run(&db, &work.attempt.run_id, &a, &cfg, now, claim)
                })
                .await
                .map_err(|_| WorkflowRunError::InvalidTransition)?;
            }
        }
        if matches!(work.config, NodeConfig::Command(_)) && self.command_workspace.is_some() {
            let db = self.clone();
            return tokio::task::spawn_blocking(move || {
                commands::run(&db, &a, &work, key, now, claim)
            })
            .await
            .map_err(|_| WorkflowRunError::InvalidTransition)?;
        }
        if work.config.snapshot().is_some()
            && matches!(
                work.config,
                NodeConfig::Split(_) | NodeConfig::Foreach(_) | NodeConfig::Join(_)
            )
        {
            return self.publish_result(
                &a,
                &work,
                key,
                claim,
                |_, _| {
                    Ok(Ok(StartOutcome::Completed {
                        port: String::new(),
                        output: work.input.clone(),
                    }))
                },
                now,
            );
        }
        let ctx = RunCtx {
            input: &work.input,
            run_input: &work.run_input,
            outputs: &work.outputs,
        };
        let outcome = work.config.start(&work.attempt, &ctx).await;
        self.publish_result(&a, &work, key, claim, |_, _| Ok(outcome), now)
    }

    fn publish_result(
        &self,
        a: &NodeAttempt,
        work: &Work,
        key: String,
        claim: Option<EventClaim>,
        settle: impl FnOnce(
            &Connection,
            &mut Value,
        ) -> Result<Result<StartOutcome, ExecutionError>, WorkflowRunError>,
        now: i64,
    ) -> Result<WorkflowEventApplication, WorkflowRunError> {
        let run_id = &work.attempt.run_id;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_current(&tx, claim)?;
        // Cancellation, pause or another caller may have won the race.
        if eligible(&tx, run_id, a)?.is_none() {
            return Ok(WorkflowEventApplication::Unchanged);
        }
        let mut payload = serde_json::to_value(a)?;
        let kind = match settle(&tx, &mut payload)? {
            Ok(StartOutcome::Completed { port, output }) => {
                payload["port"] = Value::String(port);
                payload["output"] = output;
                NODE_COMPLETED
            }
            Err(error) => {
                payload["error"] = Value::String(error.to_string());
                NODE_FAILED
            }
            // These built-ins have no external owner to resume pending work.
            Ok(StartOutcome::Pending) => return Err(WorkflowRunError::InvalidTransition),
        };
        let event = NewEvent::new(Some(run_id.clone()), kind, payload.to_string(), key, now);
        let duplicate = tx.query_row(
            "SELECT run_id IS ?2 AND kind=?3 AND payload_json=?4 FROM events WHERE dedup_key=?1",
            params![event.dedup_key,run_id,kind,event.payload_json],
            |row|row.get::<_,bool>(0),
        ).optional()?;
        match duplicate {
            Some(true) => return Ok(WorkflowEventApplication::Unchanged),
            Some(false) => return Err(WorkflowRunError::EventNotInserted),
            None => {}
        }
        if kind == NODE_COMPLETED && matches!(work.config, NodeConfig::Notify(_)) {
            enqueue_follow_up(&tx, run_id, "node.notify_audit", a, now)?;
        }
        if !matches!(enqueue_event_on(&tx, &event)?, EnqueueResult::Inserted(_)) {
            return Err(WorkflowRunError::EventNotInserted);
        }
        tx.commit()?;
        self.event_ready.notify_one();
        Ok(WorkflowEventApplication::Applied)
    }
}

pub(super) fn eligible(
    conn: &Connection,
    id: &str,
    a: &NodeAttempt,
) -> Result<Option<(RunRecord, NodeRunRecord)>, WorkflowRunError> {
    let run = get_run_on(conn, id)?.ok_or(WorkflowRunError::RunMissing)?;
    let row = conn
        .query_row(
            "SELECT run_id, def_id, def_version, node_key, branch_id, attempt, status,
                port, input_json, output_json, prompt_override, role_version, thread_id,
                error, started_at, finished_at FROM node_runs
         WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND attempt=?4",
            params![id, a.node_key, a.branch_id, a.attempt],
            node_run_record,
        )
        .optional()?
        .ok_or(WorkflowRunError::NodeAttemptMissing)?;
    match row.status {
        NodeRunStatus::Succeeded
        | NodeRunStatus::Failed
        | NodeRunStatus::Skipped
        | NodeRunStatus::Cancelled => return Ok(None),
        NodeRunStatus::Running
            if matches!(run.status, RunStatus::Running | RunStatus::WaitingInput) => {}
        _ => return Err(WorkflowRunError::InvalidTransition),
    }
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM node_runs WHERE run_id=?1 AND node_key=?2
         AND branch_id=?3 AND attempt>?4)",
        params![id, a.node_key, a.branch_id, a.attempt],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    if a.branch_id != "main"
        && !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM branch_tokens
         WHERE run_id=?1 AND branch_id=?2 AND status='active')",
            params![id, a.branch_id],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(WorkflowRunError::InvalidTransition);
    }
    Ok(Some((run, row)))
}

fn prepare(
    conn: &Connection,
    run: &RunRecord,
    attempt: NodeRunRecord,
) -> Result<Work, WorkflowRunError> {
    let config = pinned_graph(conn, run)?
        .nodes
        .into_iter()
        .find(|n| n.node_key == attempt.node_key)
        .ok_or(WorkflowRunError::InvalidPinnedGraph)?
        .config;
    let mut outputs = BTreeMap::new();
    if let NodeConfig::Condition(cfg) = &config {
        if let Some(name) = producer(cfg.expression.left())? {
            if let Some(value) = lookup(conn, &attempt.run_id, &attempt.branch_id, name)? {
                outputs.insert(name.to_owned(), value);
            }
        }
    }
    Ok(Work {
        input: serde_json::from_str(attempt.input_json.as_deref().unwrap_or("null"))?,
        run_input: serde_json::from_str(&run.input_json)?,
        attempt,
        config,
        outputs,
    })
}

// Prefer the latest local attempt, including failures (missing output).
// A child may see its parent's pre-fork history but never a sibling's.
pub(super) fn lookup(
    conn: &Connection,
    id: &str,
    branch: &str,
    name: &str,
) -> Result<Option<Value>, WorkflowRunError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT CASE WHEN n.status='succeeded' THEN n.output_json END
         FROM node_runs n WHERE n.run_id=?1 AND n.node_key=?2 AND
         (n.branch_id=?3 OR n.branch_id IN (
           SELECT g.parent_branch_id FROM branch_tokens b
           JOIN branch_groups g USING(run_id,group_id)
           WHERE b.run_id=?1 AND b.branch_id=?3))
         ORDER BY (n.branch_id=?3) DESC,n.attempt DESC LIMIT 1",
            params![id, name, branch],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(raw.map(|text| serde_json::from_str(&text)).transpose()?)
}

impl Db {
    // A lease covers both admission and publication. On redelivery, admission
    // may be a no-op while publication still needs to run.
    pub(crate) async fn dispatch_workflow_ready(
        &self,
        claim: EventClaim,
        now: i64,
    ) -> Result<HandlerOutcome, WorkflowRunError> {
        let event_id = claim.id;
        let event = read_workflow_event(&*self.lock()?, event_id)?;
        let RunnerInput::Attempt(a, AttemptEvent::Ready) = event.input else {
            return Err(WorkflowRunError::InvalidEvent);
        };
        let id = &event.run_id;
        self.apply_claimed_workflow_event(claim, now)?;
        let (status, paused, active, command) = self
            .lock()?
            .query_row(
                "SELECT n.status, r.status='paused', r.status IN ('running','waiting_input')
             AND (n.branch_id='main' OR b.status='active'), w.kind='command'
             FROM node_runs n JOIN runs r USING(run_id)
             JOIN workflow_nodes w ON w.def_id=n.def_id AND w.version=n.def_version AND w.node_key=n.node_key
             LEFT JOIN branch_tokens b USING(run_id,branch_id)
             WHERE n.run_id=?1 AND n.node_key=?2 AND n.branch_id=?3 AND n.attempt=?4",
                params![id, a.node_key, a.branch_id, a.attempt],
                |r| {
                    Ok((
                        r.get::<_, NodeRunStatus>(0)?,
                        r.get::<_, bool>(1)?,
                        r.get::<_, bool>(2)?,
                        r.get::<_, bool>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or(WorkflowRunError::NodeAttemptMissing)?;
        if (paused && status == NodeRunStatus::Running) || status == NodeRunStatus::Ready {
            self.release_claimed_event(claim)?;
            return Ok(HandlerOutcome::Done);
        }
        if status == NodeRunStatus::Running && active {
            if let (true, Some(slots)) = (command, &self.command_slots) {
                return commands::dispatch(self, claim, now, event.run_id, a, slots);
            }
            match self.execute_attempt(id, a, now, Some(claim)).await {
                // A pause or cancellation won the race with publication.
                Err(WorkflowRunError::InvalidTransition) => {
                    self.release_claimed_event(claim)?;
                }
                other => {
                    other?;
                }
            }
        }
        Ok(HandlerOutcome::Done)
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use crate::workflow::def::{EmptyConfig, GateConfig};

    #[test]
    fn stale_result_and_gate_are_refused_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("receipt.db")).unwrap();
        db.enqueue_event(&NewEvent::new(None, "node.ready", "{}", "ready", 100))
            .unwrap();
        let claim = db.claim_batch(1, 100, 5).unwrap()[0].claim();
        db.reclaim_expired_leases(105).unwrap();
        let current = db.claim_batch(1, 105, 5).unwrap()[0].claim();
        let a = NodeAttempt {
            node_key: "gate".into(),
            branch_id: "main".into(),
            attempt: 1,
        };
        let cfg = GateConfig {
            snapshot: None,
            prompt: "review".into(),
            requires: vec![],
            action: None,
            independent: true,
        };
        assert!(matches!(
            gates::run(&db, "r", &a, &cfg, 106, Some(claim)),
            Err(WorkflowRunError::InvalidTransition)
        ));
        let work = Work {
            attempt: NodeRunRecord {
                run_id: "r".into(),
                def_id: "d".into(),
                def_version: 1,
                node_key: "gate".into(),
                branch_id: "main".into(),
                attempt: 1,
                status: NodeRunStatus::Running,
                port: None,
                input_json: None,
                output_json: None,
                prompt_override: None,
                role_version: None,
                thread_id: None,
                error: None,
                started_at: Some(100),
                finished_at: None,
            },
            config: NodeConfig::Start(EmptyConfig { snapshot: None }),
            input: Value::Null,
            run_input: Value::Null,
            outputs: BTreeMap::new(),
        };
        let mut called = false;
        let result = db.publish_result(
            &a,
            &work,
            "key".into(),
            Some(claim),
            |_, _| {
                called = true;
                Err(WorkflowRunError::InvalidEvent)
            },
            106,
        );
        assert!(matches!(result, Err(WorkflowRunError::InvalidTransition)));
        assert!(!called);
        assert!(db.complete_event(current, 106).unwrap());
    }
}
