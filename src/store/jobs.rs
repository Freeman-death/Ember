//! Job ledger methods (moved verbatim from store.rs, T00 Q5).

use super::errors::err;
use super::{now_unix, Db, JobRecord, SqliteStoreError};
use infinity_agent_core::message::{InputMessage, InputMessageContent};
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use rusqlite::{params, OptionalExtension};

impl Db {
    /// Insert dispatch intent. Returns true iff newly inserted.
    pub fn insert_job(&self, job: &JobRecord) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "INSERT OR IGNORE INTO jobs (thread_id, tool_call_id, provider_call_id, name, args_json, status, result_text, error_text, created_at, updated_at, delivered_at, worker_pid, executions, label, seconds) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                params![
                    job.thread_id, job.tool_call_id, job.provider_call_id, job.name,
                    job.args_json, job.status, job.result_text, job.error_text,
                    job.created_at, job.updated_at, job.delivered_at, job.worker_pid,
                    job.executions, job.label, job.seconds
                ],
            )
            .map_err(err)?;
        Ok(n == 1)
    }

    pub fn get_job(
        &self,
        thread_id: &str,
        tool_call_id: &str,
    ) -> Result<Option<JobRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT thread_id, tool_call_id, provider_call_id, name, args_json, status, result_text, error_text, created_at, updated_at, delivered_at, worker_pid, executions, label, seconds FROM jobs WHERE thread_id=?1 AND tool_call_id=?2",
                params![thread_id, tool_call_id],
                |r| {
                    Ok(JobRecord {
                        thread_id: r.get(0)?,
                        tool_call_id: r.get(1)?,
                        provider_call_id: r.get(2)?,
                        name: r.get(3)?,
                        args_json: r.get(4)?,
                        status: r.get(5)?,
                        result_text: r.get(6)?,
                        error_text: r.get(7)?,
                        created_at: r.get(8)?,
                        updated_at: r.get(9)?,
                        delivered_at: r.get(10)?,
                        worker_pid: r.get(11)?,
                        executions: r.get(12)?,
                        label: r.get(13)?,
                        seconds: r.get(14)?,
                    })
                },
            )
            .optional()
            .map_err(err)?;
        Ok(row)
    }

    pub fn pending_jobs_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<Vec<JobRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, tool_call_id, provider_call_id, name, args_json, status, result_text, error_text, created_at, updated_at, delivered_at, worker_pid, executions, label, seconds FROM jobs WHERE thread_id=?1 AND delivered_at IS NULL ORDER BY created_at ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                Ok(JobRecord {
                    thread_id: r.get(0)?,
                    tool_call_id: r.get(1)?,
                    provider_call_id: r.get(2)?,
                    name: r.get(3)?,
                    args_json: r.get(4)?,
                    status: r.get(5)?,
                    result_text: r.get(6)?,
                    error_text: r.get(7)?,
                    created_at: r.get(8)?,
                    updated_at: r.get(9)?,
                    delivered_at: r.get(10)?,
                    worker_pid: r.get(11)?,
                    executions: r.get(12)?,
                    label: r.get(13)?,
                    seconds: r.get(14)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// Transition dispatched -> running and count the execution exactly once.
    pub fn mark_job_running(
        &self,
        thread_id: &str,
        tool_call_id: &str,
        pid: i64,
    ) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE jobs SET status='running', worker_pid=?3, executions=executions+1, updated_at=?4 WHERE thread_id=?1 AND tool_call_id=?2 AND status='dispatched'",
                params![thread_id, tool_call_id, pid, now_unix()],
            )
            .map_err(err)?;
        Ok(n == 1)
    }

    pub fn set_job_pid(
        &self,
        thread_id: &str,
        tool_call_id: &str,
        pid: i64,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE jobs SET worker_pid=?3, updated_at=?4 WHERE thread_id=?1 AND tool_call_id=?2",
            params![thread_id, tool_call_id, pid, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn complete_job(
        &self,
        thread_id: &str,
        tool_call_id: &str,
        result: &str,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE jobs SET status='done', result_text=?3, updated_at=?4 WHERE thread_id=?1 AND tool_call_id=?2",
            params![thread_id, tool_call_id, result, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn fail_job(
        &self,
        thread_id: &str,
        tool_call_id: &str,
        error: &str,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE jobs SET status='failed', error_text=?3, updated_at=?4 WHERE thread_id=?1 AND tool_call_id=?2",
            params![thread_id, tool_call_id, error, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn mark_job_delivered(
        &self,
        thread_id: &str,
        tool_call_id: &str,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE jobs SET delivered_at=?3, updated_at=?3 WHERE thread_id=?1 AND tool_call_id=?2 AND delivered_at IS NULL",
            params![thread_id, tool_call_id, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    // ---- thread scopes (Ember-owned ledger) ----

    /// Build the Infinity input message carrying a job's tool result.
    pub fn job_result_message(job: &JobRecord) -> InputMessage {
        let text = if job.status == "failed" {
            format!(
                "Error: delayed job '{}' failed: {}",
                job.label,
                job.error_text
                    .clone()
                    .unwrap_or_else(|| "unknown error".into())
            )
        } else {
            job.result_text
                .clone()
                .unwrap_or_else(|| format!("delayed job '{}' completed", job.label))
        };
        InputMessage {
            content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
                id: job.tool_call_id.clone(),
                call_id: job.provider_call_id.clone(),
                content: vec![ToolResultContent::Text(Text { text })],
            })),
            group_id: ThreadId::from(job.thread_id.clone()),
            metadata: None,
            synthetic: None,
            display_as: None,
            subscription: false,
        }
    }
}
