//! SQLite-backed Infinity stores plus Ember's durable job ledger.
//!
//! `ConversationStore` + `StateStore` are implemented directly against
//! SQLite (WAL mode, busy timeout) so a killed process can restart, reattach
//! to the same thread, and reconcile in-flight work from the ledger instead
//! of rerunning it. The job ledger is Ember-owned: Infinity intentionally
//! knows nothing about it. Dispatch intent is persisted *before* an async
//! job is handed to the external worker process, and delivery is marked
//! only after the tool result has been sent back into the thread; if the
//! process dies between send and mark, redelivery uses the same stable
//! dedup id and the runtime deduplicates against history.

use async_trait::async_trait;
use infinity_agent_core::message::{InfinityMessage, InputMessage, InputMessageContent};
use infinity_agent_core::system::UserChoice;
use infinity_agent_core::traits::{ConversationStore, SpawnContext, StateStore};
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug)]
pub struct SqliteStoreError(pub String);
impl std::fmt::Display for SqliteStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sqlite store: {}", self.0)
    }
}
impl std::error::Error for SqliteStoreError {}
fn err(e: impl std::fmt::Display) -> SqliteStoreError {
    SqliteStoreError(e.to_string())
}

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    pub path: std::path::PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JobRecord {
    pub thread_id: String,
    pub tool_call_id: String,
    pub provider_call_id: Option<String>,
    pub name: String,
    pub args_json: String,
    pub status: String, // dispatched | running | done | failed
    pub result_text: Option<String>,
    pub error_text: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub delivered_at: Option<i64>,
    pub worker_pid: Option<i64>,
    pub executions: i64,
    pub label: String,
    pub seconds: i64,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS threads (
    thread_id TEXT PRIMARY KEY,
    parent_thread_id TEXT,
    root_thread_id TEXT NOT NULL,
    spawn_message_order INTEGER,
    spawn_tool_call_id TEXT,
    closed INTEGER NOT NULL DEFAULT 0,
    is_subscription INTEGER NOT NULL DEFAULT 0,
    is_compaction INTEGER NOT NULL DEFAULT 0,
    fresh_context INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS messages (
    thread_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    dedup_id TEXT NOT NULL,
    message_json TEXT NOT NULL,
    PRIMARY KEY (thread_id, ord)
);
CREATE TABLE IF NOT EXISTS compactions (
    thread_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    up_to_order INTEGER NOT NULL,
    summary TEXT NOT NULL,
    PRIMARY KEY (thread_id, ord)
);
CREATE TABLE IF NOT EXISTS processed_ids (
    thread_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    PRIMARY KEY (thread_id, message_id)
);
CREATE TABLE IF NOT EXISTS metadata (
    root_thread_id TEXT PRIMARY KEY,
    value_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS subscriptions (
    thread_id TEXT NOT NULL,
    tool_call_id TEXT NOT NULL,
    PRIMARY KEY (thread_id, tool_call_id)
);
CREATE TABLE IF NOT EXISTS pending_choices (
    thread_id TEXT NOT NULL,
    choice_id TEXT NOT NULL,
    choice_json TEXT NOT NULL,
    PRIMARY KEY (thread_id, choice_id)
);
CREATE TABLE IF NOT EXISTS jobs (
    thread_id TEXT NOT NULL,
    tool_call_id TEXT NOT NULL,
    provider_call_id TEXT,
    name TEXT NOT NULL,
    args_json TEXT NOT NULL,
    status TEXT NOT NULL,
    result_text TEXT,
    error_text TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    delivered_at INTEGER,
    worker_pid INTEGER,
    executions INTEGER NOT NULL DEFAULT 0,
    label TEXT NOT NULL DEFAULT '',
    seconds INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (thread_id, tool_call_id)
);
"#;

impl Db {
    pub fn open(path: &Path) -> Result<Db, SqliteStoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(err)?;
        }
        let conn = Connection::open(path).map_err(err)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(err)?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(err)?;
        conn.execute_batch(SCHEMA).map_err(err)?;
        Ok(Db {
            conn: Arc::new(Mutex::new(conn)),
            path: path.to_path_buf(),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, SqliteStoreError> {
        self.conn.lock().map_err(|_| err("mutex poisoned"))
    }

    // ---- job ledger (Ember-owned) ----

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

#[derive(Clone)]
pub struct SqliteConversationStore(pub Db);
#[derive(Clone)]
pub struct SqliteStateStore(pub Db);

#[async_trait]
impl ConversationStore for SqliteConversationStore {
    type Error = SqliteStoreError;

    async fn ensure_root_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO threads (thread_id, parent_thread_id, root_thread_id) VALUES (?1, NULL, ?1)",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn thread_exists(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        let conn = self.0.lock()?;
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE thread_id=?1",
                params![thread_id.as_str()],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n > 0)
    }

    async fn load_history_up_to(
        &self,
        session_id: &ThreadId<str>,
        start_from: Option<i64>,
        up_to: Option<i64>,
    ) -> Result<Vec<InfinityMessage>, Self::Error> {
        let start = start_from.unwrap_or(0).max(0);
        let limit: i64 = match up_to {
            Some(u) => (u - start).max(0),
            None => -1,
        };
        let conn = self.0.lock()?;
        let mut stmt = conn
            .prepare("SELECT message_json FROM messages WHERE thread_id=?1 ORDER BY ord ASC LIMIT ?2 OFFSET ?3")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![session_id.as_str(), limit, start], |r| {
                r.get::<_, String>(0)
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            let json = row.map_err(err)?;
            let msg: InfinityMessage = serde_json::from_str(&json).map_err(err)?;
            out.push(msg);
        }
        Ok(out)
    }

    async fn append_messages(
        &self,
        session_id: &ThreadId<str>,
        messages: Vec<(InfinityMessage, String)>,
    ) -> Result<(), Self::Error> {
        let mut conn = self.0.lock()?;
        let tx = conn.transaction().map_err(err)?;
        let start: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(ord)+1,0) FROM messages WHERE thread_id=?1",
                params![session_id.as_str()],
                |r| r.get(0),
            )
            .map_err(err)?;
        for (offset, (msg, dedup_id)) in messages.iter().enumerate() {
            let next = start + offset as i64;
            let json = serde_json::to_string(msg).map_err(err)?;
            tx.execute(
                "INSERT INTO messages (thread_id, ord, dedup_id, message_json) VALUES (?1,?2,?3,?4)",
                params![session_id.as_str(), next, dedup_id, json],
            )
            .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(())
    }

    async fn spawn_thread(
        &self,
        parent_thread_id: &ThreadId<str>,
        spawn_tool_call_id: &rap_protocol::ToolCallId<str>,
        is_for_subscription_event: bool,
        context: SpawnContext,
    ) -> Result<ThreadId, Self::Error> {
        let new_id = ThreadId::from(uuid::Uuid::new_v4().to_string());
        let (spawn_order, fresh) = match context {
            SpawnContext::InheritUpTo(order) => (Some(order as i64), 0),
            SpawnContext::Fresh => (Some(0), 1),
        };
        let conn = self.0.lock()?;
        let root: String = conn
            .query_row(
                "SELECT root_thread_id FROM threads WHERE thread_id=?1",
                params![parent_thread_id.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)?
            .unwrap_or_else(|| parent_thread_id.as_str().to_string());
        conn.execute(
            "INSERT INTO threads (thread_id, parent_thread_id, root_thread_id, spawn_message_order, spawn_tool_call_id, is_subscription, fresh_context) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![new_id.as_str(), parent_thread_id.as_str(), root, spawn_order, spawn_tool_call_id.as_str(), is_for_subscription_event as i64, fresh],
        )
        .map_err(err)?;
        Ok(new_id)
    }

    async fn is_thread_closed(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        self.flag(thread_id, "closed").await
    }
    async fn close_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "UPDATE threads SET closed=1 WHERE thread_id=?1",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }
    async fn is_subscription_event_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, Self::Error> {
        self.flag(thread_id, "is_subscription").await
    }
    async fn is_fresh_context_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, Self::Error> {
        self.flag(thread_id, "fresh_context").await
    }

    async fn get_thread_parent_info(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<(ThreadId, rap_protocol::ToolCallId)>, Self::Error> {
        let conn = self.0.lock()?;
        let row = conn
            .query_row(
                "SELECT parent_thread_id, spawn_tool_call_id FROM threads WHERE thread_id=?1",
                params![thread_id.as_str()],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()
            .map_err(err)?;
        Ok(match row {
            Some((Some(parent), Some(tool_call))) => Some((
                ThreadId::from(parent),
                rap_protocol::ToolCallId::from(tool_call),
            )),
            _ => None,
        })
    }

    async fn get_ancestor_chain(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<(ThreadId, i64)>, Self::Error> {
        let conn = self.0.lock()?;
        let mut result = Vec::new();
        let mut current = thread_id.as_str().to_string();
        loop {
            let row = conn
                .query_row(
                    "SELECT parent_thread_id, spawn_message_order FROM threads WHERE thread_id=?1",
                    params![current],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .optional()
                .map_err(err)?;
            let Some((Some(parent), order)) = row else {
                break;
            };
            result.push((ThreadId::from(parent.clone()), order.unwrap_or(0)));
            current = parent;
        }
        result.reverse();
        Ok(result)
    }

    async fn mark_thread_as_compaction(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "UPDATE threads SET is_compaction=1 WHERE thread_id=?1",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }
    async fn is_compaction_thread(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        self.flag(thread_id, "is_compaction").await
    }
    async fn get_thread_spawn_order(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<i64>, Self::Error> {
        let conn = self.0.lock()?;
        let v = conn
            .query_row(
                "SELECT spawn_message_order FROM threads WHERE thread_id=?1",
                params![thread_id.as_str()],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(err)?;
        Ok(v.flatten())
    }

    async fn save_compaction_summary(
        &self,
        thread_id: &ThreadId<str>,
        summary: &str,
        up_to_order: i64,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        let next: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(ord)+1,0) FROM compactions WHERE thread_id=?1",
                params![thread_id.as_str()],
                |r| r.get(0),
            )
            .map_err(err)?;
        conn.execute(
            "INSERT INTO compactions (thread_id, ord, up_to_order, summary) VALUES (?1,?2,?3,?4)",
            params![thread_id.as_str(), next, up_to_order, summary],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn load_latest_compaction_summary_up_to(
        &self,
        thread_id: &ThreadId<str>,
        up_to_order: Option<i64>,
    ) -> Result<Option<(String, i64)>, Self::Error> {
        let conn = self.0.lock()?;
        let row = match up_to_order {
            Some(u) => conn
                .query_row(
                    "SELECT summary, up_to_order FROM compactions WHERE thread_id=?1 AND up_to_order<=?2 ORDER BY ord DESC LIMIT 1",
                    params![thread_id.as_str(), u],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(err)?,
            None => conn
                .query_row(
                    "SELECT summary, up_to_order FROM compactions WHERE thread_id=?1 ORDER BY ord DESC LIMIT 1",
                    params![thread_id.as_str()],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(err)?,
        };
        Ok(row)
    }
}

impl SqliteConversationStore {
    async fn flag(
        &self,
        thread_id: &ThreadId<str>,
        column: &str,
    ) -> Result<bool, SqliteStoreError> {
        // column is from a fixed internal allowlist of literal names.
        let allowed = [
            "closed",
            "is_subscription",
            "is_compaction",
            "fresh_context",
        ];
        if !allowed.contains(&column) {
            return Err(err("bad flag column"));
        }
        let conn = self.0.lock()?;
        let sql = format!("SELECT {column} FROM threads WHERE thread_id=?1");
        let v = conn
            .query_row(&sql, params![thread_id.as_str()], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .optional()
            .map_err(err)?;
        Ok(v.flatten().unwrap_or(0) != 0)
    }
}

#[async_trait]
impl StateStore for SqliteStateStore {
    type Error = SqliteStoreError;

    async fn get_processed_ids(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<HashSet<String>, Self::Error> {
        let conn = self.0.lock()?;
        let mut stmt = conn
            .prepare("SELECT message_id FROM processed_ids WHERE thread_id=?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id.as_str()], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(row.map_err(err)?);
        }
        Ok(out)
    }

    async fn add_processed_message_ids(
        &self,
        thread_id: &ThreadId<str>,
        message_ids: Vec<String>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        for id in &message_ids {
            conn.execute(
                "INSERT OR IGNORE INTO processed_ids (thread_id, message_id) VALUES (?1,?2)",
                params![thread_id.as_str(), id],
            )
            .map_err(err)?;
        }
        Ok(())
    }

    async fn get_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
    ) -> Result<Option<serde_json::Value>, Self::Error> {
        let conn = self.0.lock()?;
        let v = conn
            .query_row(
                "SELECT value_json FROM metadata WHERE root_thread_id=?1",
                params![root_thread_id.as_str()],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(err)?;
        match v {
            Some(text) => Ok(Some(serde_json::from_str(&text).map_err(err)?)),
            None => Ok(None),
        }
    }

    async fn set_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
        metadata: serde_json::Value,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        let text = serde_json::to_string(&metadata).map_err(err)?;
        conn.execute(
            "INSERT INTO metadata (root_thread_id, value_json) VALUES (?1,?2) ON CONFLICT(root_thread_id) DO UPDATE SET value_json=excluded.value_json",
            params![root_thread_id.as_str(), text],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn get_active_subscriptions(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<rap_protocol::ToolCallId>, Self::Error> {
        let conn = self.0.lock()?;
        let mut stmt = conn
            .prepare("SELECT tool_call_id FROM subscriptions WHERE thread_id=?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id.as_str()], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(rap_protocol::ToolCallId::from(row.map_err(err)?));
        }
        Ok(out)
    }

    async fn add_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &rap_protocol::ToolCallId<str>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO subscriptions (thread_id, tool_call_id) VALUES (?1,?2)",
            params![thread_id.as_str(), tool_call_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn remove_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &rap_protocol::ToolCallId<str>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "DELETE FROM subscriptions WHERE thread_id=?1 AND tool_call_id=?2",
            params![thread_id.as_str(), tool_call_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn add_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice: UserChoice,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        let text = serde_json::to_string(&choice).map_err(err)?;
        conn.execute(
            "INSERT INTO pending_choices (thread_id, choice_id, choice_json) VALUES (?1,?2,?3) ON CONFLICT(thread_id, choice_id) DO UPDATE SET choice_json=excluded.choice_json",
            params![thread_id.as_str(), choice.id.as_str(), text],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn remove_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice_id: &rap_protocol::ChoiceId<str>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "DELETE FROM pending_choices WHERE thread_id=?1 AND choice_id=?2",
            params![thread_id.as_str(), choice_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn get_pending_user_choices(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<UserChoice>, Self::Error> {
        let conn = self.0.lock()?;
        let mut stmt = conn
            .prepare("SELECT choice_json FROM pending_choices WHERE thread_id=?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id.as_str()], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            let text = row.map_err(err)?;
            out.push(serde_json::from_str(&text).map_err(err)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sqlite_store_roundtrip_and_ledger() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("t.db")).expect("open");
        let conv = SqliteConversationStore(db.clone());
        let state = SqliteStateStore(db.clone());
        let tid = ThreadId::from("thread-1".to_string());
        conv.ensure_root_thread(&tid).await.expect("ensure");
        assert!(conv.thread_exists(&tid).await.expect("exists"));
        let m1 = InfinityMessage::from_message(infinity_provider_protocol::Message::user("hello"));
        conv.append_messages(&tid, vec![(m1, "d1".into())])
            .await
            .expect("append");
        let hist = conv
            .load_history_up_to(&tid, None, None)
            .await
            .expect("load");
        assert_eq!(hist.len(), 1);
        let sliced = conv
            .load_history_up_to(&tid, Some(0), Some(0))
            .await
            .expect("slice");
        assert!(sliced.is_empty());
        state
            .add_processed_message_ids(&tid, vec!["d1".into()])
            .await
            .expect("processed");
        let ids = state.get_processed_ids(&tid).await.expect("get ids");
        assert!(ids.contains("d1"));

        let job = JobRecord {
            thread_id: "thread-1".into(),
            tool_call_id: "call-1".into(),
            provider_call_id: None,
            name: "run_delayed_job".into(),
            args_json: "{}".into(),
            status: "dispatched".into(),
            result_text: None,
            error_text: None,
            created_at: now_unix(),
            updated_at: now_unix(),
            delivered_at: None,
            worker_pid: None,
            executions: 0,
            label: "proof".into(),
            seconds: 1,
        };
        assert!(db.insert_job(&job).expect("insert"));
        assert!(!db.insert_job(&job).expect("insert dup"));
        assert!(db
            .mark_job_running("thread-1", "call-1", 4242)
            .expect("running"));
        assert!(!db
            .mark_job_running("thread-1", "call-1", 4242)
            .expect("running again"));
        db.complete_job("thread-1", "call-1", "done")
            .expect("complete");
        let pending = db.pending_jobs_for_thread("thread-1").expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].executions, 1);
        db.mark_job_delivered("thread-1", "call-1")
            .expect("delivered");
        assert!(db
            .pending_jobs_for_thread("thread-1")
            .expect("pending2")
            .is_empty());
    }
}
