//! Durable handoff to the isolated workflow runtime. A started job is never
//! relaunched after an ambiguous crash, even if its last tool was a write.
mod review;
use super::*;
use crate::safety::trust;
use crate::workflow::def::AgentConfig;
use crate::workflow::runner::branches::reference;

type ResultOf<T> = Result<T, WorkflowRunError>;
const INVALID: WorkflowRunError = WorkflowRunError::InvalidTransition;

pub(crate) struct AgentJob {
    id: i64,
    pub(crate) brief: String,
    pub(crate) role: String,
    pub(crate) version: i64,
    pub(crate) model: Option<String>,
    pub(crate) deadline: i64,
}

fn render(conn: &Connection, work: &Work, template: &str) -> ResultOf<Option<(String, bool)>> {
    let mut tainted = false;
    let mut brief = String::new();
    let mut rest = template;
    while let Some((before, tail)) = rest.split_once("{{") {
        brief.push_str(before);
        let Some((name, after)) = tail.split_once("}}") else {
            return Ok(None);
        };
        let value = match name.trim() {
            "item" => Some(work.input.clone()),
            path if path.starts_with("item.") => reference::<WorkflowRunError>(
                &format!("{{{{run.input.{}}}}}", &path[5..]),
                &work.input,
                |_| Ok(None),
            )?,
            path => reference(&format!("{{{{{path}}}}}"), &work.run_input, |key| {
                lookup(conn, &work.attempt.run_id, &work.attempt.branch_id, key)
            })?,
        };
        tainted |= value.as_ref().is_some_and(|v| !trust::structured(v));
        match value {
            Some(Value::String(text)) => brief.push_str(&text),
            Some(value) => brief.push_str(&value.to_string()),
            None => return Ok(None),
        }
        if brief.len() > 65536 {
            return Ok(None);
        }
        rest = after;
    }
    brief.push_str(rest);
    Ok((brief.len() <= 65536).then_some((brief, tainted)))
}

pub(super) fn enqueue(
    conn: &Connection,
    w: &Work,
    cfg: &AgentConfig,
    now: i64,
) -> ResultOf<Option<WorkflowEventApplication>> {
    let a = &w.attempt;
    let identity = params![a.run_id, a.node_key, a.branch_id, a.attempt];
    if conn.query_row("SELECT EXISTS(SELECT 1 FROM workflow_agent_jobs WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND attempt=?4)",identity,|r|r.get::<_,bool>(0))?{
        return Ok(Some(WorkflowEventApplication::Unchanged))
    }
    if cfg.role == "main" {
        return Ok(None);
    }
    let version = conn
        .query_row(
            "SELECT version,budgets_json FROM agent_roles WHERE role=?1 AND
        ((?2 IS NULL AND status='active') OR version=?2)",
            params![cfg.role, a.role_version],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((version, budgets)) = version else {
        return Ok(None);
    };
    let (mut brief, tainted) = match a
        .prompt_override
        .as_deref()
        .or(cfg.brief_template.as_deref())
    {
        Some(template) => match render(conn, w, template) {
            Ok(Some(s)) => s,
            Ok(None) | Err(WorkflowRunError::InvalidPinnedGraph) => return Ok(None),
            Err(err) => return Err(err),
        },
        None => (w.input.to_string(), !trust::structured(&w.input)),
    };
    if cfg.role == "reviewer"
        && crate::workflow::graph::artifact_on(conn, &a.run_id)
            .map_err(gates::error)?
            .is_some()
    {
        brief.push_str("\nReview the supplied snapshot. Only ok records a passing review. Use fail if you cannot inspect it or find blocking issues.");
    }
    brief.push_str("\nFinish with complete_node. Allowed ports: ok, fail");
    for port in &cfg.ports {
        brief.push_str(", ");
        brief.push_str(port);
    }
    if let Some(schema) = &cfg.output_schema {
        brief.push_str("\nOutputs JSON schema: ");
        brief.push_str(&schema.to_string());
    }
    if brief.len() > 65536 {
        return Ok(None);
    }
    let secs = cfg.timeout_secs.map_or(3600, |n| n.get());
    let budgets: Value = serde_json::from_str(&budgets)?;
    let secs = match budgets.get("wall_clock").map(Value::as_u64) {
        Some(Some(0)) | None => secs,
        Some(Some(limit)) => secs.min(limit),
        Some(None) => return Ok(None),
    };
    let Some(deadline) = i64::try_from(secs).ok().and_then(|s| now.checked_add(s)) else {
        return Ok(None);
    };
    conn.execute("UPDATE node_runs SET role=?5,role_version=?6 WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND attempt=?4",
        params![a.run_id,a.node_key,a.branch_id,a.attempt,cfg.role,version])?;
    conn.execute("INSERT INTO workflow_agent_jobs(run_id,node_key,branch_id,attempt,state,deadline,brief) VALUES(?1,?2,?3,?4,'queued',?5,?6)",
        params![a.run_id,a.node_key,a.branch_id,a.attempt,deadline,brief])?;
    conn.execute(
        "INSERT INTO brief_trust(run_id,node_key,branch_id,attempt,tainted)
       VALUES(?1,?2,?3,?4,?5)",
        params![a.run_id, a.node_key, a.branch_id, a.attempt, tainted],
    )?;
    if cfg.role == "reviewer" {
        review::pin(conn, a, version, now)?;
    }
    Ok(Some(WorkflowEventApplication::Applied))
}

fn active(conn: &Connection, thread: &str, now: i64) -> ResultOf<i64> {
    conn.query_row(
        "SELECT job_id FROM live_agent_calls WHERE thread_id=?1 AND deadline>?2",
        params![thread, now],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(INVALID)
}

fn identity(conn: &Connection, id: i64) -> ResultOf<(String, NodeAttempt)> {
    Ok(conn.query_row("SELECT run_id,node_key,branch_id,attempt FROM workflow_agent_jobs WHERE rowid=?1 AND state='started'",[id],|r|
        Ok((r.get(0)?,NodeAttempt{node_key:r.get(1)?,branch_id:r.get(2)?,attempt:r.get(3)?})))?)
}

fn settle(conn: &Connection, id: i64, kind: &str, mut payload: Value, now: i64) -> ResultOf<()> {
    let (run, a) = identity(conn, id)?;
    let key = format!(
        "workflow:execution:v1:{}",
        serde_json::to_string(&(&run, &a))?
    );
    payload["node_key"] = a.node_key.into();
    payload["branch_id"] = a.branch_id.into();
    payload["attempt"] = a.attempt.into();
    let (role, version): (String, i64) = conn.query_row(
        "SELECT n.role,n.role_version FROM workflow_agent_jobs j
         JOIN node_runs n USING(run_id,node_key,branch_id,attempt) WHERE j.rowid=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    payload["role"] = role.into();
    payload["role_version"] = version.into();
    let event = NewEvent::new(Some(run), kind, payload.to_string(), key, now);
    if !matches!(enqueue_event_on(conn, &event)?, EnqueueResult::Inserted(_)) {
        return Err(WorkflowRunError::EventNotInserted);
    }
    conn.execute(
        "UPDATE workflow_agent_jobs SET state='settled',brief='' WHERE rowid=?1",
        [id],
    )?;
    Ok(())
}

impl Db {
    pub fn is_workflow_thread(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        Ok(self.lock()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_scopes WHERE thread_id=?1 AND run_id IS NOT NULL)",
            [thread_id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn agent_active(&self, thread: &str) -> bool {
        self.lock()
            .is_ok_and(|conn| active(&conn, thread, crate::store::now_unix()).is_ok())
    }

    pub(crate) fn agent_config(&self, thread_id: &str) -> ResultOf<AgentConfig> {
        let conn = self.lock()?;
        let (run, a) = identity(&conn, active(&conn, thread_id, crate::store::now_unix())?)?;
        let run = get_run_on(&conn, &run)?.ok_or(INVALID)?;
        let node = pinned_graph(&conn, &run)?
            .nodes
            .into_iter()
            .find(|n| n.node_key == a.node_key)
            .ok_or(INVALID)?;
        match node.config {
            NodeConfig::Agent(cfg) => Ok(cfg),
            _ => Err(INVALID),
        }
    }

    pub(crate) fn complete_agent(
        &self,
        thread_id: &str,
        port: &str,
        summary: &str,
        outputs: &Value,
        now: i64,
    ) -> ResultOf<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = active(&tx, thread_id, now)?;
        let port = review::record(&tx, id, thread_id, port, summary)?;
        settle(
            &tx,
            id,
            NODE_COMPLETED,
            serde_json::json!({"port":port,"summary":summary,"output":outputs}),
            now,
        )?;
        tx.commit()?;
        self.event_ready.notify_one();
        Ok(())
    }

    // Called once by the sole daemon owner before admitting work, and again
    // when stopping. Never replay an attempt whose last side effect is unknown.
    pub(crate) fn interrupt_started_agents(&self) -> ResultOf<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids = tx
            .prepare("SELECT rowid FROM workflow_agent_jobs WHERE state='started'")?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let interrupted = !ids.is_empty();
        for id in ids {
            settle(
                &tx,
                id,
                NODE_FAILED,
                serde_json::json!({"error":"agent_interrupted"}),
                crate::store::now_unix(),
            )?;
        }
        tx.commit()?;
        if interrupted {
            self.event_ready.notify_one();
        }
        Ok(())
    }

    pub(crate) fn take_agent_job(&self) -> ResultOf<Option<AgentJob>> {
        let conn = self.lock()?;
        let Some(job) = conn
            .query_row(
                "SELECT j.rowid,j.brief,n.role,n.role_version,n.model_override,j.deadline
            FROM workflow_agent_jobs j JOIN node_runs n USING(run_id,node_key,branch_id,attempt)
            JOIN runs r USING(run_id) WHERE j.state='queued'
            AND n.status='running' AND r.status IN ('running','waiting_input')
            AND (n.branch_id='main' OR EXISTS(SELECT 1 FROM branch_tokens b WHERE b.run_id=n.run_id
                AND b.branch_id=n.branch_id AND b.status='active'))
            ORDER BY j.deadline LIMIT 1",
                [],
                |r| {
                    Ok(AgentJob {
                        id: r.get(0)?,
                        brief: r.get(1)?,
                        role: r.get(2)?,
                        version: r.get(3)?,
                        model: r.get(4)?,
                        deadline: r.get(5)?,
                    })
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        expect_changed(conn.execute(
            "UPDATE workflow_agent_jobs SET state='started' WHERE rowid=?1 AND state='queued'",
            [job.id],
        )?)?;
        Ok(Some(job))
    }

    pub(crate) fn bind_agent(&self, job: &AgentJob, thread: &str) -> ResultOf<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (run, a) = identity(&tx, job.id)?;
        // A pause may arrive after claim. It holds queued work but already
        // claimed agents can finish. The live view checks cancellation below.
        Self::ensure_scope_row(&tx, thread, "root")?;
        expect_changed(tx.execute("UPDATE thread_scopes SET agent_role=?2,agent_role_version=?3,run_id=?4,node_key=?5,branch_id=?6,attempt=?7 WHERE thread_id=?1 AND run_id IS NULL AND parent_thread_id IS NULL",
            params![thread,job.role,job.version,run,a.node_key,a.branch_id,a.attempt])?)?;
        expect_changed(tx.execute("UPDATE node_runs SET thread_id=?1 WHERE run_id=?2 AND node_key=?3 AND branch_id=?4 AND attempt=?5 AND thread_id IS NULL",
            params![thread,run,a.node_key,a.branch_id,a.attempt])?)?;
        trust::bind(&tx, thread, job.role == "reviewer")?;
        if active(&tx, thread, crate::store::now_unix())? != job.id {
            return Err(INVALID);
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn agent_pending(&self, job: &AgentJob) -> ResultOf<bool> {
        Ok(self.lock()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM workflow_agent_jobs WHERE rowid=?1 AND state='started')",
            [job.id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn fail_agent(&self, job: &AgentJob, reason: &str, now: i64) -> ResultOf<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workflow_agent_jobs WHERE rowid=?1 AND state='started')",
            [job.id],
            |r| r.get::<_, bool>(0),
        )? {
            settle(
                &tx,
                job.id,
                NODE_FAILED,
                serde_json::json!({"error":reason}),
                now,
            )?;
            tx.commit()?;
            self.event_ready.notify_one();
        }
        Ok(())
    }
}
