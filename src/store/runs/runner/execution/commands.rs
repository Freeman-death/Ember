//! Persist intent before spawning. A redelivery after an ambiguous crash
//! publishes a failure, never a second shell. Evidence and the completion
//! event share the same transaction.
use super::*;
use crate::workflow::{command, def::CommandConfig, graph, manifest, validate};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

type ResultOf<T> = Result<T, WorkflowRunError>;
type Outcome = Result<StartOutcome, ExecutionError>;

// Distinguish overlapping deliveries in the host from interrupted work on
// restart. SQLite remains the authority for whether a spawn is permitted.
static LIVE: LazyLock<Mutex<HashSet<(std::path::PathBuf, String)>>> = LazyLock::new(Mutex::default);

struct Live((std::path::PathBuf, String));

impl Drop for Live {
    fn drop(&mut self) {
        if let Ok(mut set) = LIVE.lock() {
            set.remove(&self.0);
        }
    }
}

// Keep node.ready leased while the command runs. Lease expiry can cause
// concurrent redelivery, but only the publishing worker acknowledges it.
pub(super) fn dispatch(
    db: &Db,
    event_id: i64,
    now: i64,
    id: String,
    a: NodeAttempt,
    slots: &std::sync::Arc<tokio::sync::Semaphore>,
) -> ResultOf<HandlerOutcome> {
    let Ok(permit) = slots.clone().try_acquire_owned() else {
        // Do not count waiting for capacity as a failed delivery.
        db.lock()?.execute(
            "UPDATE events SET status='pending',claimed_at=NULL,lease_until=NULL,available_at=?2
             WHERE id=?1 AND status='claimed'",
            params![event_id, now.saturating_add(1)],
        )?;
        return Ok(HandlerOutcome::Deferred);
    };
    let db = db.clone();
    let key = execution_key(&id, &a)?;
    tokio::spawn(async move {
        let _permit = permit;
        let result = db
            .execute_workflow_node(&id, &a.node_key, &a.branch_id, a.attempt, now)
            .await;
        match result {
            Ok(WorkflowEventApplication::Applied) => {
                let _ = db.complete_event(event_id, crate::store::now_unix());
            }
            Ok(WorkflowEventApplication::Unchanged) => {
                // Only acknowledge replay after publication, not live overlap.
                if let Ok(conn) = db.lock() {
                    let _ = conn.execute(
                        "UPDATE events SET status='done',done_at=?2,claimed_at=NULL,lease_until=NULL
                         WHERE id=?1 AND status='claimed' AND EXISTS(SELECT 1 FROM events WHERE dedup_key=?3)",
                        params![event_id,crate::store::now_unix(),key]);
                }
            }
            Err(WorkflowRunError::InvalidTransition) => {
                let _ = db.release_claimed_event(event_id);
            }
            Err(WorkflowRunError::Store(_)) => {
                if let Ok(Some(event)) = db.get_event(event_id) {
                    let due = crate::store::event_retry_available_at(
                        crate::store::now_unix(),
                        event.attempts.saturating_add(1),
                    );
                    let _ = db.retry_event(event_id, "workflow store unavailable", due);
                }
            }
            Err(error) => {
                let _ = db.fail_event(event_id, &error.to_string());
            }
        }
    });
    Ok(HandlerOutcome::Deferred)
}

pub(super) fn run(
    db: &Db,
    a: &NodeAttempt,
    work: &Work,
    key: String,
    now: i64,
) -> ResultOf<WorkflowEventApplication> {
    let NodeConfig::Command(config) = &work.config else {
        return Err(WorkflowRunError::InvalidPinnedGraph);
    };
    let identity = (db.path.clone(), key.clone());
    if !LIVE
        .lock()
        .map_err(|_| WorkflowRunError::InvalidTransition)?
        .insert(identity.clone())
    {
        return Ok(WorkflowEventApplication::Unchanged);
    }
    let _live = Live(identity);
    let id = &work.attempt.run_id;
    let (artifact, env, claimed) = {
        let mut conn = db.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((run, _)) = eligible(&tx, id, a)? else {
            return Ok(WorkflowEventApplication::Unchanged);
        };
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE dedup_key=?1)",
            [&key],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(WorkflowEventApplication::Unchanged);
        }
        let version = get_version(&tx, &run.def_id, run.def_version)?
            .ok_or(WorkflowRunError::InvalidPinnedGraph)?;
        let env = validate::command_env(&serde_json::from_str(&version.settings_json)?).ok();
        let artifact = if config.evidence.is_some() {
            graph::artifact_on(&tx, id).map_err(storage)?
        } else {
            None
        };
        let claimed = tx.execute(
            "INSERT INTO events(run_id,kind,payload_json,dedup_key,status,attempts,max_attempts,available_at,created_at,done_at)
             VALUES(?1,'node.command_started',?2,?3,'done',0,1,?4,?4,?4) ON CONFLICT(dedup_key) DO NOTHING",
            params![id,serde_json::to_string(a)?,format!("intent:{key}"),now],
        )? == 1;
        tx.commit()?;
        (artifact, env, claimed)
    };
    let result = env
        .filter(|_| claimed && (config.evidence.is_none() || artifact.is_some()))
        .and_then(|env| execute(db, work, config, &env, artifact.as_ref()));
    let published = db.publish_result(
        a,
        work,
        key,
        |tx, payload| {
            let Some(result) = &result else {
                return Ok(Err(ExecutionError::CommandFailed));
            };
            payload["log_hash"] = Value::String(result.log_hash.clone());
            settle(tx, &work.attempt, config, artifact.as_ref(), result)
        },
        now,
    );
    // The command intent is already durable. Never replay a shell when
    // the evidence or completion insert rolls back.
    if let (Err(_), Some(output), Some(roots)) = (&published, result, &db.command_workspace) {
        output
            .discard(&roots.1)
            .map_err(|_| WorkflowRunError::InvalidTransition)?;
    }
    published
}

fn execute(
    db: &Db,
    work: &Work,
    config: &CommandConfig,
    env: &[String],
    artifact: Option<&graph::Artifact>,
) -> Option<command::CommandResult> {
    let roots = db.command_workspace.as_ref()?;
    let copy = artifact
        .map(|a| manifest::test_workspace(&a.snapshot, &a.revision.hash))
        .transpose()
        .ok()?;
    let workspace = copy.as_ref().map_or(&roots.0, |(_, dir)| dir);
    let db = db.clone();
    let row = &work.attempt;
    let id = row.run_id.clone();
    let attempt = NodeAttempt {
        node_key: row.node_key.clone(),
        branch_id: row.branch_id.clone(),
        attempt: row.attempt,
    };
    let cancelled = move || {
        if db.command_slots.as_ref().is_some_and(|s| s.is_closed()) {
            return true;
        }
        let Ok(conn) = db.lock() else { return true };
        !matches!(eligible(&conn, &id, &attempt), Ok(Some(_)))
    };
    if cancelled() {
        return None;
    }
    command::execute(workspace, &roots.1, row, config, env, cancelled).ok()
}

fn storage(error: graph::GraphError) -> WorkflowRunError {
    match error {
        graph::GraphError::Storage(e) => e.into(),
        graph::GraphError::Store(e) => e.into(),
        _ => WorkflowRunError::InvalidTransition,
    }
}

fn settle(
    tx: &Connection,
    row: &NodeRunRecord,
    config: &CommandConfig,
    artifact: Option<&graph::Artifact>,
    result: &command::CommandResult,
) -> ResultOf<Outcome> {
    if let Some(artifact) = artifact {
        let key = graph::Attempt {
            run_id: &row.run_id,
            node_key: &row.node_key,
            branch_id: &row.branch_id,
            attempt: row.attempt,
        };
        let test = graph::TestResult {
            command: &config.command,
            exit_code: result.exit_code,
            log_path: &result.log_path,
            log_hash: &result.log_hash,
        };
        match graph::record_test_on(tx, key, &artifact.revision, &test) {
            Ok(_) => (),
            Err(graph::GraphError::Stale | graph::GraphError::Inactive) => {
                return Ok(Err(ExecutionError::CommandFailed))
            }
            Err(e) => return Err(storage(e)),
        }
    }
    Ok(Ok(StartOutcome::Completed {
        port: if result.exit_code == 0 { "ok" } else { "fail" }.into(),
        output: serde_json::json!({"exit_code":result.exit_code,"log_path":result.log_path,"tail":result.tail}),
    }))
}
