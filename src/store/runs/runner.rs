//! Connection-scoped persistence for the pure workflow reducer.

use super::{get_run_on, Db, NodeRunStatus, RunMode, RunRecord, SqliteStoreError};
use crate::store::events::enqueue_event_on;
use crate::store::workflow_defs::{get_version, load_graph, WorkflowLifecycleError};
use crate::store::{EnqueueResult, NewEvent};
use crate::workflow::runner::{self, AttemptEvent, AttemptTransition, NodeAttempt};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

const RUN_STARTED: &str = "run.started";
const NODE_READY: &str = "node.ready";
const NODE_COMPLETED: &str = "node.completed";
const NODE_FAILED: &str = "node.failed";

/// Trusted local input to creation of a pending run.
#[derive(Debug)]
pub struct NewWorkflowRun<'a> {
    pub run_id: &'a str,
    pub def_id: &'a str,
    pub def_version: i64,
    pub mode: RunMode,
    pub title: &'a str,
    pub input: &'a Value,
    pub settings: &'a Value,
    pub created_by: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowEventApplication {
    Applied,
    Unchanged,
}

#[derive(Debug, Error)]
pub enum WorkflowRunError {
    #[error("workflow definition version is not published")]
    DefinitionNotPublished,
    #[error("workflow run already exists")]
    RunAlreadyExists,
    #[error("workflow run was not found")]
    RunMissing,
    #[error("workflow event was not found")]
    EventMissing,
    #[error("workflow event is invalid")]
    InvalidEvent,
    #[error("workflow node attempt was not found")]
    NodeAttemptMissing,
    #[error("workflow event cannot apply to the current state")]
    InvalidTransition,
    #[error("pinned workflow graph does not have a valid start")]
    InvalidPinnedGraph,
    #[error("workflow follow-up event was not inserted")]
    EventNotInserted,
    #[error(transparent)]
    Store(#[from] SqliteStoreError),
}

impl From<rusqlite::Error> for WorkflowRunError {
    fn from(error: rusqlite::Error) -> Self {
        SqliteStoreError::from(error).into()
    }
}

impl From<serde_json::Error> for WorkflowRunError {
    fn from(error: serde_json::Error) -> Self {
        SqliteStoreError::from(error).into()
    }
}

impl Db {
    /// Pin a published version and enqueue its start in the same transaction.
    /// Returns the persisted event ID. The caller supplies a unique run ID.
    pub fn start_workflow_run(
        &self,
        run: &NewWorkflowRun<'_>,
        now: i64,
    ) -> Result<i64, WorkflowRunError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = get_version(&tx, run.def_id, run.def_version)?;
        if !version.is_some_and(|version| version.status == "published") {
            return Err(WorkflowRunError::DefinitionNotPublished);
        }
        let mode = match run.mode {
            RunMode::Auto => "auto",
            RunMode::Step => "step",
        };
        let changed = tx.execute(
            "INSERT INTO runs (run_id, def_id, def_version, title, mode, status, input_json,
                               settings_json, created_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7, ?8, ?9, ?9)
             ON CONFLICT(run_id) DO NOTHING",
            params![
                run.run_id,
                run.def_id,
                run.def_version,
                run.title,
                mode,
                run.input.to_string(),
                run.settings.to_string(),
                run.created_by,
                now,
            ],
        )?;
        if changed != 1 {
            return Err(WorkflowRunError::RunAlreadyExists);
        }
        let event = enqueue_follow_up(&tx, run.run_id, RUN_STARTED, &StartPayload {}, now)?;
        tx.commit()?;
        Ok(event)
    }

    /// Apply a trusted persisted event identified by its queue row ID.
    ///
    /// The row is loaded in the write transaction so its kind, run and
    /// payload cannot be substituted by the caller. Queue acknowledgement
    /// is separate. Replaying after commit is a semantic no-op.
    pub fn apply_workflow_event(
        &self,
        event_id: i64,
        now: i64,
    ) -> Result<WorkflowEventApplication, WorkflowRunError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let event = read_workflow_event(&tx, event_id)?;
        let run = get_run_on(&tx, &event.run_id)?.ok_or(WorkflowRunError::RunMissing)?;
        let application = match event.input {
            RunnerInput::RunStarted => apply_start(&tx, &run, now)?,
            RunnerInput::Attempt(attempt, input) => {
                apply_attempt(&tx, &run, &attempt, &input, now)?
            }
        };
        tx.commit()?;
        Ok(application)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StartPayload {}

#[derive(Deserialize)]
struct CompletedPayload {
    port: String,
    output: Value,
}

#[derive(Deserialize)]
struct FailedPayload {
    error: String,
}

enum RunnerInput {
    RunStarted,
    Attempt(NodeAttempt, AttemptEvent),
}

struct StoredWorkflowEvent {
    run_id: String,
    input: RunnerInput,
}

fn read_workflow_event(
    conn: &Connection,
    event_id: i64,
) -> Result<StoredWorkflowEvent, WorkflowRunError> {
    let row = conn
        .query_row(
            "SELECT run_id, kind, payload_json FROM events WHERE id = ?1",
            [event_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or(WorkflowRunError::EventMissing)?;
    let (run_id, kind, payload) = row;
    let run_id = run_id.ok_or(WorkflowRunError::InvalidEvent)?;
    let input = match kind.as_str() {
        RUN_STARTED => {
            parse_payload::<StartPayload>(&payload)?;
            RunnerInput::RunStarted
        }
        kind => {
            let event = match kind {
                NODE_READY => AttemptEvent::Ready,
                NODE_COMPLETED => {
                    let CompletedPayload { port, output } = parse_payload(&payload)?;
                    if port.is_empty() {
                        return Err(WorkflowRunError::InvalidEvent);
                    }
                    AttemptEvent::Completed { port, output }
                }
                NODE_FAILED => {
                    let FailedPayload { error } = parse_payload(&payload)?;
                    AttemptEvent::Failed { error }
                }
                _ => return Err(WorkflowRunError::InvalidEvent),
            };
            let attempt: NodeAttempt = parse_payload(&payload)?;
            if attempt.attempt <= 0 || attempt.node_key.is_empty() || attempt.branch_id.is_empty() {
                return Err(WorkflowRunError::InvalidEvent);
            }
            RunnerInput::Attempt(attempt, event)
        }
    };
    Ok(StoredWorkflowEvent { run_id, input })
}

fn parse_payload<T: DeserializeOwned>(payload: &str) -> Result<T, WorkflowRunError> {
    serde_json::from_str(payload).map_err(|_| WorkflowRunError::InvalidEvent)
}

fn enqueue_follow_up<T: Serialize>(
    conn: &Connection,
    run_id: &str,
    kind: &str,
    identity: &T,
    now: i64,
) -> Result<i64, WorkflowRunError> {
    // These payloads contain only the event identity. Encoding the tuple
    // preserves the boundaries between the version namespace, run and attempt.
    let dedup_key = format!(
        "workflow:v1:{}",
        serde_json::to_string(&(kind, run_id, identity))?
    );
    let event = NewEvent::new(
        Some(run_id.to_owned()),
        kind,
        serde_json::to_string(identity)?,
        dedup_key,
        now,
    );
    match enqueue_event_on(conn, &event)? {
        EnqueueResult::Inserted(id) => Ok(id),
        EnqueueResult::Duplicate => Err(WorkflowRunError::EventNotInserted),
    }
}

fn apply_start(
    conn: &Connection,
    run: &RunRecord,
    now: i64,
) -> Result<WorkflowEventApplication, WorkflowRunError> {
    if !runner::run_start_needed(run.status) {
        return Ok(WorkflowEventApplication::Unchanged);
    }
    let graph = load_graph(conn, &run.def_id, run.def_version).map_err(|error| match error {
        WorkflowLifecycleError::Store(error) => WorkflowRunError::Store(error),
        _ => WorkflowRunError::InvalidPinnedGraph,
    })?;
    let attempt = runner::start_attempt(&graph).ok_or(WorkflowRunError::InvalidPinnedGraph)?;

    expect_changed(conn.execute(
        "UPDATE runs SET status = 'running', updated_at = ?2
         WHERE run_id = ?1 AND status = 'pending'",
        params![run.run_id, now],
    )?)?;
    expect_changed(conn.execute(
        "INSERT INTO node_runs (run_id, def_id, def_version, node_key, branch_id, attempt, status,
                                input_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'ready', ?7)",
        params![
            run.run_id,
            run.def_id,
            run.def_version,
            attempt.node_key,
            attempt.branch_id,
            attempt.attempt,
            run.input_json,
        ],
    )?)?;
    enqueue_follow_up(conn, &run.run_id, NODE_READY, &attempt, now)?;
    Ok(WorkflowEventApplication::Applied)
}

fn apply_attempt(
    conn: &Connection,
    run: &RunRecord,
    attempt: &NodeAttempt,
    event: &AttemptEvent,
    now: i64,
) -> Result<WorkflowEventApplication, WorkflowRunError> {
    let status: NodeRunStatus = conn
        .query_row(
            "SELECT status FROM node_runs
             WHERE run_id = ?1 AND node_key = ?2 AND branch_id = ?3 AND attempt = ?4",
            params![
                run.run_id,
                attempt.node_key,
                attempt.branch_id,
                attempt.attempt
            ],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(WorkflowRunError::NodeAttemptMissing)?;
    let transition = runner::reduce_attempt(run.status, status, event)
        .ok_or(WorkflowRunError::InvalidTransition)?;
    let changed = match transition {
        AttemptTransition::Unchanged => return Ok(WorkflowEventApplication::Unchanged),
        AttemptTransition::Begin => conn.execute(
            "UPDATE node_runs SET status = 'running', started_at = ?5
             WHERE run_id = ?1 AND node_key = ?2 AND branch_id = ?3 AND attempt = ?4
                   AND status = 'ready'",
            params![
                run.run_id,
                attempt.node_key,
                attempt.branch_id,
                attempt.attempt,
                now
            ],
        )?,
        AttemptTransition::Complete { port, output } => write_settlement(
            conn,
            &run.run_id,
            attempt,
            &Settlement {
                status: "succeeded",
                port,
                output: Some(output),
                error: None,
            },
            now,
        )?,
        AttemptTransition::Fail { error } => write_settlement(
            conn,
            &run.run_id,
            attempt,
            &Settlement {
                status: "failed",
                port: "fail",
                output: None,
                error: Some(error),
            },
            now,
        )?,
    };
    expect_changed(changed)?;
    expect_changed(conn.execute(
        "UPDATE runs SET updated_at = ?2 WHERE run_id = ?1",
        params![run.run_id, now],
    )?)?;
    Ok(WorkflowEventApplication::Applied)
}

struct Settlement<'a> {
    status: &'static str,
    port: &'a str,
    output: Option<&'a Value>,
    error: Option<&'a str>,
}

fn write_settlement(
    conn: &Connection,
    run_id: &str,
    attempt: &NodeAttempt,
    settlement: &Settlement<'_>,
    now: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE node_runs SET status = ?5, port = ?6, output_json = ?7, error = ?8, finished_at = ?9
         WHERE run_id = ?1 AND node_key = ?2 AND branch_id = ?3 AND attempt = ?4
               AND status = 'running'",
        params![
            run_id, attempt.node_key, attempt.branch_id, attempt.attempt,
            settlement.status, settlement.port, settlement.output.map(Value::to_string),
            settlement.error, now,
        ],
    )
}

fn expect_changed(changed: usize) -> Result<(), WorkflowRunError> {
    if changed == 1 {
        Ok(())
    } else {
        Err(WorkflowRunError::InvalidTransition)
    }
}
