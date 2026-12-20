//! Apply trusted persisted commands in the same transaction as their effects.
use super::*;
use WorkflowRunError::{InvalidEvent, InvalidTransition};

type ControlResult<T> = Result<T, WorkflowRunError>;

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Continue {
        node_key: Option<String>,
        branch_id: Option<String>,
    },
    Skip {
        node_key: String,
        branch_id: Option<String>,
        port: String,
    },
    Rerun {
        node_key: String,
        branch_id: Option<String>,
        prompt_override: Option<String>,
        role_version: Option<i64>,
        model_override: Option<String>,
    },
    Mode {
        mode: Mode,
    },
    Pause {},
    Resume {},
    Cancel {},
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    Auto,
    Step,
}

struct Control<'a> {
    conn: &'a Connection,
    run: &'a RunRecord,
    event_id: i64,
    now: i64,
}

pub(super) fn apply(
    conn: &Connection,
    run: &RunRecord,
    event_id: i64,
    command: &Command,
    now: i64,
) -> ControlResult<WorkflowEventApplication> {
    let changed = conn.execute(
        "INSERT INTO workflow_commands(event_id,run_id,applied_at) VALUES (?1,?2,?3)
         ON CONFLICT(event_id) DO NOTHING",
        params![event_id, run.run_id, now],
    )?;
    if changed == 0 {
        return Ok(WorkflowEventApplication::Unchanged);
    }
    let ctx = Control {
        conn,
        run,
        event_id,
        now,
    };
    let active = matches!(run.status, RunStatus::Running | RunStatus::WaitingInput);
    match command {
        Command::Cancel {} => cancel::request(conn, run, now)?,
        Command::Pause {} if active => ctx.status("paused")?,
        Command::Resume {} if run.status == RunStatus::Paused => ctx.status("running")?,
        Command::Mode { mode } if active => ctx.mode(mode)?,
        Command::Continue {
            node_key,
            branch_id,
        } if active => {
            let a = ctx.select(node_key.as_deref(), branch_id.as_deref(), true)?;
            ctx.activate(&a)?;
            branches::begin(conn, run, &a, now)?;
            // Continue admits one attempt directly. Persist its wakeup before
            // acknowledging the command so a crash cannot strand running work.
            if conn.query_row(
                "SELECT status='running' FROM node_runs WHERE run_id=?1 AND node_key=?2
                 AND branch_id=?3 AND attempt=?4",
                params![run.run_id, a.node_key, a.branch_id, a.attempt],
                |r| r.get::<_, bool>(0),
            )? {
                ctx.notify(NODE_READY, &a)?;
            }
        }
        Command::Skip {
            node_key,
            branch_id,
            port,
        } if active => {
            let a = ctx.select(Some(node_key), branch_id.as_deref(), false)?;
            ctx.skip(&a, port)?;
        }
        Command::Rerun {
            node_key,
            branch_id,
            prompt_override,
            role_version,
            model_override,
        } if active => {
            ctx.rerun(
                node_key,
                branch_id.as_deref(),
                prompt_override.as_deref(),
                *role_version,
                model_override.as_deref(),
            )?;
        }
        _ => return Err(InvalidTransition),
    }
    Ok(WorkflowEventApplication::Applied)
}

// Sibling tokens can be running while another is held. Recompute after every
// change, including resume and cancellation of the last held sibling.
pub(super) fn sync_status(conn: &Connection, run_id: &str) -> ControlResult<()> {
    conn.execute(
        "DELETE FROM workflow_holds WHERE run_id=?1 AND NOT EXISTS (
            SELECT 1 FROM node_runs n WHERE n.run_id=?1 AND n.node_key=workflow_holds.node_key
              AND n.branch_id=workflow_holds.branch_id AND n.attempt=workflow_holds.attempt
              AND n.status='awaiting_continue')",
        [run_id],
    )?;
    conn.execute(
        "UPDATE runs SET status=CASE WHEN EXISTS (
           SELECT 1 FROM node_runs WHERE run_id=?1 AND status='awaiting_continue')
           OR EXISTS (SELECT 1 FROM events e JOIN node_runs n ON n.run_id=e.run_id
             AND n.node_key=json_extract(e.payload_json,'$.node_key')
             AND n.branch_id=json_extract(e.payload_json,'$.branch_id')
             AND n.attempt=json_extract(e.payload_json,'$.attempt')
             WHERE e.kind='node.gate_requested' AND e.run_id=?1 AND n.status='running')
           THEN 'waiting_input' ELSE 'running' END
         WHERE run_id=?1 AND status IN ('running','waiting_input')",
        [run_id],
    )?;
    Ok(())
}

fn breakpoint(conn: &Connection, run: &RunRecord, a: &NodeAttempt) -> ControlResult<bool> {
    Ok(conn.query_row(
        "SELECT break_before FROM workflow_nodes WHERE def_id=?1 AND version=?2 AND node_key=?3",
        params![run.def_id, run.def_version, a.node_key],
        |r| r.get(0),
    )?)
}

fn hold(conn: &Connection, run: &RunRecord, a: &NodeAttempt, reason: &str) -> ControlResult<()> {
    expect_changed(conn.execute(
        "UPDATE node_runs SET status='awaiting_continue' WHERE run_id=?1 AND node_key=?2
         AND branch_id=?3 AND attempt=?4 AND status='ready'",
        params![run.run_id, a.node_key, a.branch_id, a.attempt],
    )?)?;
    expect_changed(conn.execute(
        "INSERT INTO workflow_holds(run_id,node_key,branch_id,attempt,reason)
         VALUES (?1,?2,?3,?4,?5)",
        params![run.run_id, a.node_key, a.branch_id, a.attempt, reason],
    )?)
}

const WAITING: &str = "node.awaiting_continue";

pub(super) fn hold_if_needed(
    conn: &Connection,
    run: &RunRecord,
    a: &NodeAttempt,
    now: i64,
    after_rerun: bool,
) -> ControlResult<bool> {
    let reason = if after_rerun {
        Some("rerun")
    } else if breakpoint(conn, run, a)? {
        Some("breakpoint")
    } else if run.mode == RunMode::Step {
        Some("step")
    } else {
        None
    };
    if let Some(reason) = reason {
        hold(conn, run, a, reason)?;
        enqueue_follow_up(conn, &run.run_id, WAITING, a, now)?;
    }
    Ok(reason.is_some())
}

fn identity(r: &rusqlite::Row<'_>) -> rusqlite::Result<NodeAttempt> {
    Ok(NodeAttempt {
        node_key: r.get(0)?,
        branch_id: r.get(1)?,
        attempt: r.get(2)?,
    })
}

impl Control<'_> {
    fn status(&self, status: &str) -> ControlResult<()> {
        expect_changed(self.conn.execute(
            "UPDATE runs SET status=?2,updated_at=?3 WHERE run_id=?1",
            params![self.run.run_id, status, self.now],
        )?)
    }

    fn select(
        &self,
        node: Option<&str>,
        branch: Option<&str>,
        held_only: bool,
    ) -> ControlResult<NodeAttempt> {
        let mut stmt = self.conn.prepare(
            "SELECT node_key,branch_id,attempt FROM node_runs WHERE run_id=?1
             AND (status='awaiting_continue' OR (NOT ?4 AND status='ready'))
             AND (?2 IS NULL OR node_key=?2) AND (?3 IS NULL OR branch_id=?3)
             ORDER BY rowid LIMIT 2",
        )?;
        let mut rows =
            stmt.query_map(params![self.run.run_id, node, branch, held_only], identity)?;
        let first = rows.next().transpose()?.ok_or(InvalidTransition)?;
        if node.is_some() && rows.next().transpose()?.is_some() {
            return Err(InvalidTransition);
        }
        Ok(first)
    }

    fn activate(&self, a: &NodeAttempt) -> ControlResult<()> {
        expect_changed(self.conn.execute(
            "UPDATE node_runs SET status='running',started_at=?5 WHERE run_id=?1 AND node_key=?2
             AND branch_id=?3 AND attempt=?4 AND status IN ('ready','awaiting_continue')",
            params![
                self.run.run_id,
                a.node_key,
                a.branch_id,
                a.attempt,
                self.now
            ],
        )?)?;
        touch_run(self.conn, &self.run.run_id, self.now)
    }

    fn skip(&self, a: &NodeAttempt, port: &str) -> ControlResult<()> {
        // Skip cannot supply an approval or invent a branch outcome.
        let allowed: bool = self.conn.query_row(
            "SELECT kind IN ('start','agent','command','condition','notify','end')
             FROM workflow_nodes WHERE def_id=?1 AND version=?2 AND node_key=?3",
            params![self.run.def_id, self.run.def_version, a.node_key],
            |row| row.get(0),
        )?;
        if !allowed
            || branches::config(&pinned_graph(self.conn, self.run)?, &a.node_key)?
                .snapshot()
                .is_some()
        {
            return Err(InvalidTransition);
        }
        self.activate(a)?;
        let settlement = Settlement {
            status: "skipped",
            port,
            output: Some(&Value::Null),
            error: None,
        };
        apply_settlement(self.conn, self.run, a, &settlement, self.now)?;
        // Skipping never invoked the executor.
        expect_changed(self.conn.execute(
            "UPDATE node_runs SET started_at=NULL WHERE run_id=?1 AND node_key=?2
             AND branch_id=?3 AND attempt=?4 AND status='skipped'",
            params![self.run.run_id, a.node_key, a.branch_id, a.attempt],
        )?)
    }

    fn mode(&self, mode: &Mode) -> ControlResult<()> {
        let (name, query) = match mode {
            Mode::Step => (
                "step",
                "SELECT node_key,branch_id,attempt FROM node_runs
                WHERE run_id=?1 AND status='ready' ORDER BY rowid",
            ),
            Mode::Auto => (
                "auto",
                "SELECT node_key,branch_id,attempt FROM workflow_holds
                WHERE run_id=?1 AND reason='step' ORDER BY rowid",
            ),
        };
        let mut stmt = self.conn.prepare(query)?;
        let attempts = stmt
            .query_map([&self.run.run_id], identity)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for a in attempts {
            let kind = match mode {
                Mode::Step => {
                    let reason = if breakpoint(self.conn, self.run, &a)? {
                        "breakpoint"
                    } else {
                        "step"
                    };
                    hold(self.conn, self.run, &a, reason)?;
                    WAITING
                }
                Mode::Auto => {
                    expect_changed(self.conn.execute(
                        "UPDATE node_runs SET status='ready' WHERE run_id=?1 AND node_key=?2
                         AND branch_id=?3 AND attempt=?4 AND status='awaiting_continue'",
                        params![self.run.run_id, a.node_key, a.branch_id, a.attempt],
                    )?)?;
                    NODE_READY
                }
            };
            self.notify(kind, &a)?;
        }
        expect_changed(self.conn.execute(
            "UPDATE runs SET mode=?2,updated_at=?3 WHERE run_id=?1",
            params![self.run.run_id, name, self.now],
        )?)
    }

    // The same unstarted attempt may switch between step and auto repeatedly.
    fn notify(&self, kind: &str, a: &NodeAttempt) -> ControlResult<()> {
        let key = format!(
            "workflow:mode:{}",
            serde_json::to_string(&(self.event_id, kind, a))?
        );
        let event = NewEvent::new(
            Some(self.run.run_id.clone()),
            kind,
            serde_json::to_string(a)?,
            key,
            self.now,
        );
        match enqueue_event_on(self.conn, &event)? {
            EnqueueResult::Inserted(_) => Ok(()),
            EnqueueResult::Duplicate => Err(WorkflowRunError::EventNotInserted),
        }
    }
}

impl Control<'_> {
    fn rerun_target(
        &self,
        node: &str,
        branch: Option<&str>,
        model: Option<&str>,
    ) -> ControlResult<NodeAttempt> {
        // Resolve the branch from live work only. A settled sibling cannot
        // re-enter a join, and an in-flight executor keeps its ownership.
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT n.branch_id FROM node_runs n
             JOIN node_runs live USING(run_id,branch_id)
             WHERE n.run_id=?1 AND n.node_key=?2 AND (?3 IS NULL OR n.branch_id=?3)
               AND n.status IN ('succeeded','failed','skipped')
               AND live.status IN ('ready','awaiting_continue') LIMIT 2",
        )?;
        let candidates = stmt
            .query_map(params![self.run.run_id, node, branch], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let [branch] = candidates.as_slice() else {
            return Err(InvalidTransition);
        };
        let previous = self.conn
            .query_row(
            "SELECT n.node_key,n.branch_id,n.attempt FROM node_runs n
             JOIN workflow_nodes d ON d.def_id=n.def_id AND d.version=n.def_version AND d.node_key=n.node_key
             WHERE n.run_id=?1 AND n.node_key=?2 AND n.branch_id=?3
             AND n.status IN ('succeeded','failed','skipped')
             AND (?4 IS NULL OR d.kind='agent') AND d.kind NOT IN ('split','foreach','join','end')
             ORDER BY n.attempt DESC LIMIT 1",
            params![self.run.run_id, node, branch, model],
            identity,
        )
        .optional()?
        .ok_or(InvalidTransition)?;
        Ok(previous)
    }

    fn rerun(
        &self,
        node: &str,
        branch: Option<&str>,
        prompt: Option<&str>,
        role: Option<i64>,
        model: Option<&str>,
    ) -> ControlResult<()> {
        if role.is_some_and(|v| v <= 0)
            || model.is_some_and(|id| {
                id.is_empty() || id.chars().any(|c| c.is_control() || c.is_whitespace())
            })
        {
            return Err(InvalidEvent);
        }
        let previous = self.rerun_target(node, branch, model)?;
        let branch = previous.branch_id.as_str();
        let next = next_attempt(self.conn, self.run, branch, node)?;
        expect_changed(self.conn.execute(
            "UPDATE node_runs SET status='cancelled',finished_at=?3 WHERE run_id=?1 AND branch_id=?2
             AND status IN ('ready','awaiting_continue')",
            params![self.run.run_id, branch, self.now],
        )?)?;
        expect_changed(self.conn.execute(
            "INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status,
             input_json,prompt_override,role_version,started_at,model_override)
             SELECT run_id,def_id,def_version,node_key,branch_id,?5,'running',input_json,
             COALESCE(?6,prompt_override),?7,?8,?9 FROM node_runs
             WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND attempt=?4",
            params![
                self.run.run_id,
                node,
                branch,
                previous.attempt,
                next.attempt,
                prompt,
                role,
                self.now,
                model
            ],
        )?)?;
        expect_changed(self.conn.execute(
            "INSERT INTO workflow_reruns(run_id,node_key,branch_id,attempt,predecessor_attempt)
             VALUES (?1,?2,?3,?4,?5)",
            params![
                self.run.run_id,
                node,
                branch,
                next.attempt,
                previous.attempt
            ],
        )?)?;
        self.notify(NODE_READY, &next)?;
        touch_run(self.conn, &self.run.run_id, self.now)
    }
}

pub(super) fn is_rerun(conn: &Connection, run: &RunRecord, a: &NodeAttempt) -> ControlResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_reruns WHERE run_id=?1 AND node_key=?2
          AND branch_id=?3 AND attempt=?4)",
        params![run.run_id, a.node_key, a.branch_id, a.attempt],
        |r| r.get(0),
    )?)
}
