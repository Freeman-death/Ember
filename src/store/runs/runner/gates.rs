//! Durable human gate requests. Only the owner entry point can attest approval.
use super::*;
use crate::workflow::{def::GateConfig, gate, graph};
use WorkflowRunError::{InvalidEvent, InvalidTransition};

type ResultOf<T> = Result<T, WorkflowRunError>;

pub(super) fn key<'a>(run: &'a str, a: &'a NodeAttempt) -> graph::Attempt<'a> {
    graph::Attempt {
        run_id: run,
        node_key: &a.node_key,
        branch_id: &a.branch_id,
        attempt: a.attempt,
    }
}

pub(super) fn error(error: graph::GraphError) -> WorkflowRunError {
    match error {
        graph::GraphError::Storage(e) => e.into(),
        graph::GraphError::Store(e) => e.into(),
        _ => InvalidTransition,
    }
}

fn requested(conn: &Connection, id: &str, a: &NodeAttempt) -> ResultOf<Option<graph::Revision>> {
    let dedup = execution::execution_key(id, a)?;
    Ok(conn.query_row(
        "SELECT json_extract(payload_json,'$.revision_hash'),json_extract(payload_json,'$.generation')
         FROM events WHERE run_id=?1 AND dedup_key=?2 AND kind='node.gate_requested' AND status='done'",
        params![id,format!("gate:{dedup}")], |r| Ok(graph::Revision{hash:r.get(0)?,generation:r.get(1)?})).optional()?)
}

fn settled(conn: &Connection, dedup: &str) -> ResultOf<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE dedup_key=?1)",
        [dedup],
        |r| r.get(0),
    )?)
}

fn complete(
    conn: &Connection,
    id: &str,
    a: &NodeAttempt,
    approved: bool,
    approver: Option<&str>,
    now: i64,
) -> ResultOf<WorkflowEventApplication> {
    let mut payload = serde_json::to_value(a)?;
    payload["port"] = Value::from(if approved { "approved" } else { "rejected" });
    if let Some(owner) = approver {
        payload["approver"] = Value::from(owner);
    }
    payload["output"] = Value::Null;
    let event = NewEvent::new(
        Some(id.to_owned()),
        NODE_COMPLETED,
        payload.to_string(),
        execution::execution_key(id, a)?,
        now,
    );
    if !matches!(enqueue_event_on(conn, &event)?, EnqueueResult::Inserted(_)) {
        return Err(WorkflowRunError::EventNotInserted);
    }
    Ok(WorkflowEventApplication::Applied)
}

// A gate's own snapshot precedes policy and the owner request. Recovery
// reuses that exact revision even if the workspace subsequently changes.
pub(super) fn run(
    db: &Db,
    id: &str,
    a: &NodeAttempt,
    config: &GateConfig,
    now: i64,
    claim: Option<crate::store::EventClaim>,
) -> ResultOf<WorkflowEventApplication> {
    let dedup = execution::execution_key(id, a)?;
    let staged = if let Some(spec) = &config.snapshot {
        let (source, generation) = {
            let conn = db.lock()?;
            let Some((run, _)) = execution::eligible(&conn, id, a)? else {
                return Ok(WorkflowEventApplication::Unchanged);
            };
            if settled(&conn, &dedup)? || requested(&conn, id, a)?.is_some() {
                (None, 0)
            } else {
                let source = snapshots::source(&conn, &run, a, &spec.source, &Value::Null)?;
                let generation = graph::artifact_on(&conn, id)
                    .map_err(error)?
                    .map_or(0, |a| a.revision.generation);
                (source, generation)
            }
        };
        source
            .and_then(|path| crate::workflow::snapshot::prepare(db, &path, spec.kind).ok())
            .map(|copy| (copy, generation))
    } else {
        None
    };
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    execution::require_current(&tx, claim)?;
    if execution::eligible(&tx, id, a)?.is_none() || settled(&tx, &dedup)? {
        return Ok(WorkflowEventApplication::Unchanged);
    }
    let publish = config.snapshot.is_some() && requested(&tx, id, a)?.is_none();
    if publish {
        let current = graph::artifact_on(&tx, id)
            .map_err(error)?
            .map_or(0, |a| a.revision.generation);
        let Some((copy, generation)) = staged.as_ref().filter(|(_, g)| *g == current) else {
            let result = complete(&tx, id, a, false, None, now)?;
            tx.commit()?;
            db.event_ready.notify_one();
            return Ok(result);
        };
        copy.publish(&tx, key(id, a), *generation).map_err(error)?;
    }
    let result = start(&tx, id, a, config, now)?;
    tx.commit()?;
    drop(conn);
    if let (true, Some((copy, _))) = (publish, staged) {
        copy.keep();
    }
    if result == WorkflowEventApplication::Applied {
        db.event_ready.notify_one();
    }
    Ok(result)
}

fn start(
    conn: &Connection,
    id: &str,
    a: &NodeAttempt,
    config: &GateConfig,
    now: i64,
) -> ResultOf<WorkflowEventApplication> {
    let dedup = execution::execution_key(id, a)?;
    if settled(conn, &dedup)? {
        return Ok(WorkflowEventApplication::Unchanged);
    }
    let revision = gate::evaluate(conn, key(id, a), config).map_err(error)?;
    if let Some(old) = requested(conn, id, a)? {
        if revision.as_ref() == Some(&old) {
            return Ok(WorkflowEventApplication::Unchanged);
        }
        return complete(conn, id, a, false, None, now);
    }
    let Some(revision) = revision else {
        return complete(conn, id, a, false, None, now);
    };
    let mut payload = serde_json::to_value(a)?;
    payload["request_id"] = Value::String(format!("gate-{}", uuid::Uuid::new_v4()));
    payload["revision_hash"] = Value::String(revision.hash);
    payload["generation"] = Value::from(revision.generation);
    if let Some(action) = config.action {
        payload["action"] = Value::from(action.as_str());
    }
    payload["prompt"] = Value::String(config.prompt.clone());
    conn.execute(
        "INSERT INTO events(run_id,kind,payload_json,dedup_key,status,attempts,max_attempts,available_at,created_at,done_at)
         VALUES(?1,'node.gate_requested',?2,?3,'done',0,1,?4,?4,?4)",
         params![id,payload.to_string(),format!("gate:{dedup}"),now])?;
    controls::sync_status(conn, id)?;
    Ok(WorkflowEventApplication::Applied)
}

impl Db {
    /// A trusted owner decision, never an instruction from model output or ingress.
    pub fn decide_workflow_gate(
        &self,
        attempt: graph::Attempt<'_>,
        revision: &graph::Revision,
        approved: bool,
        approver: &str,
        now: i64,
    ) -> ResultOf<WorkflowEventApplication> {
        if approver.trim().is_empty() {
            return Err(InvalidEvent);
        }
        let id = attempt.run_id;
        let a = NodeAttempt {
            node_key: attempt.node_key.to_owned(),
            branch_id: attempt.branch_id.to_owned(),
            attempt: attempt.attempt,
        };
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (run, _) = execution::eligible(&tx, id, &a)?.ok_or(InvalidTransition)?;
        ensure_graph_control(&tx, &run)?;
        if settled(&tx, &execution::execution_key(id, &a)?)?
            || requested(&tx, id, &a)?.as_ref() != Some(revision)
        {
            return Err(InvalidTransition);
        }
        let graph = pinned_graph(&tx, &run)?;
        let crate::workflow::def::NodeConfig::Gate(config) = branches::config(&graph, &a.node_key)?
        else {
            return Err(InvalidTransition);
        };
        if approved {
            if gate::evaluate(&tx, attempt, config)
                .map_err(error)?
                .as_ref()
                != Some(revision)
            {
                return Err(InvalidTransition);
            }
            gate::approve_on(&tx, attempt, revision, config, approver).map_err(error)?;
        }
        let result = complete(&tx, id, &a, approved, Some(approver), now)?;
        tx.commit()?;
        self.event_ready.notify_one();
        Ok(result)
    }
}

pub(super) fn issued(
    conn: &Connection,
    id: &str,
    a: &NodeAttempt,
    event_id: i64,
) -> ResultOf<bool> {
    Ok(conn.query_row(
        "SELECT dedup_key=?2 FROM events WHERE id=?1",
        params![event_id, execution::execution_key(id, a)?],
        |r| r.get(0),
    )?)
}

// A newer snapshot or evidence can race the queued completion. Never
// advance the approved edge using a stale decision or an injected event.
pub(super) fn authorized(
    conn: &Connection,
    id: &str,
    a: &NodeAttempt,
    config: &GateConfig,
    event_id: i64,
) -> ResultOf<bool> {
    if !issued(conn, id, a, event_id)? {
        return Err(InvalidEvent);
    }
    let Some(revision) = requested(conn, id, a)? else {
        return Ok(false);
    };
    Ok(gate::evaluate(conn,key(id,a),config).map_err(error)?.as_ref()==Some(&revision)
       && conn.query_row("SELECT EXISTS(SELECT 1 FROM workflow_approvals e JOIN run_artifact_epochs USING(run_id)
          WHERE e.run_id=?1 AND e.node_key=?2 AND e.branch_id=?3 AND e.attempt=?4
          AND e.revision_hash=?5 AND e.id>approval_floor AND e.action=?6)",
          params![id,a.node_key,a.branch_id,a.attempt,revision.hash,config.approval_action()],|r|r.get(0))?)
}
