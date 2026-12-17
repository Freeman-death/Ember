//! File copying is outside SQLite. Only publish the prepared tree in the
//! same transaction that consumes the completion and routes its successor.
use super::*;
use crate::workflow::runner::branches::reference;
use crate::workflow::{def::NodeConfig, graph, snapshot};

type ResultOf<T> = Result<T, WorkflowRunError>;

pub(super) struct Staged {
    copy: snapshot::Prepared,
    generation: i64,
    published: bool,
}

pub(super) fn source(
    conn: &Connection,
    run: &RunRecord,
    a: &NodeAttempt,
    raw: &str,
    output: &Value,
) -> ResultOf<Option<String>> {
    if !raw.trim().starts_with("{{") {
        return Ok(Some(raw.to_owned()));
    }
    let input = serde_json::from_str(&run.input_json)?;
    let value = reference::<WorkflowRunError>(raw, &input, |name| {
        if name == a.node_key {
            return Ok(Some(output.clone()));
        }
        execution::lookup(conn, &run.run_id, &a.branch_id, name)
    })?;
    Ok(value.and_then(|v| v.as_str().map(str::to_owned)))
}

fn successful(config: &NodeConfig, port: &str) -> bool {
    !matches!(config, NodeConfig::Gate(_))
        && !matches!(port, "fail" | "rejected")
        && !matches!(config, NodeConfig::End(end) if end.outcome!=EndOutcome::Succeeded)
}

pub(super) fn stage(db: &Db, id: i64) -> ResultOf<Option<Staged>> {
    let (source, git, generation) = {
        let conn = db.lock()?;
        // Avoid loading a graph twice for events with no declared snapshot.
        if !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM events e JOIN runs r USING(run_id)
             JOIN workflow_nodes w ON w.def_id=r.def_id AND w.version=r.def_version
               AND w.node_key=json_extract(e.payload_json,'$.node_key')
             WHERE e.id=?1 AND e.kind='node.completed' AND json_valid(e.payload_json)
               AND json_extract(w.config_json,'$.snapshot') IS NOT NULL)",
            [id],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        let event = read_workflow_event(&conn, id)?;
        let RunnerInput::Attempt(a, AttemptEvent::Completed { port, output }) = event.input else {
            return Ok(None);
        };
        let run = get_run_on(&conn, &event.run_id)?.ok_or(WorkflowRunError::RunMissing)?;
        let graph = pinned_graph(&conn, &run)?;
        let config = branches::config(&graph, &a.node_key)?;
        if !successful(config, &port) {
            return Ok(None);
        }
        let Some(spec) = config.snapshot() else {
            return Ok(None);
        };
        let active: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM node_runs WHERE run_id=?1 AND node_key=?2
           AND branch_id=?3 AND attempt=?4 AND status='running')",
            params![event.run_id, a.node_key, a.branch_id, a.attempt],
            |r| r.get(0),
        )?;
        if !active || run.status == RunStatus::Cancelling {
            return Ok(None);
        }
        if !gates::issued(&conn, &run.run_id, &a, id)? {
            return Err(WorkflowRunError::InvalidEvent);
        }
        let generation = graph::artifact_on(&conn, &event.run_id)
            .map_err(gates::error)?
            .map_or(0, |a| a.revision.generation);
        let Some(source) = source(&conn, &run, &a, &spec.source, &output)? else {
            return Ok(None);
        };
        (source, spec.kind, generation)
    };
    Ok(snapshot::prepare(db, &source, git).ok().map(|copy| Staged {
        copy,
        generation,
        published: false,
    }))
}

pub(super) fn retain(staged: Option<Staged>) {
    if let Some(stage) = staged.filter(|s| s.published) {
        stage.copy.keep();
    }
}

pub(super) fn apply(
    conn: &Connection,
    run: &RunRecord,
    a: &NodeAttempt,
    event: AttemptEvent,
    id: i64,
    staged: &mut Option<Staged>,
    now: i64,
) -> ResultOf<WorkflowEventApplication> {
    let AttemptEvent::Completed { mut port, output } = event else {
        return apply_attempt(conn, run, a, &event, now);
    };
    let active:bool=conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM node_runs n LEFT JOIN branch_tokens b USING(run_id,branch_id)
         WHERE n.run_id=?1 AND n.node_key=?2 AND n.branch_id=?3 AND n.attempt=?4 AND n.status='running'
         AND (n.branch_id='main' OR b.status='active'))",
        params![run.run_id,a.node_key,a.branch_id,a.attempt],|r|r.get(0))?;
    if active && run.status != RunStatus::Cancelling {
        let graph = pinned_graph(conn, run)?;
        let config = branches::config(&graph, &a.node_key)?;
        if let NodeConfig::Gate(cfg) = config {
            if !matches!(port.as_str(), "approved" | "rejected") {
                return Err(WorkflowRunError::InvalidEvent);
            }
            if !gates::authorized(conn, &run.run_id, a, cfg, id)? {
                port = "rejected".into();
            }
        }
        if config.snapshot().is_some() && successful(config, &port) {
            let current = graph::artifact_on(conn, &run.run_id)
                .map_err(gates::error)?
                .map_or(0, |a| a.revision.generation);
            let Some(stage) = staged.as_mut().filter(|s| s.generation == current) else {
                return apply_attempt(
                    conn,
                    run,
                    a,
                    &AttemptEvent::Failed {
                        error: "workflow snapshot failed".into(),
                    },
                    now,
                );
            };
            stage
                .copy
                .publish(conn, gates::key(&run.run_id, a), stage.generation)
                .map_err(gates::error)?;
            stage.published = true;
            if matches!(
                config,
                NodeConfig::Split(_) | NodeConfig::Foreach(_) | NodeConfig::Join(_)
            ) {
                branches::coordinate(conn, run, &graph, a, now)?;
                return Ok(WorkflowEventApplication::Applied);
            }
        }
    }
    apply_attempt(conn, run, a, &AttemptEvent::Completed { port, output }, now)
}
