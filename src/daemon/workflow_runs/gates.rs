//! Serve durable revision-bound requests on the existing owner-only socket.
use super::{json, now_unix, Db, Value, WorkflowRunError};
use crate::workflow::graph::{Attempt, Revision};
use serde::Deserialize;
use WorkflowRunError::InvalidEvent;

#[derive(Deserialize)]
struct Request {
    node_key: String,
    branch_id: String,
    attempt: i64,
    revision_hash: String,
    generation: i64,
}

fn pending(db: &Db, request_id: Option<&str>) -> Result<Vec<(String, String)>, WorkflowRunError> {
    let conn = db.lock()?;
    let mut query = conn.prepare_cached(
        "SELECT e.run_id,e.payload_json FROM events e
         JOIN runs r USING(run_id)
         JOIN node_runs n ON n.run_id=e.run_id AND n.node_key=json_extract(e.payload_json,'$.node_key')
             AND n.branch_id=json_extract(e.payload_json,'$.branch_id') AND n.attempt=json_extract(e.payload_json,'$.attempt')
         WHERE e.kind='node.gate_requested' AND e.status='done' AND e.dedup_key LIKE 'gate:%'
           AND n.status='running' AND r.status IN ('running','waiting_input')
           AND (?1 IS NULL OR json_extract(e.payload_json,'$.request_id')=?1)
           AND NOT EXISTS(SELECT 1 FROM events WHERE dedup_key=substr(e.dedup_key,6))
         ORDER BY e.id LIMIT 8")?;
    let rows = query.query_map([request_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(super) fn list(db: &Db) -> Result<Value, WorkflowRunError> {
    let Value::Array(mut entries) = db.pending_workflow_approvals()? else {
        return Err(InvalidEvent);
    };
    for (run, payload) in pending(db, None)? {
        let mut entry: Value = serde_json::from_str(&payload)?;
        entry["run_id"] = Value::String(run);
        entry["taint"] = Value::from("workflow gate prompt");
        entries.push(entry);
    }
    Ok(Value::Array(entries))
}

pub(super) fn decide(db: &Db, id: &str, allow: bool) -> Result<Value, WorkflowRunError> {
    let requests = pending(db, Some(id))?;
    let [(run_id, payload)] = requests.as_slice() else {
        return Err(InvalidEvent);
    };
    let request: Request = serde_json::from_str(payload)?;
    let attempt = Attempt {
        run_id,
        node_key: &request.node_key,
        branch_id: &request.branch_id,
        attempt: request.attempt,
    };
    let revision = Revision {
        hash: request.revision_hash,
        generation: request.generation,
    };
    db.decide_workflow_gate(attempt, &revision, allow, "owner", now_unix())?;
    Ok(json!({"request_id":id,"allow":allow}))
}
