//! Owner-socket views. Keep inputs, outputs, prompts, and raw worker errors
//! out of control replies, and render graph identifiers as printable ASCII.
use crate::store::runs::{RunRecord, WorkflowRunError};
use crate::store::Db;
use serde_json::{json, Value};
use std::collections::BTreeMap;

type Reply = Result<Value, WorkflowRunError>;

fn summary(run: &RunRecord) -> Value {
    json!({
        "run_id":run.run_id, "def_id":run.def_id, "def_version":run.def_version,
        "mode":run.mode, "status":run.status, "tokens":run.tokens, "cost_usd":run.cost_usd,
        "created_at":run.created_at, "updated_at":run.updated_at, "finished_at":run.finished_at
    })
}

pub(super) fn list(db: &Db) -> Reply {
    let runs = db
        .recent_workflow_runs()?
        .iter()
        .map(summary)
        .collect::<Vec<_>>();
    Ok(json!({"runs":runs}))
}

pub(super) fn status(db: &Db, id: &str) -> Reply {
    let (run, attempts) = db.workflow_run_snapshot(id, None)?;
    let mut result = summary(&run);
    result["nodes"] = serde_json::to_value(attempts)?;
    Ok(result)
}

pub(super) fn logs(db: &Db, id: &str, node: &str) -> Reply {
    let (_, rows) = db.workflow_run_snapshot(id, Some(node))?;
    if rows.is_empty() {
        return Err(WorkflowRunError::NodeAttemptMissing);
    }
    Ok(json!({"run_id":id,"node_key":node,"attempts":rows}))
}

pub(super) fn graph(db: &Db, id: &str) -> Reply {
    let (run, attempts) = db.workflow_run_snapshot(id, None)?;
    let mut latest = BTreeMap::new();
    // Snapshot rows are ordered by node, branch and ascending attempt.
    for a in &attempts {
        latest
            .entry(a.node_key.as_str())
            .or_insert_with(BTreeMap::new)
            .insert(a.branch_id.as_str(), a);
    }
    let mut lines = Vec::new();
    for node in db.list_workflow_nodes(&run.def_id, run.def_version)? {
        let key = node.node_key.escape_default();
        if let Some(branches) = latest.get(node.node_key.as_str()) {
            for (branch, a) in branches {
                lines.push(format!(
                    "{key} [{}] {}#{}",
                    a.status.as_str(),
                    branch.escape_default(),
                    a.attempt
                ));
            }
        } else {
            lines.push(format!("{key} [unvisited]"));
        }
    }
    for edge in db.list_workflow_edges(&run.def_id, run.def_version)? {
        let source = edge.from_node.escape_default();
        lines.push(format!(
            "{source} --{}--> {}",
            edge.from_port.escape_default(),
            edge.to_node.escape_default()
        ));
        if let Some(target) = edge.on_exhausted {
            lines.push(format!(
                "{source} --exhausted--> {}",
                target.escape_default()
            ));
        }
    }
    Ok(json!({"run_id":id,"graph":lines.join("\n")}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_shows_latest_per_branch_but_logs_retain_all_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("db")).unwrap();
        db.lock().unwrap().execute_batch(
            "INSERT INTO workflow_defs (def_id,name,created_at) VALUES ('d','d',1);
             INSERT INTO workflow_def_versions (def_id,version,status,created_at)
                VALUES ('d',1,'draft',1);
             INSERT INTO workflow_nodes (def_id,version,node_key,kind)
                VALUES ('d',1,'s','start'),('d',1,'end','end');
             INSERT INTO runs (run_id,def_id,def_version,status,created_by,created_at,updated_at)
                VALUES ('r','d',1,'running','test',1,1);
             INSERT INTO node_runs (run_id,def_id,def_version,node_key,branch_id,attempt,status,error)
                VALUES ('r','d',1,'s','a',1,'failed','private-failure'),
                       ('r','d',1,'s','a',2,'succeeded',NULL),
                       ('r','d',1,'s','b'||char(27),1,'running',NULL);"
        ).unwrap();
        let view = graph(&db, "r").unwrap();
        let text = view["graph"].as_str().unwrap();
        assert!(text.contains("end [unvisited]"));
        assert!(text.contains("s [succeeded] a#2"));
        assert!(text.contains("s [running] b"));
        assert!(!text.contains("failed"));
        assert!(!text.contains('\x1b'));
        let history = logs(&db, "r", "s").unwrap();
        assert_eq!(history["attempts"].as_array().unwrap().len(), 3);
        assert!(!history.to_string().contains("private-failure"));
    }
}
