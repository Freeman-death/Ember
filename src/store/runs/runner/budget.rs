//! Run-level accounting and durable budget notifications.
use super::*;

struct Limits {
    cost: Option<f64>,
    seconds: Option<i64>,
}

fn limits(settings: &Value, definition: &str) -> Result<Limits, WorkflowRunError> {
    let defaults: Value = serde_json::from_str(definition)?;
    let setting = |key: &str| settings.get(key).or_else(|| defaults.get(key));
    let cost = setting("max_cost_usd")
        .map(|n| {
            n.as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .ok_or(WorkflowRunError::InvalidBudget)
        })
        .transpose()?;
    let seconds = setting("max_wall_clock")
        .map(|n| {
            n.as_i64()
                .filter(|v| *v >= 0)
                .ok_or(WorkflowRunError::InvalidBudget)
        })
        .transpose()?;
    Ok(Limits { cost, seconds })
}

pub(super) fn validate(settings: &Value, definition: &str) -> Result<(), WorkflowRunError> {
    limits(settings, definition).map(|_| ())
}

impl Db {
    /// Check idle runs too, including runs waiting at a breakpoint.
    pub fn refresh_workflow_budgets(&self, now: i64) -> Result<(), WorkflowRunError> {
        let mut conn = self.lock()?;
        let mut stmt =
            conn.prepare("SELECT run_id FROM runs WHERE status IN ('running','waiting_input')")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut result = Ok(());
        for id in ids {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match refresh(&tx, &id, now) {
                Err(err) => result = Err(err),
                Ok(paused) => {
                    tx.commit()?;
                    if paused {
                        self.event_ready.notify_one();
                    }
                }
            }
        }
        result
    }
}

// Count each message only once even if multiple attempts share a thread.
// Cache and reasoning breakdowns are not additional input/output tokens.
fn usage(conn: &Connection, id: &str) -> Result<(i64, Option<f64>), WorkflowRunError> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(input_tokens),0) + COALESCE(SUM(output_tokens),0), SUM(cost_usd)
         FROM message_usage WHERE thread_id IN
         (SELECT thread_id FROM node_runs WHERE run_id=?1 AND thread_id IS NOT NULL)",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Return true only when this transaction newly paused the run.
pub(in crate::store) fn refresh(
    conn: &Connection,
    id: &str,
    now: i64,
) -> Result<bool, WorkflowRunError> {
    let run = get_run_on(conn, id)?.ok_or(WorkflowRunError::RunMissing)?;
    let (tokens, cost) = usage(conn, id)?;
    if run.tokens != tokens || run.cost_usd != cost {
        expect_changed(conn.execute(
            "UPDATE runs SET tokens=?2,cost_usd=?3,updated_at=?4 WHERE run_id=?1",
            params![id, tokens, cost, now],
        )?)?;
    }
    if !matches!(run.status, RunStatus::Running | RunStatus::WaitingInput) {
        return Ok(false);
    }
    let definition = get_version(conn, &run.def_id, run.def_version)?
        .ok_or(WorkflowRunError::InvalidPinnedGraph)?;
    // Pre-step-7 runs could be created with malformed settings. Pause
    // those runs without blocking unrelated work or rejecting settlement.
    let parsed = serde_json::from_str(&run.settings_json)
        .map_err(|_| WorkflowRunError::InvalidBudget)
        .and_then(|settings| limits(&settings, &definition.settings_json));
    let reason = match parsed {
        Err(_) => "invalid_budget",
        Ok(limits)
            if limits
                .cost
                .is_some_and(|max| cost.unwrap_or_default() >= max) =>
        {
            "max_cost_usd"
        }
        Ok(limits)
            if limits
                .seconds
                .is_some_and(|max| now.saturating_sub(run.created_at) >= max) =>
        {
            "max_wall_clock"
        }
        Ok(_) => return Ok(false),
    };
    expect_changed(conn.execute(
        "UPDATE runs SET status='paused',updated_at=?2 WHERE run_id=?1",
        params![id, now],
    )?)?;
    // A resume under the same exhausted limit constitutes another pause.
    let previous: Option<i64> = conn.query_row(
        "SELECT MAX(id) FROM events WHERE run_id=?1 AND kind='run.budget_paused'",
        [id],
        |r| r.get(0),
    )?;
    enqueue_follow_up(
        conn,
        id,
        "run.budget_paused",
        &serde_json::json!({"reason":reason,"previous":previous}),
        now,
    )?;
    Ok(true)
}
