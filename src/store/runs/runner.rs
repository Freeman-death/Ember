//! Connection-scoped persistence for the pure workflow reducer.

mod branches;
mod budget;
pub(in crate::store) use budget::refresh as refresh_run_budget;
mod cancel;
mod controls;
mod execution;
mod gates;
mod snapshots;
pub(crate) use execution::AgentJob;

use super::{get_run_on, Db, NodeRunStatus, RunMode, RunRecord, RunStatus, SqliteStoreError};
use crate::store::events::enqueue_event_on;
use crate::store::workflow_defs::{get_version, load_graph, WorkflowLifecycleError};
use crate::store::{EnqueueResult, NewEvent};
use crate::workflow::def::{EndOutcome, WorkflowEdge, WorkflowGraph};
use crate::workflow::runner::{
    self, AttemptEvent, AttemptTransition, NodeAttempt, RouteError, SettlementRoute,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

const RUN_STARTED: &str = "run.started";
const NODE_READY: &str = "node.ready";
const NODE_COMPLETED: &str = "node.completed";
const NODE_FAILED: &str = "node.failed";
const RUN_ESCALATED: &str = "run.escalated";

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
    #[error("legacy run is read-only here, use ember workflow")]
    LegacyRun,
    #[error("workflow event was not found")]
    EventMissing,
    #[error("invalid workflow budget")]
    InvalidBudget,
    #[error("workflow event is invalid")]
    InvalidEvent,
    #[error("workflow node attempt was not found")]
    NodeAttemptMissing,
    #[error("workflow event cannot apply to the current state")]
    InvalidTransition,
    #[error("pinned workflow graph is invalid")]
    InvalidPinnedGraph,
    #[error("invalid workflow branch input or concurrency limit")]
    InvalidBranchInput,
    #[error("node reported an invalid workflow output port")]
    InvalidOutputPort,
    #[error("workflow follow-up event was not inserted")]
    EventNotInserted,
    #[error(transparent)]
    Store(#[from] SqliteStoreError),
}

impl From<RouteError> for WorkflowRunError {
    fn from(error: RouteError) -> Self {
        match error {
            RouteError::MissingItems => Self::InvalidBranchInput,
            RouteError::InvalidGraph => Self::InvalidPinnedGraph,
            RouteError::InvalidOutputPort => Self::InvalidOutputPort,
        }
    }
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
        let event = Self::insert_pinned_run(&tx, run, now)?;
        tx.commit()?;
        self.event_ready.notify_one();
        Ok(event)
    }

    pub(crate) fn start_latest_workflow(
        &self,
        def_id: &str,
        mode: RunMode,
        input: &Value,
        now: i64,
    ) -> Result<RunRecord, WorkflowRunError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = tx.query_row(
            "SELECT MAX(version) FROM workflow_def_versions WHERE def_id=?1 AND status='published'",
            [def_id], |r| r.get::<_,Option<i64>>(0)
        )?.ok_or(WorkflowRunError::DefinitionNotPublished)?;
        let id = uuid::Uuid::new_v4().to_string();
        Self::insert_pinned_run(
            &tx,
            &NewWorkflowRun {
                run_id: &id,
                def_id,
                def_version: version,
                mode,
                title: def_id,
                input,
                settings: &serde_json::json!({}),
                created_by: "owner",
            },
            now,
        )?;
        let run = get_run_on(&tx, &id)?.ok_or(WorkflowRunError::RunMissing)?;
        tx.commit()?;
        self.event_ready.notify_one();
        Ok(run)
    }

    fn insert_pinned_run(
        tx: &Connection,
        run: &NewWorkflowRun<'_>,
        now: i64,
    ) -> Result<i64, WorkflowRunError> {
        let version = get_version(tx, run.def_id, run.def_version)?;
        let version = version
            .filter(|v| v.status == "published")
            .ok_or(WorkflowRunError::DefinitionNotPublished)?;
        budget::validate(run.settings, &version.settings_json)?;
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
        enqueue_follow_up(tx, run.run_id, RUN_STARTED, &StartPayload {}, now)
    }

    /// Apply an owner command and record its receipt in a single transaction.
    /// The prompt belongs to the immutable attempt, never to events.tail.
    pub(crate) fn submit_workflow_command(
        &self,
        id: &str,
        mut payload: Value,
        now: i64,
    ) -> Result<RunRecord, WorkflowRunError> {
        let command: controls::Command = parse_payload(&payload.to_string())?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = get_run_on(&tx, id)?.ok_or(WorkflowRunError::RunMissing)?;
        ensure_graph_control(&tx, &run)?;
        if !matches!(
            command,
            controls::Command::Cancel {}
                | controls::Command::Pause {}
                | controls::Command::Resume {}
        ) && budget::refresh(&tx, id, now)?
        {
            tx.commit()?;
            self.event_ready.notify_one();
            return Err(WorkflowRunError::InvalidTransition);
        }
        if let Some(object) = payload.as_object_mut() {
            object.remove("prompt_override");
        }
        let event = NewEvent::new(
            Some(id.to_owned()),
            "user.command",
            payload.to_string(),
            format!("workflow:owner:{}", uuid::Uuid::new_v4()),
            now,
        );
        let EnqueueResult::Inserted(event_id) = enqueue_event_on(&tx, &event)? else {
            return Err(WorkflowRunError::EventNotInserted);
        };
        controls::apply(&tx, &run, event_id, &command, now)?;
        controls::sync_status(&tx, id)?;
        budget::refresh(&tx, id, now)?;
        expect_changed(tx.execute(
            "UPDATE events SET status='done',done_at=?2 WHERE id=?1 AND status='pending'",
            params![event_id, now],
        )?)?;
        let result = get_run_on(&tx, id)?.ok_or(WorkflowRunError::RunMissing)?;
        tx.commit()?;
        self.event_ready.notify_one();
        Ok(result)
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
        self.apply_event(event_id, now, None)
    }

    pub(crate) fn apply_claimed_workflow_event(
        &self,
        claim: crate::store::EventClaim,
        now: i64,
    ) -> Result<WorkflowEventApplication, WorkflowRunError> {
        self.apply_event(claim.id, now, Some(claim))
    }

    fn apply_event(
        &self,
        event_id: i64,
        now: i64,
        claim: Option<crate::store::EventClaim>,
    ) -> Result<WorkflowEventApplication, WorkflowRunError> {
        let mut staged = snapshots::stage(self, event_id)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        execution::require_current(&tx, claim)?;
        let event = read_workflow_event(&tx, event_id)?;
        let run = get_run_on(&tx, &event.run_id)?.ok_or(WorkflowRunError::RunMissing)?;
        ensure_graph_control(&tx, &run)?;
        // Recheck in the admission transaction, including after a long queue wait.
        let ready = matches!(event.input, RunnerInput::Attempt(_, AttemptEvent::Ready));
        // Capture pause under the same lock as admission. A socket resume
        // before the dispatcher releases its claim cannot lose the wakeup.
        if claim.is_some() && ready && run.status == RunStatus::Paused {
            return Ok(WorkflowEventApplication::Unchanged);
        }
        if matches!(event.input, RunnerInput::Command(_))
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow_commands WHERE event_id=?1)",
                [event_id],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(WorkflowEventApplication::Unchanged);
        }
        let admission = ready
            || matches!(
                event.input,
                RunnerInput::Command(
                    controls::Command::Continue { .. }
                        | controls::Command::Skip { .. }
                        | controls::Command::Rerun { .. }
                        | controls::Command::Mode { .. }
                )
            );
        if admission
            && matches!(run.status, RunStatus::Running | RunStatus::WaitingInput)
            && budget::refresh(&tx, &run.run_id, now)?
        {
            tx.commit()?;
            self.event_ready.notify_one();
            return if ready {
                Ok(WorkflowEventApplication::Unchanged)
            } else {
                Err(WorkflowRunError::InvalidTransition)
            };
        }
        let application = match event.input {
            RunnerInput::CancelAttempt(a) => {
                if execution::defer_live_cancel(self, &tx, &run.run_id, &a, claim, now)? {
                    WorkflowEventApplication::Unchanged
                } else {
                    cancel::acknowledge(&tx, &run, &a, now)?
                }
            }
            RunnerInput::Command(command) => controls::apply(&tx, &run, event_id, &command, now)?,
            RunnerInput::RunStarted => apply_start(&tx, &run, now)?,
            RunnerInput::Attempt(attempt, input) => {
                snapshots::apply(&tx, &run, &attempt, input, event_id, &mut staged, now)?
            }
        };
        if application == WorkflowEventApplication::Applied {
            controls::sync_status(&tx, &run.run_id)?;
            budget::refresh(&tx, &run.run_id, now)?;
        }
        tx.commit()?;
        drop(conn);
        snapshots::retain(staged);
        if application == WorkflowEventApplication::Applied {
            self.event_ready.notify_one();
        }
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
    CancelAttempt(NodeAttempt),
    Command(controls::Command),
    RunStarted,
    Attempt(NodeAttempt, AttemptEvent),
}

struct StoredWorkflowEvent {
    run_id: String,
    input: RunnerInput,
}

fn ensure_graph_control(conn: &Connection, run: &RunRecord) -> Result<(), WorkflowRunError> {
    if matches!(
        run.def_id.as_str(),
        "legacy-app" | "legacy-service" | "ember-p2-app" | "ember-p2-service"
    ) && Db::legacy_workflow_on(conn, &run.run_id)?
    {
        return Err(WorkflowRunError::LegacyRun);
    }
    Ok(())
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
        "node.cancel_requested" => RunnerInput::CancelAttempt(parse_payload(&payload)?),
        "user.command" => RunnerInput::Command(parse_payload(&payload)?),
        RUN_STARTED => {
            parse_payload::<StartPayload>(&payload)?;
            RunnerInput::RunStarted
        }
        kind => {
            let event = match kind {
                NODE_READY => AttemptEvent::Ready,
                NODE_COMPLETED => {
                    let CompletedPayload { port, output } = parse_payload(&payload)?;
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
    let graph = pinned_graph(conn, run)?;
    let attempt = runner::start_attempt(&graph).ok_or(WorkflowRunError::InvalidPinnedGraph)?;

    expect_changed(conn.execute(
        "UPDATE runs SET status = 'running', updated_at = ?2
         WHERE run_id = ?1 AND status = 'pending'",
        params![run.run_id, now],
    )?)?;
    insert_ready_attempt(conn, run, &attempt, Some(&run.input_json), now)?;
    Ok(WorkflowEventApplication::Applied)
}

fn pinned_graph(conn: &Connection, run: &RunRecord) -> Result<WorkflowGraph, WorkflowRunError> {
    load_graph(conn, &run.def_id, run.def_version).map_err(|error| match error {
        WorkflowLifecycleError::Store(error) => WorkflowRunError::Store(error),
        _ => WorkflowRunError::InvalidPinnedGraph,
    })
}

fn insert_ready_attempt(
    conn: &Connection,
    run: &RunRecord,
    attempt: &NodeAttempt,
    input_json: Option<&str>,
    now: i64,
) -> Result<(), WorkflowRunError> {
    insert_attempt(conn, run, attempt, input_json, now, false)
}

fn insert_attempt(
    conn: &Connection,
    run: &RunRecord,
    attempt: &NodeAttempt,
    input_json: Option<&str>,
    now: i64,
    after_rerun: bool,
) -> Result<(), WorkflowRunError> {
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
            input_json,
        ],
    )?)?;
    if !controls::hold_if_needed(conn, run, attempt, now, after_rerun)? {
        enqueue_follow_up(conn, &run.run_id, NODE_READY, attempt, now)?;
    }
    Ok(())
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
    match transition {
        AttemptTransition::Unchanged => return Ok(WorkflowEventApplication::Unchanged),
        // A ready row from before migration 0011 has not passed admission yet.
        AttemptTransition::Begin if controls::hold_if_needed(conn, run, attempt, now, false)? => {
            touch_run(conn, &run.run_id, now)?;
        }
        AttemptTransition::Begin => {
            expect_changed(conn.execute(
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
            )?)?;
            branches::begin(conn, run, attempt, now)?;
            touch_run(conn, &run.run_id, now)?;
        }
        AttemptTransition::Complete { port, output } => apply_settlement(
            conn,
            run,
            attempt,
            &Settlement {
                status: "succeeded",
                port,
                output: Some(output),
                error: None,
            },
            now,
        )?,
        AttemptTransition::Fail { error } => apply_settlement(
            conn,
            run,
            attempt,
            &Settlement {
                status: "failed",
                port: "fail",
                output: None,
                error: Some(error),
            },
            now,
        )?,
    }
    Ok(WorkflowEventApplication::Applied)
}

fn touch_run(conn: &Connection, run_id: &str, now: i64) -> Result<(), WorkflowRunError> {
    expect_changed(conn.execute(
        "UPDATE runs SET updated_at = ?2 WHERE run_id = ?1",
        params![run_id, now],
    )?)
}

fn apply_settlement(
    conn: &Connection,
    run: &RunRecord,
    attempt: &NodeAttempt,
    settlement: &Settlement<'_>,
    now: i64,
) -> Result<(), WorkflowRunError> {
    if run.status == RunStatus::Cancelling {
        return cancel::settle(conn, run, attempt, now);
    }
    if !matches!(
        run.status,
        RunStatus::Running | RunStatus::WaitingInput | RunStatus::Paused
    ) {
        return Err(WorkflowRunError::InvalidTransition);
    }
    let graph = pinned_graph(conn, run)?;
    if branches::acknowledge_cancel(conn, run, &graph, attempt, now)? {
        return Ok(());
    }
    let completed_port = settlement.output.map(|_| settlement.port);
    let route = runner::settlement_route(&graph, &attempt.node_key, completed_port)?;
    let output = settlement.output.map(Value::to_string);
    expect_changed(write_settlement(
        conn,
        &run.run_id,
        attempt,
        settlement,
        output.as_deref(),
        now,
    )?)?;

    if attempt.branch_id != "main" {
        return branches::advance(conn, run, &graph, attempt, &route, output.as_deref(), now);
    }
    match route {
        SettlementRoute::Finish(outcome) => finish_run(conn, &run.run_id, attempt, outcome, now),
        SettlementRoute::Follow(edge) => {
            let next = follow_edge(conn, run, &attempt.branch_id, edge)?;
            // Only a settled branch group can release a join. In particular,
            // an executor cannot replay a previous group's aggregate as input.
            if graph.nodes.iter().any(|node| {
                node.node_key == next.node_key
                    && matches!(node.config, crate::workflow::def::NodeConfig::Join(_))
            }) {
                return Err(WorkflowRunError::InvalidPinnedGraph);
            }
            insert_attempt(
                conn,
                run,
                &next,
                output.as_deref(),
                now,
                controls::is_rerun(conn, run, attempt)?,
            )?;
            touch_run(conn, &run.run_id, now)
        }
    }
}

fn follow_edge(
    conn: &Connection,
    run: &RunRecord,
    branch_id: &str,
    edge: &WorkflowEdge,
) -> Result<NodeAttempt, WorkflowRunError> {
    let count: i64 = conn
        .query_row(
            "SELECT count FROM edge_traversals WHERE run_id = ?1 AND edge_id = ?2 AND branch_id = ?3",
            params![run.run_id, edge.edge_id, branch_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let route = runner::edge_route(edge, count)?;
    if route.traversed {
        let next = count
            .checked_add(1)
            .ok_or(WorkflowRunError::InvalidTransition)?;
        expect_changed(conn.execute(
            "INSERT INTO edge_traversals (run_id, def_id, def_version, edge_id, branch_id, count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(run_id, edge_id, branch_id) DO UPDATE SET count = excluded.count",
            params![
                run.run_id,
                run.def_id,
                run.def_version,
                edge.edge_id,
                branch_id,
                next
            ],
        )?)?;
    }

    next_attempt(conn, run, branch_id, route.target)
}

fn next_attempt(
    conn: &Connection,
    run: &RunRecord,
    branch_id: &str,
    target: &str,
) -> Result<NodeAttempt, WorkflowRunError> {
    let last_attempt: i64 = conn.query_row(
        "SELECT COALESCE(MAX(attempt), 0) FROM node_runs
         WHERE run_id = ?1 AND node_key = ?2 AND branch_id = ?3",
        params![run.run_id, target, branch_id],
        |row| row.get(0),
    )?;
    Ok(NodeAttempt {
        node_key: target.to_owned(),
        branch_id: branch_id.to_owned(),
        attempt: last_attempt
            .checked_add(1)
            .ok_or(WorkflowRunError::InvalidTransition)?,
    })
}

fn finish_run(
    conn: &Connection,
    run_id: &str,
    attempt: &NodeAttempt,
    outcome: EndOutcome,
    now: i64,
) -> Result<(), WorkflowRunError> {
    let status = match outcome {
        EndOutcome::Succeeded => "succeeded",
        EndOutcome::Failed => "failed",
        EndOutcome::Escalated => "escalated",
    };
    expect_changed(conn.execute(
        "UPDATE runs SET status = ?2, updated_at = ?3, finished_at = ?3
         WHERE run_id = ?1 AND status IN ('running','waiting_input','paused')",
        params![run_id, status, now],
    )?)?;
    if outcome == EndOutcome::Escalated {
        enqueue_follow_up(conn, run_id, RUN_ESCALATED, attempt, now)?;
    }
    Ok(())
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
    output_json: Option<&str>,
    now: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE node_runs SET status = ?5, port = ?6, output_json = ?7, error = ?8, finished_at = ?9
         WHERE run_id = ?1 AND node_key = ?2 AND branch_id = ?3 AND attempt = ?4
               AND status = 'running'",
        params![
            run_id, attempt.node_key, attempt.branch_id, attempt.attempt,
            settlement.status, settlement.port, output_json,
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
