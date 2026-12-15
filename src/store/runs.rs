//! Stored state for version-pinned workflow runs.

mod runner;

pub(super) use runner::refresh_run_budget;

pub use runner::{NewWorkflowRun, WorkflowEventApplication, WorkflowRunError};

use super::{Db, SqliteStoreError};
use rusqlite::{types::FromSqlError, Connection, OptionalExtension, Row};

macro_rules! sqlite_enum {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($variant),+
        }

        impl rusqlite::types::FromSql for $name {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                match value.as_str()? {
                    $($value => Ok(Self::$variant),)+
                    _ => Err(FromSqlError::InvalidType),
                }
            }
        }
    };
}

sqlite_enum!(RunMode {
    Auto => "auto",
    Step => "step",
});

sqlite_enum!(RunStatus {
    Pending => "pending",
    Running => "running",
    WaitingInput => "waiting_input",
    Paused => "paused",
    Cancelling => "cancelling",
    Succeeded => "succeeded",
    Failed => "failed",
    Escalated => "escalated",
    Cancelled => "cancelled",
});

sqlite_enum!(NodeRunStatus {
    AwaitingContinue => "awaiting_continue",
    Ready => "ready",
    Running => "running",
    Succeeded => "succeeded",
    Failed => "failed",
    Skipped => "skipped",
    Cancelled => "cancelled",
});

#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    pub run_id: String,
    pub def_id: String,
    pub def_version: i64,
    pub title: String,
    pub mode: RunMode,
    pub status: RunStatus,
    pub input_json: String,
    pub settings_json: String,
    pub created_by: String,
    /// Absent until cost is reported.
    pub cost_usd: Option<f64>,
    pub tokens: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRunRecord {
    pub run_id: String,
    pub def_id: String,
    pub def_version: i64,
    pub node_key: String,
    pub branch_id: String,
    pub attempt: i64,
    pub status: NodeRunStatus,
    pub port: Option<String>,
    pub input_json: Option<String>,
    pub output_json: Option<String>,
    pub prompt_override: Option<String>,
    pub role_version: Option<i64>,
    pub thread_id: Option<String>,
    pub error: Option<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeTraversalRecord {
    pub run_id: String,
    pub def_id: String,
    pub def_version: i64,
    pub edge_id: String,
    pub branch_id: String,
    pub count: i64,
}

impl Db {
    pub fn get_run(&self, run_id: &str) -> Result<Option<RunRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        get_run_on(&conn, run_id)
    }

    pub fn list_node_runs(&self, run_id: &str) -> Result<Vec<NodeRunRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, def_id, def_version, node_key, branch_id, attempt, status,
                    port, input_json, output_json, prompt_override, role_version, thread_id,
                    error, started_at, finished_at
             FROM node_runs WHERE run_id = ?1 ORDER BY node_key, branch_id, attempt",
        )?;
        let rows = stmt.query_map([run_id], node_run_record)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_edge_traversals(
        &self,
        run_id: &str,
    ) -> Result<Vec<EdgeTraversalRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, def_id, def_version, edge_id, branch_id, count
             FROM edge_traversals WHERE run_id = ?1 ORDER BY edge_id, branch_id",
        )?;
        let rows = stmt.query_map([run_id], |row| {
            Ok(EdgeTraversalRecord {
                run_id: row.get(0)?,
                def_id: row.get(1)?,
                def_version: row.get(2)?,
                edge_id: row.get(3)?,
                branch_id: row.get(4)?,
                count: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn get_run_on(conn: &Connection, run_id: &str) -> Result<Option<RunRecord>, SqliteStoreError> {
    Ok(conn
        .query_row(
            "SELECT run_id, def_id, def_version, title, mode, status, input_json,
                    settings_json, created_by, cost_usd, tokens, created_at, updated_at, finished_at
             FROM runs WHERE run_id = ?1",
            [run_id],
            run_record,
        )
        .optional()?)
}

fn run_record(row: &Row<'_>) -> rusqlite::Result<RunRecord> {
    Ok(RunRecord {
        run_id: row.get(0)?,
        def_id: row.get(1)?,
        def_version: row.get(2)?,
        title: row.get(3)?,
        mode: row.get(4)?,
        status: row.get(5)?,
        input_json: row.get(6)?,
        settings_json: row.get(7)?,
        created_by: row.get(8)?,
        cost_usd: row.get(9)?,
        tokens: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        finished_at: row.get(13)?,
    })
}

fn node_run_record(row: &Row<'_>) -> rusqlite::Result<NodeRunRecord> {
    Ok(NodeRunRecord {
        run_id: row.get(0)?,
        def_id: row.get(1)?,
        def_version: row.get(2)?,
        node_key: row.get(3)?,
        branch_id: row.get(4)?,
        attempt: row.get(5)?,
        status: row.get(6)?,
        port: row.get(7)?,
        input_json: row.get(8)?,
        output_json: row.get(9)?,
        prompt_override: row.get(10)?,
        role_version: row.get(11)?,
        thread_id: row.get(12)?,
        error: row.get(13)?,
        started_at: row.get(14)?,
        finished_at: row.get(15)?,
    })
}
