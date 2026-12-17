//! Owner-only run commands. A reply confirms a committed change. Execution
//! and downstream routing stay in the daemon dispatcher.
mod gates;
mod inspect;

use super::protocol::{ErrorCode, Request, ResponseEnvelope};
use crate::store::runs::{RunRecord, RunStatus, WorkflowRunError};
use crate::store::{now_unix, Db};
use serde_json::{json, Value};

pub(super) async fn reply(db: Db, request: Request, id: &str) -> ResponseEnvelope {
    match tokio::task::spawn_blocking(move || execute(&db, request)).await {
        Ok(Ok(result)) => ResponseEnvelope::reply(id, result),
        Err(_) | Ok(Err(WorkflowRunError::Store(_))) => {
            ResponseEnvelope::error(id, ErrorCode::Internal, "workflow request failed")
        }
        Ok(Err(error)) => ResponseEnvelope::error(id, ErrorCode::BadRequest, error.to_string()),
    }
}

fn summary(run: &RunRecord) -> Value {
    json!({"run_id":run.run_id,"def_id":run.def_id,"def_version":run.def_version,
        "mode":run.mode,"status":run.status,"paused":run.status==RunStatus::Paused})
}

fn execute(db: &Db, request: Request) -> Result<Value, WorkflowRunError> {
    use Request::*;
    match request {
        RunApprovals => gates::list(db),
        RunDecide { request_id, allow } if request_id.starts_with("gate-") => {
            gates::decide(db, &request_id, allow)
        }
        RunDecide { request_id, allow } => {
            if !db.decide_workflow_approval(&request_id, allow)? {
                return Err(WorkflowRunError::InvalidEvent);
            }
            Ok(json!({"request_id":request_id,"allow":allow}))
        }
        RunsList => inspect::list(db),
        RunStatus { run_id } => inspect::status(db, &run_id),
        RunGraph { run_id } => inspect::graph(db, &run_id),
        RunLogs { run_id, node_key } => inspect::logs(db, &run_id, &node_key),
        RunStart {
            def_id,
            mode,
            input,
        } => {
            let mode = match mode.as_str() {
                "auto" => crate::store::runs::RunMode::Auto,
                "step" => crate::store::runs::RunMode::Step,
                _ => return Err(WorkflowRunError::InvalidEvent),
            };
            let run = db.start_latest_workflow(&def_id, mode, &input, now_unix())?;
            Ok(summary(&run))
        }
        command => {
            let (id, payload) = command_payload(command)?;
            let run = db.submit_workflow_command(&id, payload, now_unix())?;
            Ok(summary(&run))
        }
    }
}

fn command_payload(request: Request) -> Result<(String, Value), WorkflowRunError> {
    use Request::*;
    let command = match request {
        RunContinue {
            run_id,
            node_key,
            branch_id,
        } => (
            run_id,
            json!({
                "command":"continue","node_key":node_key,"branch_id":branch_id
            }),
        ),
        RunRerun {
            run_id,
            node_key,
            branch_id,
            prompt_override,
            role_version,
            model_override,
        } => (
            run_id,
            json!({
                "command":"rerun","node_key":node_key,"branch_id":branch_id,
                "prompt_override":prompt_override,"role_version":role_version,"model_override":model_override
            }),
        ),
        RunSkip {
            run_id,
            node_key,
            branch_id,
            port,
        } => (
            run_id,
            json!({
                "command":"skip","node_key":node_key,"branch_id":branch_id,"port":port
            }),
        ),
        RunMode { run_id, mode } => (run_id, json!({"command":"mode","mode":mode})),
        RunCancel { run_id } => (run_id, json!({"command":"cancel"})),
        WorkflowPause { run_id } => (run_id, json!({"command":"pause"})),
        WorkflowResume { run_id } => (run_id, json!({"command":"resume"})),
        _ => return Err(WorkflowRunError::InvalidEvent),
    };
    Ok(command)
}
