//! Run cancellation shares the join coordinator's per-attempt interrupt.
//! The executor retains ownership until its completion or failure arrives.
use super::*;

pub(super) fn request(
    conn: &Connection,
    run: &RunRecord,
    now: i64,
) -> Result<(), WorkflowRunError> {
    match run.status {
        RunStatus::Cancelling | RunStatus::Cancelled => return Ok(()),
        RunStatus::Succeeded | RunStatus::Failed | RunStatus::Escalated => {
            return Err(WorkflowRunError::InvalidTransition);
        }
        RunStatus::Pending | RunStatus::Running | RunStatus::WaitingInput | RunStatus::Paused => {}
    }

    let id = &run.run_id;
    expect_changed(conn.execute(
        "UPDATE runs SET status='cancelling', updated_at=?2 WHERE run_id=?1",
        params![id, now],
    )?)?;
    conn.execute(
        "UPDATE node_runs SET status='cancelled', finished_at=?2
         WHERE run_id=?1 AND status IN ('ready','awaiting_continue')",
        params![id, now],
    )?;
    conn.execute("DELETE FROM workflow_holds WHERE run_id=?1", [id])?;
    interrupt_running(conn, id, now)?;
    // All active tokens still left after interrupt_running were unstarted.
    conn.execute(
        "UPDATE branch_tokens SET status='cancelled'
         WHERE run_id=?1 AND status IN ('active','pending')",
        [id],
    )?;
    finish_if_drained(conn, id, now)
}

fn interrupt_running(conn: &Connection, run_id: &str, now: i64) -> Result<(), WorkflowRunError> {
    let mut stmt = conn.prepare(
        "SELECT n.node_key, n.branch_id, n.attempt, b.status
         FROM node_runs n LEFT JOIN branch_tokens b USING (run_id,branch_id)
         WHERE n.run_id=?1 AND n.status='running'
         ORDER BY n.node_key,n.branch_id,n.attempt",
    )?;
    let running = stmt
        .query_map([run_id], |row| {
            Ok((
                NodeAttempt {
                    node_key: row.get(0)?,
                    branch_id: row.get(1)?,
                    attempt: row.get(2)?,
                },
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (a, state) in running {
        if a.branch_id != "main" {
            // A join may already have requested this exact interrupt.
            if state.as_deref() == Some("cancelling") {
                continue;
            }
            expect_changed(conn.execute(
                "UPDATE branch_tokens SET status='cancelling'
                 WHERE run_id=?1 AND branch_id=?2 AND status='active'",
                params![run_id, a.branch_id],
            )?)?;
        }
        enqueue_follow_up(conn, run_id, "node.cancel_requested", &a, now)?;
    }
    Ok(())
}

pub(super) fn settle(
    conn: &Connection,
    run: &RunRecord,
    a: &NodeAttempt,
    now: i64,
) -> Result<(), WorkflowRunError> {
    expect_changed(conn.execute(
        "UPDATE node_runs SET status='cancelled', finished_at=?5
         WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND attempt=?4 AND status='running'",
        params![run.run_id, a.node_key, a.branch_id, a.attempt, now],
    )?)?;
    if a.branch_id != "main" {
        expect_changed(conn.execute(
            "UPDATE branch_tokens SET status='cancelled'
             WHERE run_id=?1 AND branch_id=?2 AND status='cancelling'",
            params![run.run_id, a.branch_id],
        )?)?;
    }
    finish_if_drained(conn, &run.run_id, now)
}

fn finish_if_drained(conn: &Connection, run_id: &str, now: i64) -> Result<(), WorkflowRunError> {
    let running: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM node_runs WHERE run_id=?1 AND status='running')",
        [run_id],
        |row| row.get(0),
    )?;
    let status = if running { "cancelling" } else { "cancelled" };
    expect_changed(conn.execute(
        "UPDATE runs SET status=?2, updated_at=?3, finished_at=?4
         WHERE run_id=?1 AND status='cancelling'",
        params![run_id, status, now, (!running).then_some(now)],
    )?)
}

// Built-ins own no external process or thread. Once the cancellation
// fence is committed, publication is impossible and they can drain now.
pub(super) fn acknowledge(
    conn: &Connection,
    run: &RunRecord,
    a: &NodeAttempt,
    now: i64,
) -> Result<WorkflowEventApplication, WorkflowRunError> {
    let status: NodeRunStatus = conn.query_row(
        "SELECT status FROM node_runs WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND attempt=?4",
        params![run.run_id,a.node_key,a.branch_id,a.attempt], |r| r.get(0)
    ).optional()?.ok_or(WorkflowRunError::NodeAttemptMissing)?;
    if status == NodeRunStatus::Cancelled {
        return Ok(WorkflowEventApplication::Unchanged);
    }
    if status != NodeRunStatus::Running {
        return Err(WorkflowRunError::InvalidTransition);
    }
    // Once an isolated agent owns the attempt, its interrupt or startup
    // recovery publishes the terminal event. Never announce cancellation
    // while the worker may still be completing an approved tool.
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_agent_jobs
         WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND attempt=?4 AND state='started')",
        params![run.run_id, a.node_key, a.branch_id, a.attempt],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(WorkflowEventApplication::Unchanged);
    }
    if run.status == RunStatus::Cancelling {
        settle(conn, run, a, now)?;
    } else if !branches::acknowledge_cancel(conn, run, &pinned_graph(conn, run)?, a, now)? {
        return Err(WorkflowRunError::InvalidTransition);
    }
    Ok(WorkflowEventApplication::Applied)
}
