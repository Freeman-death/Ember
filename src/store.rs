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
use std::collections::{HashMap, HashSet, VecDeque};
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

/// One provider-reported usage measurement set for a single completion
/// call. Every measurement is `Option`: `None` means the provider did not
/// report that field (stored as SQL NULL) — values are never estimated or
/// invented. `cost_usd` is stored only when the provider reports it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewMessageUsage {
    pub model: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    /// Epoch seconds at persist time (messages carry no timestamps).
    pub created_at: f64,
}

/// Aggregated usage sums. Token sums treat NULL (unreported) as 0; `cost_usd`
/// stays `None` when no row reported a cost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadSummary {
    pub thread_id: String,
    pub msg_count: i64,
    pub last_rowid: i64,
    pub first_message_json: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageTotals {
    pub api_calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_usd: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelUsage {
    pub model: String,
    pub api_calls: i64,
    pub sessions: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_usd: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DayUsage {
    /// Epoch-day bucket: created_at / 86400 (matches the Hostwatch pusher).
    pub day: i64,
    pub api_calls: i64,
    pub sessions: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_usd: Option<f64>,
}

/// Maximum queued (not yet flushed) usage entries per thread. Upstream
/// flushes each completed turn immediately, so depth is normally 0-1; the
/// bound only guards against pathological no-flush accumulation. On
/// overflow the oldest entry is dropped (totals lose that call's usage,
/// never a message).
pub const MAX_PENDING_USAGE_PER_THREAD: usize = 64;

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    pub path: std::path::PathBuf,
    /// Provider usage captured at `StreamChunk::Final`, keyed by thread,
    /// waiting for the assistant message insert that owns its `ord`.
    /// Peeked by `append_messages`, consumed from the head only after the
    /// message transaction commits (see `peek_pending_usage`).
    pending_usage: Arc<Mutex<HashMap<String, VecDeque<NewMessageUsage>>>>,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadScope {
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub root_thread_id: Option<String>,
    pub role: String,
    pub depth: i64,
    pub rounds: u64,
    pub total_tokens: u64,
    pub tool_calls: u64,
    pub spawned_at: i64,
    pub stopped_reason: Option<String>,
}

/// One scoped-memory fact (P1 slice 5). `id` is a per-root monotonic
/// sequence used as the spawn cutoff for inherit-context children.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryRow {
    pub id: i64,
    pub root_thread_id: String,
    pub scope_thread_id: String,
    pub key: String,
    pub value: String,
    pub created_at: i64,
}

/// One discovered skill in the registry (P1 slice 6). Bodies are never
/// stored; only name/path/description/body_hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRecord {
    pub name: String,
    pub path: String,
    pub description: String,
    pub body_hash: String,
}

/// One P2 workflow run (app or service). `artifact_revision` is the
/// SHA-256 manifest hash of the latest snapshot; approvals bind to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowRunRecord {
    pub run_id: String,
    pub kind: String, // app | service
    pub title: String,
    pub created_by: String,
    pub template_version: i64,
    pub status: String, // running|awaiting_approval|deployed|previewed|failed|escalated
    pub current_stage: String,
    pub artifact_revision: Option<String>,
    pub artifact_manifest_json: Option<String>,
    pub artifact_source: Option<String>,
    pub artifact_snapshot: Option<String>,
    pub rework_attempts: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowStageRecord {
    pub run_id: String,
    pub stage_key: String,
    pub ordinal: i64,
    pub template_version: i64,
    pub status: String, // pending|running|done|failed|skipped
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowEvidenceRecord {
    pub id: i64,
    pub run_id: String,
    pub stage_key: String,
    pub kind: String,   // test|review
    pub status: String, // pass|fail
    pub revision_hash: String,
    pub actor: String,
    pub command: String,
    pub exit_code: Option<i64>,
    pub log_path: Option<String>,
    pub log_hash: Option<String>,
    pub summary: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowApprovalRecord {
    pub id: i64,
    pub run_id: String,
    pub stage_key: String,
    pub action: String, // staging_deploy|private_preview|send|publish|dns
    pub revision_hash: String,
    pub approver: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagingDeploymentRecord {
    pub id: i64,
    pub run_id: String,
    pub environment: String, // staging only in P2
    pub revision_hash: String,
    pub staging_path: String,
    pub verified_hash: Option<String>,
    pub status: String, // deployed|failed
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalActionRecord {
    pub id: i64,
    pub run_id: String,
    pub action: String, // send|publish|dns
    pub revision_hash: String,
    pub approval_id: i64,
    pub external_effect: i64, // always 0 in P2: recorded intent only
    pub created_at: i64,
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
    fresh_context INTEGER NOT NULL DEFAULT 0,
    deleted_at INTEGER,
    spawn_memory_seq INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS messages (
    thread_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    dedup_id TEXT NOT NULL,
    message_json TEXT NOT NULL,
    PRIMARY KEY (thread_id, ord)
);
CREATE TABLE IF NOT EXISTS message_usage (
    thread_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens INTEGER,
    cost_usd REAL,
    created_at REAL NOT NULL,
    PRIMARY KEY (thread_id, ord)
);
CREATE INDEX IF NOT EXISTS idx_message_usage_model ON message_usage (model, created_at);
CREATE INDEX IF NOT EXISTS idx_message_usage_created ON message_usage (created_at);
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
CREATE TABLE IF NOT EXISTS thread_scopes (
    thread_id TEXT PRIMARY KEY,
    parent_thread_id TEXT,
    root_thread_id TEXT,
    role TEXT NOT NULL,
    depth INTEGER NOT NULL DEFAULT 0,
    rounds INTEGER NOT NULL DEFAULT 0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    tool_calls INTEGER NOT NULL DEFAULT 0,
    spawned_at INTEGER NOT NULL DEFAULT 0,
    stopped_reason TEXT
);
CREATE INDEX IF NOT EXISTS idx_thread_scopes_root_thread_id ON thread_scopes (root_thread_id);
CREATE TABLE IF NOT EXISTS memory (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_thread_id TEXT NOT NULL,
    scope_thread_id TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    deleted_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_memory_root_thread_id ON memory (root_thread_id);
CREATE TABLE IF NOT EXISTS skills (
    name TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    body_hash TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS skill_activations (
    thread_id TEXT NOT NULL,
    skill_name TEXT NOT NULL,
    activated_at INTEGER NOT NULL,
    path TEXT NOT NULL DEFAULT '',
    body_hash TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (thread_id, skill_name)
);
CREATE TABLE IF NOT EXISTS workflow_runs (
    run_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    created_by TEXT NOT NULL DEFAULT '',
    template_version INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL,
    current_stage TEXT NOT NULL,
    artifact_revision TEXT,
    artifact_manifest_json TEXT,
    artifact_source TEXT,
    artifact_snapshot TEXT,
    rework_attempts INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS workflow_stages (
    run_id TEXT NOT NULL,
    stage_key TEXT NOT NULL,
    ordinal INTEGER NOT NULL DEFAULT 0,
    template_version INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (run_id, stage_key)
);
CREATE TABLE IF NOT EXISTS workflow_evidence (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    stage_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    revision_hash TEXT NOT NULL,
    actor TEXT NOT NULL DEFAULT '',
    command TEXT NOT NULL DEFAULT '',
    exit_code INTEGER,
    log_path TEXT,
    log_hash TEXT,
    summary TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_workflow_evidence_run_id ON workflow_evidence (run_id);
CREATE TABLE IF NOT EXISTS workflow_approvals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    stage_key TEXT NOT NULL DEFAULT 'approve',
    action TEXT NOT NULL,
    revision_hash TEXT NOT NULL,
    approver TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_workflow_approvals_run_action ON workflow_approvals (run_id, action);
CREATE TABLE IF NOT EXISTS workflow_rework (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    stage_key TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    evidence_id INTEGER,
    created_at INTEGER NOT NULL,
    UNIQUE (run_id, attempt)
);
CREATE TABLE IF NOT EXISTS staging_deployments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    environment TEXT NOT NULL DEFAULT 'staging',
    revision_hash TEXT NOT NULL,
    staging_path TEXT NOT NULL,
    verified_hash TEXT,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_staging_deployments_run_id ON staging_deployments (run_id);
CREATE TABLE IF NOT EXISTS workflow_external_actions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    action TEXT NOT NULL,
    revision_hash TEXT NOT NULL,
    approval_id INTEGER NOT NULL,
    external_effect INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_workflow_external_run_id ON workflow_external_actions (run_id);
"#;

impl Db {
    pub fn open(path: &Path) -> Result<Db, SqliteStoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(err)?;
        }
        let mut conn = Connection::open(path).map_err(err)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(err)?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(err)?;
        conn.execute_batch(SCHEMA).map_err(err)?;
        // Migrate pre-P1 databases: threads gained deleted_at (slice 5
        // tombstones) and spawn_memory_seq (slice 5 spawn cutoff).
        {
            let mut stmt = conn.prepare("PRAGMA table_info(threads)").map_err(err)?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1)).map_err(err)?;
            let mut names: Vec<String> = Vec::new();
            for c in cols {
                names.push(c.map_err(err)?);
            }
            drop(stmt);
            if !names.iter().any(|n| n == "deleted_at") {
                conn.execute("ALTER TABLE threads ADD COLUMN deleted_at INTEGER", [])
                    .map_err(err)?;
            }
            if !names.iter().any(|n| n == "spawn_memory_seq") {
                conn.execute(
                    "ALTER TABLE threads ADD COLUMN spawn_memory_seq INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(err)?;
            }
        }
        // Migrate pre-repair databases (P1 review @7d7434b):
        //  * memory was UNIQUE(scope,key) with update-in-place, which
        //    let post-spawn updates leak past the spawn cutoff (T8).
        //    Memory is now append-only: each upsert is a fresh row and
        //    recall picks the newest row per key at/under the cutoff.
        //  * skill_activations gained path/body_hash snapshot columns
        //    so an activation binds the exact body approved at
        //    activation time, not whatever the registry later points
        //    the name at (T9).
        {
            let sql: Option<String> = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name='memory'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(err)?
                .flatten();
            if sql
                .as_deref()
                .map(|s| s.contains("UNIQUE (scope_thread_id, key)"))
                .unwrap_or(false)
            {
                let tx = conn.transaction().map_err(err)?;
                tx.execute_batch(
                    "CREATE TABLE memory_rebuilt (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        root_thread_id TEXT NOT NULL,
                        scope_thread_id TEXT NOT NULL,
                        key TEXT NOT NULL,
                        value TEXT NOT NULL,
                        created_at INTEGER NOT NULL,
                        deleted_at INTEGER
                     );
                     INSERT INTO memory_rebuilt (id, root_thread_id, scope_thread_id, key, value, created_at, deleted_at)
                       SELECT id, root_thread_id, scope_thread_id, key, value, created_at, deleted_at FROM memory;
                     DROP TABLE memory;
                     ALTER TABLE memory_rebuilt RENAME TO memory;
                     CREATE INDEX idx_memory_root_thread_id ON memory (root_thread_id);",
                )
                .map_err(err)?;
                tx.commit().map_err(err)?;
            }
        }
        {
            let mut stmt = conn
                .prepare("PRAGMA table_info(skill_activations)")
                .map_err(err)?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1)).map_err(err)?;
            let mut names: Vec<String> = Vec::new();
            for c in cols {
                names.push(c.map_err(err)?);
            }
            drop(stmt);
            if !names.iter().any(|n| n == "path") {
                conn.execute(
                    "ALTER TABLE skill_activations ADD COLUMN path TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(err)?;
            }
            if !names.iter().any(|n| n == "body_hash") {
                conn.execute(
                    "ALTER TABLE skill_activations ADD COLUMN body_hash TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(err)?;
            }
            // Backfill snapshots for activations recorded before the
            // snapshot columns existed (best available identity: the
            // registry row at migration time).
            conn.execute(
                "UPDATE skill_activations SET path=(SELECT path FROM skills WHERE skills.name=skill_activations.skill_name), body_hash=(SELECT body_hash FROM skills WHERE skills.name=skill_activations.skill_name) WHERE body_hash='' AND EXISTS (SELECT 1 FROM skills WHERE skills.name=skill_activations.skill_name)",
                [],
            )
            .map_err(err)?;
        }
        Ok(Db {
            conn: Arc::new(Mutex::new(conn)),
            path: path.to_path_buf(),
            pending_usage: Arc::new(Mutex::new(HashMap::new())),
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

    // ---- thread scopes (Ember-owned ledger) ----

    fn ancestor_count(conn: &Connection, thread_id: &str) -> Result<i64, SqliteStoreError> {
        let mut count: i64 = 0;
        let mut current = thread_id.to_string();
        let mut visited: HashSet<String> = HashSet::new();
        loop {
            if !visited.insert(current.clone()) {
                break;
            }
            let parent = conn
                .query_row(
                    "SELECT parent_thread_id FROM threads WHERE thread_id=?1",
                    params![current],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(err)?
                .flatten();
            match parent {
                Some(p) => {
                    count += 1;
                    current = p;
                }
                None => break,
            }
        }
        Ok(count)
    }

    fn ensure_scope_row(
        conn: &Connection,
        thread_id: &str,
        role: &str,
    ) -> Result<(), SqliteStoreError> {
        let row = conn
            .query_row(
                "SELECT parent_thread_id, root_thread_id FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(err)?;
        let (parent, root, depth) = match row {
            Some((p, r)) => {
                let d = Self::ancestor_count(conn, thread_id)?;
                (p, Some(r), d)
            }
            None => (None, None, 0),
        };
        conn.execute(
            "INSERT OR IGNORE INTO thread_scopes (thread_id, parent_thread_id, root_thread_id, role, depth, spawned_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![thread_id, parent, root, role, depth, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn thread_parent(&self, thread_id: &str) -> Result<Option<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let v = conn
            .query_row(
                "SELECT parent_thread_id FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(err)?;
        Ok(v.flatten())
    }

    pub fn is_worker_thread(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        Ok(self.thread_parent(thread_id)?.is_some())
    }

    pub fn thread_scope(&self, thread_id: &str) -> Result<Option<ThreadScope>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT thread_id, parent_thread_id, root_thread_id, role, depth, rounds, total_tokens, tool_calls, spawned_at, stopped_reason FROM thread_scopes WHERE thread_id=?1",
                params![thread_id],
                |r| {
                    Ok(ThreadScope {
                        thread_id: r.get(0)?,
                        parent_thread_id: r.get(1)?,
                        root_thread_id: r.get(2)?,
                        role: r.get(3)?,
                        depth: r.get(4)?,
                        rounds: r.get::<_, i64>(5)?.max(0) as u64,
                        total_tokens: r.get::<_, i64>(6)?.max(0) as u64,
                        tool_calls: r.get::<_, i64>(7)?.max(0) as u64,
                        spawned_at: r.get(8)?,
                        stopped_reason: r.get(9)?,
                    })
                },
            )
            .optional()
            .map_err(err)?;
        Ok(row)
    }

    pub fn bump_tool_calls(&self, thread_id: &str) -> Result<u64, SqliteStoreError> {
        let conn = self.lock()?;
        Self::ensure_scope_row(&conn, thread_id, "worker")?;
        conn.execute(
            "UPDATE thread_scopes SET tool_calls=tool_calls+1 WHERE thread_id=?1",
            params![thread_id],
        )
        .map_err(err)?;
        let n: i64 = conn
            .query_row(
                "SELECT tool_calls FROM thread_scopes WHERE thread_id=?1",
                params![thread_id],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n.max(0) as u64)
    }

    pub fn add_child_usage(
        &self,
        thread_id: &str,
        rounds: u64,
        total_tokens: u64,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE thread_scopes SET rounds=rounds+?2, total_tokens=total_tokens+?3 WHERE thread_id=?1",
            params![
                thread_id,
                i64::try_from(rounds).unwrap_or(i64::MAX),
                i64::try_from(total_tokens).unwrap_or(i64::MAX)
            ],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Persist one provider-reported usage row for the message at
    /// `(thread_id, ord)`. Called by `append_messages` (same transaction
    /// as the message insert) and directly by tests/callers that already
    /// know the `ord`.
    pub fn record_usage(
        &self,
        thread_id: &str,
        ord: i64,
        usage: &NewMessageUsage,
    ) -> Result<(), SqliteStoreError> {
        fn tok(v: Option<u64>) -> Option<i64> {
            v.map(|n| i64::try_from(n).unwrap_or(i64::MAX))
        }
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO message_usage (thread_id, ord, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_usd, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                thread_id,
                ord,
                usage.model,
                tok(usage.input_tokens),
                tok(usage.output_tokens),
                tok(usage.cache_read_tokens),
                tok(usage.cache_write_tokens),
                tok(usage.reasoning_tokens),
                usage.cost_usd,
                usage.created_at,
            ],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Queue usage captured at `StreamChunk::Final` for `thread_id`. The
    /// assistant message (and its `ord`) does not exist yet at that point;
    /// `append_messages` persists entries from the head of this FIFO inside
    /// the message transaction and consumes them only after commit.
    /// Best-effort by construction (in-memory); a process exit before the
    /// flush loses the pending entry together with the unflushed message.
    /// Bounded to `MAX_PENDING_USAGE_PER_THREAD` per thread: on overflow
    /// the oldest entry is dropped with a warning.
    pub fn queue_pending_usage(&self, thread_id: &str, usage: NewMessageUsage) {
        if let Ok(mut guard) = self.pending_usage.lock() {
            let queue = guard.entry(thread_id.to_string()).or_default();
            if queue.len() >= MAX_PENDING_USAGE_PER_THREAD {
                queue.pop_front();
                eprintln!(
                    "ember: pending usage queue full for thread {thread_id}; \
                     dropping oldest entry (cap {MAX_PENDING_USAGE_PER_THREAD})"
                );
            }
            queue.push_back(usage);
        }
    }

    /// Snapshot (clone) up to `max` head entries for `thread_id` WITHOUT
    /// removing them. `append_messages` uses these inside its transaction
    /// and calls `consume_pending_usage` only after a successful commit,
    /// so a failed append leaves the queue untouched and a retry pairs
    /// the same entries with the same messages.
    fn peek_pending_usage(&self, thread_id: &str, max: usize) -> VecDeque<NewMessageUsage> {
        let mut out = VecDeque::new();
        if max == 0 {
            return out;
        }
        if let Ok(guard) = self.pending_usage.lock() {
            if let Some(queue) = guard.get(thread_id) {
                out = queue.iter().take(max).cloned().collect();
            }
        }
        out
    }

    /// Remove up to `count` head entries for `thread_id` after the
    /// transaction that persisted them committed. Entries queued behind
    /// them (concurrent completions) are untouched.
    fn consume_pending_usage(&self, thread_id: &str, count: usize) {
        if count == 0 {
            return;
        }
        if let Ok(mut guard) = self.pending_usage.lock() {
            if let Some(queue) = guard.get_mut(thread_id) {
                for _ in 0..count {
                    if queue.pop_front().is_none() {
                        break;
                    }
                }
                if queue.is_empty() {
                    guard.remove(thread_id);
                }
            }
        }
    }

    fn usage_totals_where(
        &self,
        where_sql: &str,
        thread_id: Option<&str>,
    ) -> Result<UsageTotals, SqliteStoreError> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_write_tokens),0), COALESCE(SUM(reasoning_tokens),0), SUM(cost_usd) FROM message_usage {where_sql}"
        );
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<f64>>(6)?,
            ))
        };
        let row = match thread_id {
            Some(tid) => conn.query_row(&sql, params![tid], map_row),
            None => conn.query_row(&sql, [], map_row),
        }
        .map_err(err)?;
        Ok(UsageTotals {
            api_calls: row.0,
            input_tokens: row.1,
            output_tokens: row.2,
            cache_read_tokens: row.3,
            cache_write_tokens: row.4,
            reasoning_tokens: row.5,
            cost_usd: row.6,
        })
    }

    /// Global usage sums over all recorded calls. Historical messages
    /// recorded before usage persistence have no rows and contribute 0.
    pub fn usage_totals(&self) -> Result<UsageTotals, SqliteStoreError> {
        self.usage_totals_where("", None)
    }

    /// Usage sums for one thread.
    pub fn usage_for_thread(&self, thread_id: &str) -> Result<UsageTotals, SqliteStoreError> {
        self.usage_totals_where("WHERE thread_id=?1", Some(thread_id))
    }

    /// Per-model usage sums (all calls), busiest first.
    pub fn usage_by_model(&self) -> Result<Vec<ModelUsage>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(model,''), COUNT(*), COUNT(DISTINCT thread_id), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_write_tokens),0), COALESCE(SUM(reasoning_tokens),0), SUM(cost_usd) FROM message_usage GROUP BY model ORDER BY COALESCE(SUM(input_tokens),0)+COALESCE(SUM(output_tokens),0) DESC, model ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ModelUsage {
                    model: r.get(0)?,
                    api_calls: r.get(1)?,
                    sessions: r.get(2)?,
                    input_tokens: r.get(3)?,
                    output_tokens: r.get(4)?,
                    cache_read_tokens: r.get(5)?,
                    cache_write_tokens: r.get(6)?,
                    reasoning_tokens: r.get(7)?,
                    cost_usd: r.get(8)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// Per-day usage buckets (epoch day) for calls at or after `since`
    /// (epoch seconds).
    pub fn usage_by_day(&self, since: f64) -> Result<Vec<DayUsage>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT CAST(created_at/86400.0 AS INTEGER), COUNT(*), COUNT(DISTINCT thread_id), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_write_tokens),0), COALESCE(SUM(reasoning_tokens),0), SUM(cost_usd) FROM message_usage WHERE created_at>=?1 GROUP BY 1 ORDER BY 1 ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![since], |r| {
                Ok(DayUsage {
                    day: r.get(0)?,
                    api_calls: r.get(1)?,
                    sessions: r.get(2)?,
                    input_tokens: r.get(3)?,
                    output_tokens: r.get(4)?,
                    cache_read_tokens: r.get(5)?,
                    cache_write_tokens: r.get(6)?,
                    reasoning_tokens: r.get(7)?,
                    cost_usd: r.get(8)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// Root-thread summaries for the TUI `/sessions` overlay: every
    /// non-tombstoned root (no parent, not a compaction child), most
    /// recently active first (by max messages rowid).
    pub fn list_root_threads(&self) -> Result<Vec<ThreadSummary>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT t.thread_id, COUNT(m.ord), MAX(m.rowid), \
                 (SELECT message_json FROM messages WHERE thread_id=t.thread_id ORDER BY ord ASC LIMIT 1) \
                 FROM threads t LEFT JOIN messages m ON m.thread_id=t.thread_id \
                 WHERE t.parent_thread_id IS NULL AND t.deleted_at IS NULL AND t.is_compaction=0 \
                 GROUP BY t.thread_id ORDER BY COALESCE(MAX(m.rowid),0) DESC, t.thread_id ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ThreadSummary {
                    thread_id: r.get(0)?,
                    msg_count: r.get(1)?,
                    last_rowid: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    first_message_json: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    pub fn open_children_of_root(
        &self,
        root_thread_id: &str,
    ) -> Result<Vec<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT thread_id FROM threads WHERE root_thread_id=?1 AND parent_thread_id IS NOT NULL AND closed=0 AND deleted_at IS NULL ORDER BY spawn_message_order ASC, rowid ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![root_thread_id], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// Closed children of `root_thread_id` as `(thread_id, parent_thread_id)`
    /// pairs, in spawn order. Used by startup reconciliation to find
    /// children whose genuine report may have been lost with the previous
    /// process (closed=1 but no report in the parent's history, T6).
    /// Tombstoned (purged) children are excluded: slice-5 deletion is
    /// final and must not resurrect a report on restart.
    pub fn closed_children_of_root(
        &self,
        root_thread_id: &str,
    ) -> Result<Vec<(String, String)>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, parent_thread_id FROM threads WHERE root_thread_id=?1 AND parent_thread_id IS NOT NULL AND closed=1 AND deleted_at IS NULL ORDER BY spawn_message_order ASC, rowid ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![root_thread_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// True when `parent_thread_id`'s persisted history already carries a
    /// report for `child_thread_id` — either the genuine close report
    /// ("Child thread with ID <id> has shut down. Report from child
    /// thread: ...") or Ember's synthesized stop report ("... was
    /// stopped by Ember ..."). Startup reconciliation uses this to stay
    /// exactly-once: a delivered report is never re-synthesized.
    pub fn parent_report_delivered(
        &self,
        parent_thread_id: &str,
        child_thread_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let genuine = format!("Child thread with ID {child_thread_id} has shut down");
        let stopped = format!("Child thread with ID {child_thread_id} was stopped by Ember");
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE thread_id=?1 AND (message_json LIKE ?2 OR message_json LIKE ?3)",
                params![
                    parent_thread_id,
                    format!("%{genuine}%"),
                    format!("%{stopped}%")
                ],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n > 0)
    }

    pub fn record_stop(&self, thread_id: &str, reason: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE thread_scopes SET stopped_reason=?2 WHERE thread_id=?1 AND stopped_reason IS NULL",
                params![thread_id, reason],
            )
            .map_err(err)?;
        Ok(n == 1)
    }

    pub fn close_thread_if_open(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE threads SET closed=1 WHERE thread_id=?1 AND closed=0",
                params![thread_id],
            )
            .map_err(err)?;
        Ok(n == 1)
    }

    // ---- scoped memory (Ember-owned, P1 slice 5) ----

    pub fn thread_exists_row(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n > 0)
    }

    pub fn thread_root(&self, thread_id: &str) -> Result<Option<String>, SqliteStoreError> {
        let conn = self.lock()?;
        let v = conn
            .query_row(
                "SELECT root_thread_id FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(err)?;
        Ok(v.flatten())
    }

    pub fn is_thread_deleted(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let v = conn
            .query_row(
                "SELECT deleted_at FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(err)?;
        Ok(v.flatten().is_some())
    }

    /// Insert or append one memory fact in `scope_thread_id`'s scope.
    /// Append-only (P1 review @7d7434b): every write is a fresh row with
    /// a new id, so a post-spawn update carries an id above every
    /// already-spawned child's cutoff and cannot leak into its recall
    /// (the child keeps seeing the pre-spawn row); recall resolves
    /// duplicate keys newest-first. Recall itself is gated by the
    /// thread tombstone: a purged thread recalls nothing even if a row
    /// is later written for its scope.
    pub fn upsert_memory(
        &self,
        root_thread_id: &str,
        scope_thread_id: &str,
        key: &str,
        value: &str,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at, deleted_at) VALUES (?1,?2,?3,?4,?5,NULL)",
            params![root_thread_id, scope_thread_id, key, value, now_unix()],
        )
        .map_err(err)?;
        Ok(conn.last_insert_rowid())
    }

    /// Scoped recall for `thread_id`: its own live memory rows plus
    /// ancestors' rows written before the spawn cutoff on each link of
    /// the chain (an inherit child sees up to its spawn point, exactly
    /// like history). A fresh-context thread (or a fresh ancestor)
    /// severs everything above it. A tombstoned thread recalls nothing.
    /// Closest scope wins on duplicate keys; newest row wins within a
    /// scope (writes are append-only, so a scope may hold several rows
    /// per key; the spawn cutoff selects the newest at/under it).
    pub fn recall_memory(&self, thread_id: &str) -> Result<Vec<MemoryRow>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT root_thread_id, parent_thread_id, fresh_context, spawn_memory_seq, deleted_at FROM threads WHERE thread_id=?1",
                params![thread_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(err)?;
        let Some((root, mut parent, fresh, link_seq, deleted_at)) = row else {
            // Unknown thread: only rows scoped to itself (its own root).
            let rows = Self::live_memory_rows(&conn, thread_id, thread_id)?;
            return Ok(rows);
        };
        if deleted_at.is_some() {
            return Ok(Vec::new());
        }
        // Visibility: (scope_thread_id, max memory id visible from it).
        let mut visible: Vec<(String, i64)> = vec![(thread_id.to_string(), i64::MAX)];
        let mut current_link_seq = link_seq;
        let mut current_fresh = fresh != 0;
        let mut guard = 0usize;
        while !current_fresh {
            let Some(p) = parent.clone() else { break };
            guard += 1;
            if guard > 10_000 {
                break;
            }
            visible.push((p.clone(), current_link_seq));
            let prow = conn
                .query_row(
                    "SELECT parent_thread_id, fresh_context FROM threads WHERE thread_id=?1",
                    params![p],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(err)?;
            match prow {
                Some((pparent, pfresh)) => {
                    parent = pparent;
                    current_fresh = pfresh != 0;
                }
                None => break,
            }
            // The next link up uses the spawn cutoff recorded on the
            // parent node itself.
            let pseq: Option<i64> = conn
                .query_row(
                    "SELECT spawn_memory_seq FROM threads WHERE thread_id=?1",
                    params![p],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()
                .map_err(err)?
                .flatten();
            current_link_seq = current_link_seq.min(pseq.unwrap_or(0));
        }
        let mut stmt = conn
            .prepare(
                "SELECT id, root_thread_id, scope_thread_id, key, value, created_at FROM memory WHERE root_thread_id=?1 AND deleted_at IS NULL ORDER BY id DESC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![root], |r| {
                Ok(MemoryRow {
                    id: r.get(0)?,
                    root_thread_id: r.get(1)?,
                    scope_thread_id: r.get(2)?,
                    key: r.get(3)?,
                    value: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })
            .map_err(err)?;
        let mut all: Vec<MemoryRow> = Vec::new();
        for row in rows {
            all.push(row.map_err(err)?);
        }
        // Closest scope first (visible[0] is the thread itself), then
        // newest id first; first row per key wins.
        let mut out: Vec<MemoryRow> = Vec::new();
        for (scope, cutoff) in &visible {
            for row in all
                .iter()
                .filter(|r| &r.scope_thread_id == scope && r.id <= *cutoff)
            {
                if !out.iter().any(|o: &MemoryRow| o.key == row.key) {
                    out.push(row.clone());
                }
            }
        }
        Ok(out)
    }

    fn live_memory_rows(
        conn: &Connection,
        root_thread_id: &str,
        scope_thread_id: &str,
    ) -> Result<Vec<MemoryRow>, SqliteStoreError> {
        let mut stmt = conn
            .prepare(
                "SELECT id, root_thread_id, scope_thread_id, key, value, created_at FROM memory WHERE root_thread_id=?1 AND scope_thread_id=?2 AND deleted_at IS NULL ORDER BY id DESC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![root_thread_id, scope_thread_id], |r| {
                Ok(MemoryRow {
                    id: r.get(0)?,
                    root_thread_id: r.get(1)?,
                    scope_thread_id: r.get(2)?,
                    key: r.get(3)?,
                    value: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            let row = row.map_err(err)?;
            // Append-only writes: newest row per key wins (id DESC).
            if !out.iter().any(|o: &MemoryRow| o.key == row.key) {
                out.push(row);
            }
        }
        Ok(out)
    }

    /// Slice-5 deletion = tombstone (Q6): keep the `threads` row with
    /// `closed=1` + `deleted_at` so the parent's spawn resolution
    /// (`get_thread_parent_info`) still works, but purge this thread's
    /// messages/processed ids/compactions/subscriptions/choices/skill
    /// activations and tombstone its memory rows. Ancestors' and
    /// siblings' rows are untouched.
    pub fn purge_thread_scope(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(err)?;
        let now = now_unix();
        let n = tx
            .execute(
                "UPDATE threads SET closed=1, deleted_at=?2 WHERE thread_id=?1",
                params![thread_id, now],
            )
            .map_err(err)?;
        if n != 1 {
            return Ok(false);
        }
        for sql in [
            "DELETE FROM messages WHERE thread_id=?1",
            "DELETE FROM message_usage WHERE thread_id=?1",
            "DELETE FROM processed_ids WHERE thread_id=?1",
            "DELETE FROM compactions WHERE thread_id=?1",
            "DELETE FROM subscriptions WHERE thread_id=?1",
            "DELETE FROM pending_choices WHERE thread_id=?1",
            "DELETE FROM skill_activations WHERE thread_id=?1",
        ] {
            tx.execute(sql, params![thread_id]).map_err(err)?;
        }
        tx.execute(
            "UPDATE memory SET deleted_at=?2 WHERE scope_thread_id=?1 AND deleted_at IS NULL",
            params![thread_id, now],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(true)
    }

    // ---- skill registry + activations (P1 slice 6) ----

    /// Replace the registry with the discovered set (frontmatter only;
    /// bodies are never stored). Skills that disappeared from disk
    /// leave the catalogue; dangling activations resolve from their
    /// activation snapshot (path+hash) and fail body verification if
    /// the file is gone. Returns the number of registered skills.
    pub fn refresh_skill_registry(
        &self,
        skills: &[crate::skills::DiscoveredSkill],
    ) -> Result<usize, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(err)?;
        tx.execute("DELETE FROM skills", []).map_err(err)?;
        for s in skills {
            tx.execute(
                "INSERT OR REPLACE INTO skills (name, path, description, body_hash) VALUES (?1,?2,?3,?4)",
                params![
                    s.name,
                    s.path.to_string_lossy().to_string(),
                    s.description,
                    s.body_hash
                ],
            )
            .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(skills.len())
    }

    pub fn list_skills(&self) -> Result<Vec<SkillRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT name, path, description, body_hash FROM skills ORDER BY name ASC")
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SkillRecord {
                    name: r.get(0)?,
                    path: r.get(1)?,
                    description: r.get(2)?,
                    body_hash: r.get(3)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    pub fn skill_by_name(&self, name: &str) -> Result<Option<SkillRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT name, path, description, body_hash FROM skills WHERE name=?1",
                params![name],
                |r| {
                    Ok(SkillRecord {
                        name: r.get(0)?,
                        path: r.get(1)?,
                        description: r.get(2)?,
                        body_hash: r.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(err)?;
        Ok(row)
    }

    /// Record a per-thread skill activation, snapshotting the exact
    /// registry identity (path + body hash) at activation time (P1
    /// review @7d7434b): resolve verifies the body against this
    /// snapshot, so a later registry refresh that repoints the name
    /// at a substituted body cannot inject it without a fresh
    /// explicit activation. Returns true when a new activation row
    /// was inserted or the snapshot changed (re-activation after the
    /// body moved); false only for an unchanged repeat activation.
    pub fn activate_skill(
        &self,
        thread_id: &str,
        skill_name: &str,
    ) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let snapshot: Option<(String, String)> = conn
            .query_row(
                "SELECT path, body_hash FROM skills WHERE name=?1",
                params![skill_name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(err)?;
        let Some((path, body_hash)) = snapshot else {
            return Err(err(format!("cannot activate unknown skill '{skill_name}'")));
        };
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT path, body_hash FROM skill_activations WHERE thread_id=?1 AND skill_name=?2",
                params![thread_id, skill_name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(err)?;
        match existing {
            None => {
                conn.execute(
                    "INSERT INTO skill_activations (thread_id, skill_name, activated_at, path, body_hash) VALUES (?1,?2,?3,?4,?5)",
                    params![thread_id, skill_name, now_unix(), path, body_hash],
                )
                .map_err(err)?;
                Ok(true)
            }
            Some((old_path, old_hash)) if old_path != path || old_hash != body_hash => {
                conn.execute(
                    "UPDATE skill_activations SET path=?3, body_hash=?4, activated_at=?5 WHERE thread_id=?1 AND skill_name=?2",
                    params![thread_id, skill_name, path, body_hash, now_unix()],
                )
                .map_err(err)?;
                Ok(true)
            }
            Some(_) => Ok(false),
        }
    }

    /// Skills activated for exactly this thread (no ancestor/global
    /// fallback — sibling isolation by construction). Identity
    /// (path/body_hash) comes from the activation snapshot, never the
    /// live registry; the description is display-only from the
    /// registry when the skill is still discovered.
    pub fn activated_skills(&self, thread_id: &str) -> Result<Vec<SkillRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT a.skill_name, a.path, COALESCE(s.description,''), a.body_hash FROM skill_activations a LEFT JOIN skills s ON s.name = a.skill_name WHERE a.thread_id=?1 ORDER BY a.activated_at ASC, a.skill_name ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                Ok(SkillRecord {
                    name: r.get(0)?,
                    path: r.get(1)?,
                    description: r.get(2)?,
                    body_hash: r.get(3)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    // ---- workflow runs (Ember-owned, P2) ----

    pub fn insert_workflow_run(
        &self,
        run: &WorkflowRunRecord,
        stages: &[(i64, &str)],
    ) -> Result<(), SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(err)?;
        tx.execute(
            "INSERT INTO workflow_runs (run_id, kind, title, created_by, template_version, status, current_stage, artifact_revision, artifact_manifest_json, artifact_source, artifact_snapshot, rework_attempts, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![run.run_id, run.kind, run.title, run.created_by, run.template_version, run.status, run.current_stage, run.artifact_revision, run.artifact_manifest_json, run.artifact_source, run.artifact_snapshot, run.rework_attempts, run.created_at, run.updated_at],
        )
        .map_err(err)?;
        for (ordinal, key) in stages {
            tx.execute(
                "INSERT INTO workflow_stages (run_id, stage_key, ordinal, template_version, status, created_at, updated_at) VALUES (?1,?2,?3,?4,'pending',?5,?5)",
                params![run.run_id, key, ordinal, run.template_version, run.created_at],
            )
            .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(())
    }

    pub fn get_workflow_run(
        &self,
        run_id: &str,
    ) -> Result<Option<WorkflowRunRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT run_id, kind, title, created_by, template_version, status, current_stage, artifact_revision, artifact_manifest_json, artifact_source, artifact_snapshot, rework_attempts, created_at, updated_at FROM workflow_runs WHERE run_id=?1",
                params![run_id],
                |r| {
                    Ok(WorkflowRunRecord {
                        run_id: r.get(0)?,
                        kind: r.get(1)?,
                        title: r.get(2)?,
                        created_by: r.get(3)?,
                        template_version: r.get(4)?,
                        status: r.get(5)?,
                        current_stage: r.get(6)?,
                        artifact_revision: r.get(7)?,
                        artifact_manifest_json: r.get(8)?,
                        artifact_source: r.get(9)?,
                        artifact_snapshot: r.get(10)?,
                        rework_attempts: r.get(11)?,
                        created_at: r.get(12)?,
                        updated_at: r.get(13)?,
                    })
                },
            )
            .optional()
            .map_err(err)?;
        Ok(row)
    }

    // One column per bound parameter: the UPDATE binds every artifact
    // column in one statement, hence the wide signature.
    #[allow(clippy::too_many_arguments)]
    pub fn update_workflow_run_artifact(
        &self,
        run_id: &str,
        revision: &str,
        manifest_json: &str,
        source: &str,
        snapshot: &str,
        status: &str,
        current_stage: &str,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE workflow_runs SET artifact_revision=?2, artifact_manifest_json=?3, artifact_source=?4, artifact_snapshot=?5, status=?6, current_stage=?7, updated_at=?8 WHERE run_id=?1",
            params![run_id, revision, manifest_json, source, snapshot, status, current_stage, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn set_workflow_run_status(
        &self,
        run_id: &str,
        status: &str,
        current_stage: &str,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE workflow_runs SET status=?2, current_stage=?3, updated_at=?4 WHERE run_id=?1",
            params![run_id, status, current_stage, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn list_workflow_stages(
        &self,
        run_id: &str,
    ) -> Result<Vec<WorkflowStageRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT run_id, stage_key, ordinal, template_version, status, created_at, updated_at FROM workflow_stages WHERE run_id=?1 ORDER BY ordinal ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok(WorkflowStageRecord {
                    run_id: r.get(0)?,
                    stage_key: r.get(1)?,
                    ordinal: r.get(2)?,
                    template_version: r.get(3)?,
                    status: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    pub fn set_workflow_stage_status(
        &self,
        run_id: &str,
        stage_key: &str,
        status: &str,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE workflow_stages SET status=?3, updated_at=?4 WHERE run_id=?1 AND stage_key=?2",
            params![run_id, stage_key, status, now_unix()],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn insert_workflow_evidence(
        &self,
        ev: &WorkflowEvidenceRecord,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO workflow_evidence (run_id, stage_key, kind, status, revision_hash, actor, command, exit_code, log_path, log_hash, summary, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![ev.run_id, ev.stage_key, ev.kind, ev.status, ev.revision_hash, ev.actor, ev.command, ev.exit_code, ev.log_path, ev.log_hash, ev.summary, ev.created_at],
        )
        .map_err(err)?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_workflow_evidence(
        &self,
        run_id: &str,
    ) -> Result<Vec<WorkflowEvidenceRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, run_id, stage_key, kind, status, revision_hash, actor, command, exit_code, log_path, log_hash, summary, created_at FROM workflow_evidence WHERE run_id=?1 ORDER BY id ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok(WorkflowEvidenceRecord {
                    id: r.get(0)?,
                    run_id: r.get(1)?,
                    stage_key: r.get(2)?,
                    kind: r.get(3)?,
                    status: r.get(4)?,
                    revision_hash: r.get(5)?,
                    actor: r.get(6)?,
                    command: r.get(7)?,
                    exit_code: r.get(8)?,
                    log_path: r.get(9)?,
                    log_hash: r.get(10)?,
                    summary: r.get(11)?,
                    created_at: r.get(12)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    pub fn insert_workflow_approval(
        &self,
        run_id: &str,
        action: &str,
        revision_hash: &str,
        approver: &str,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO workflow_approvals (run_id, stage_key, action, revision_hash, approver, created_at) VALUES (?1,'approve',?2,?3,?4,?5)",
            params![run_id, action, revision_hash, approver, now_unix()],
        )
        .map_err(err)?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_workflow_approvals(
        &self,
        run_id: &str,
    ) -> Result<Vec<WorkflowApprovalRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, run_id, stage_key, action, revision_hash, approver, created_at FROM workflow_approvals WHERE run_id=?1 ORDER BY id ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok(WorkflowApprovalRecord {
                    id: r.get(0)?,
                    run_id: r.get(1)?,
                    stage_key: r.get(2)?,
                    action: r.get(3)?,
                    revision_hash: r.get(4)?,
                    approver: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// Record one rework attempt and move the run in the same tx.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_workflow_rework(
        &self,
        run_id: &str,
        stage_key: &str,
        attempt: i64,
        reason: &str,
        evidence_id: i64,
        status: &str,
        current_stage: &str,
    ) -> Result<i64, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(err)?;
        tx.execute(
            "INSERT INTO workflow_rework (run_id, stage_key, attempt, reason, evidence_id, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![run_id, stage_key, attempt, reason, evidence_id, now_unix()],
        )
        .map_err(err)?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE workflow_runs SET rework_attempts=?2, status=?3, current_stage=?4, updated_at=?5 WHERE run_id=?1",
            params![run_id, attempt, status, current_stage, now_unix()],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(id)
    }

    pub fn insert_staging_deployment(
        &self,
        d: &StagingDeploymentRecord,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO staging_deployments (run_id, environment, revision_hash, staging_path, verified_hash, status, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![d.run_id, d.environment, d.revision_hash, d.staging_path, d.verified_hash, d.status, d.created_at],
        )
        .map_err(err)?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_staging_deployments(
        &self,
        run_id: &str,
    ) -> Result<Vec<StagingDeploymentRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, run_id, environment, revision_hash, staging_path, verified_hash, status, created_at FROM staging_deployments WHERE run_id=?1 ORDER BY id ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok(StagingDeploymentRecord {
                    id: r.get(0)?,
                    run_id: r.get(1)?,
                    environment: r.get(2)?,
                    revision_hash: r.get(3)?,
                    staging_path: r.get(4)?,
                    verified_hash: r.get(5)?,
                    status: r.get(6)?,
                    created_at: r.get(7)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    pub fn insert_external_action(
        &self,
        run_id: &str,
        action: &str,
        revision_hash: &str,
        approval_id: i64,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO workflow_external_actions (run_id, action, revision_hash, approval_id, external_effect, created_at) VALUES (?1,?2,?3,?4,0,?5)",
            params![run_id, action, revision_hash, approval_id, now_unix()],
        )
        .map_err(err)?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_external_actions(
        &self,
        run_id: &str,
    ) -> Result<Vec<ExternalActionRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, run_id, action, revision_hash, approval_id, external_effect, created_at FROM workflow_external_actions WHERE run_id=?1 ORDER BY id ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok(ExternalActionRecord {
                    id: r.get(0)?,
                    run_id: r.get(1)?,
                    action: r.get(2)?,
                    revision_hash: r.get(3)?,
                    approval_id: r.get(4)?,
                    external_effect: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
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
pub struct SqliteConversationStore {
    pub db: Db,
    pub max_depth: usize,
    pub max_concurrent: usize,
}

impl SqliteConversationStore {
    pub fn new(db: Db) -> Self {
        Self::with_limits(db, 1, 4)
    }

    pub fn with_limits(db: Db, max_depth: usize, max_concurrent: usize) -> Self {
        Self {
            db,
            max_depth,
            max_concurrent,
        }
    }
}
#[derive(Clone)]
pub struct SqliteStateStore(pub Db);

#[async_trait]
impl ConversationStore for SqliteConversationStore {
    type Error = SqliteStoreError;

    async fn ensure_root_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error> {
        let conn = self.db.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO threads (thread_id, parent_thread_id, root_thread_id) VALUES (?1, NULL, ?1)",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn thread_exists(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        let conn = self.db.lock()?;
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
        let conn = self.db.lock()?;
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
        // Peek (do NOT pop) pending provider usage for this thread — up to
        // the number of assistant/tool-call rows in this batch. Entries are
        // consumed from the queue only after the transaction below commits,
        // so any failure before commit leaves them queued for a retry.
        let assistant_count = messages
            .iter()
            .filter(|(m, _)| {
                matches!(
                    m,
                    InfinityMessage::Assistant { .. } | InfinityMessage::ToolCall { .. }
                )
            })
            .count();
        let pending = self
            .db
            .peek_pending_usage(session_id.as_str(), assistant_count);
        fn tok(v: Option<u64>) -> Option<i64> {
            v.map(|n| i64::try_from(n).unwrap_or(i64::MAX))
        }
        let mut consumed = 0usize;
        let mut conn = self.db.lock()?;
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
            // Persist queued provider usage for this assistant/tool-call
            // message in the SAME transaction. INSERT OR IGNORE: a usage
            // conflict must never lose the message. A non-conflict usage
            // insert error is likewise logged and skipped — the message
            // still commits (usage is best-effort accounting; messages are
            // the record). The peeked entry counts as consumed either way
            // so later pairings stay aligned. User/tool-result rows never
            // consume usage; unconsumed pending entries (completions that
            // appended no message) stay queued for the next row.
            if matches!(
                msg,
                InfinityMessage::Assistant { .. } | InfinityMessage::ToolCall { .. }
            ) {
                if let Some(u) = pending.get(consumed) {
                    let inserted = tx.execute(
                        "INSERT OR IGNORE INTO message_usage (thread_id, ord, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_usd, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                        params![
                            session_id.as_str(),
                            next,
                            u.model,
                            tok(u.input_tokens),
                            tok(u.output_tokens),
                            tok(u.cache_read_tokens),
                            tok(u.cache_write_tokens),
                            tok(u.reasoning_tokens),
                            u.cost_usd,
                            u.created_at,
                        ],
                    );
                    if let Err(e) = inserted {
                        eprintln!(
                            "ember: usage insert failed for thread {} ord {} \
                             (message kept): {e}",
                            session_id.as_str(),
                            next
                        );
                    }
                    consumed += 1;
                }
            }
        }
        tx.commit().map_err(err)?;
        self.db.consume_pending_usage(session_id.as_str(), consumed);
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
        // NOTE: the upstream trait carries no compaction flag at spawn time;
        // compaction children are flagged afterwards via
        // `mark_thread_as_compaction`, where the scope role is flipped to
        // "compaction". The guard therefore applies here to every spawn,
        // and the concurrency count below excludes rows already flagged
        // `is_compaction=1` (P1 doc §2.3.2 / Q8 transient caveat).
        let mut conn = self.db.lock()?;
        let root: String = conn
            .query_row(
                "SELECT root_thread_id FROM threads WHERE thread_id=?1",
                params![parent_thread_id.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)?
            .unwrap_or_else(|| parent_thread_id.as_str().to_string());
        // Root depth is 0; a child of the root is depth 1 (its parent's
        // ancestor chain is empty), matching `get_ancestor_chain` length.
        let child_depth = Db::ancestor_count(&conn, parent_thread_id.as_str())? + 1;
        if child_depth as usize > self.max_depth {
            return Err(err(format!(
                "depth limit exceeded: child depth {} exceeds max_depth={}",
                child_depth, self.max_depth
            )));
        }
        let open_children: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE root_thread_id=?1 AND parent_thread_id IS NOT NULL AND closed=0 AND is_compaction=0",
                params![root],
                |r| r.get(0),
            )
            .map_err(err)?;
        if open_children.max(0) as usize >= self.max_concurrent {
            return Err(err(format!(
                "concurrency limit exceeded: max_concurrent={} open children already exist for root {}",
                self.max_concurrent, root
            )));
        }
        let tx = conn.transaction().map_err(err)?;
        // Slice-5 spawn cutoff: memory rows with id <= this stay visible
        // to an inherit-context child (fresh children sever ancestors).
        let spawn_memory_seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(id),0) FROM memory WHERE root_thread_id=?1",
                params![root],
                |r| r.get(0),
            )
            .map_err(err)?;
        tx.execute(
            "INSERT INTO threads (thread_id, parent_thread_id, root_thread_id, spawn_message_order, spawn_tool_call_id, is_subscription, fresh_context, spawn_memory_seq) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![new_id.as_str(), parent_thread_id.as_str(), root.as_str(), spawn_order, spawn_tool_call_id.as_str(), is_for_subscription_event as i64, fresh, spawn_memory_seq],
        )
        .map_err(err)?;
        tx.execute(
            "INSERT INTO thread_scopes (thread_id, parent_thread_id, root_thread_id, role, depth, spawned_at) VALUES (?1,?2,?3,'worker',?4,?5)",
            params![new_id.as_str(), parent_thread_id.as_str(), root, child_depth, now_unix()],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(new_id)
    }

    async fn is_thread_closed(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        self.flag(thread_id, "closed").await
    }
    async fn close_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error> {
        let conn = self.db.lock()?;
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
        let conn = self.db.lock()?;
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
        let conn = self.db.lock()?;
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
        let conn = self.db.lock()?;
        conn.execute(
            "UPDATE threads SET is_compaction=1 WHERE thread_id=?1",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        // Compaction is only flagged after spawn (upstream trait has no
        // compaction flag at spawn time), so flip/create the scope row here.
        Db::ensure_scope_row(&conn, thread_id.as_str(), "compaction")?;
        conn.execute(
            "UPDATE thread_scopes SET role='compaction' WHERE thread_id=?1",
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
        let conn = self.db.lock()?;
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
        let conn = self.db.lock()?;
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
        let conn = self.db.lock()?;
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
        let conn = self.db.lock()?;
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
        let conv = SqliteConversationStore::new(db.clone());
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

    fn open_test_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("t.db")).expect("open");
        (dir, db)
    }

    async fn spawn_child(
        conv: &SqliteConversationStore,
        parent: &str,
        call_id: &str,
    ) -> Result<ThreadId, SqliteStoreError> {
        let parent_id = ThreadId::from(parent.to_string());
        let tool_call_id = rap_protocol::ToolCallId::from(call_id.to_string());
        conv.spawn_thread(&parent_id, &tool_call_id, false, SpawnContext::Fresh)
            .await
    }

    async fn ensure_root(conv: &SqliteConversationStore, root: &str) {
        let root_id = ThreadId::from(root.to_string());
        conv.ensure_root_thread(&root_id)
            .await
            .expect("ensure root");
    }

    #[tokio::test]
    async fn depth_guard_rejects_grandchild_at_max_depth_1() {
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::with_limits(db.clone(), 1, 4);
        ensure_root(&conv, "root-depth").await;
        let child = spawn_child(&conv, "root-depth", "call-child")
            .await
            .expect("child at depth 1");
        assert_eq!(
            conv.get_ancestor_chain(&child).await.expect("chain").len(),
            1
        );
        let scope = db
            .thread_scope(child.as_str())
            .expect("scope")
            .expect("scope row");
        assert_eq!(scope.depth, 1);
        let err = spawn_child(&conv, child.as_str(), "call-grandchild")
            .await
            .expect_err("grandchild rejected");
        assert!(err.to_string().contains("depth limit"), "{err}");
        assert!(err.to_string().contains("max_depth=1"), "{err}");
    }

    #[tokio::test]
    async fn concurrency_guard_blocks_second_child_until_first_closed() {
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::with_limits(db.clone(), 1, 1);
        ensure_root(&conv, "root-conc").await;
        let first = spawn_child(&conv, "root-conc", "call-first")
            .await
            .expect("first child");
        let err = spawn_child(&conv, "root-conc", "call-second")
            .await
            .expect_err("second child rejected");
        assert!(err.to_string().contains("concurrency limit"), "{err}");
        assert!(err.to_string().contains("max_concurrent=1"), "{err}");
        assert!(db
            .close_thread_if_open(first.as_str())
            .expect("close first"));
        let second = spawn_child(&conv, "root-conc", "call-second")
            .await
            .expect("second child after first closed");
        assert_eq!(
            db.open_children_of_root("root-conc")
                .expect("open children"),
            vec![second.as_str().to_string()]
        );
    }

    #[tokio::test]
    async fn scope_row_created_on_spawn_and_bump_tool_calls_increments() {
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::new(db.clone());
        ensure_root(&conv, "root-scope").await;
        assert_eq!(db.thread_parent("root-scope").expect("root parent"), None);
        assert!(!db.is_worker_thread("root-scope").expect("root worker"));
        assert!(!db.is_worker_thread("unknown").expect("unknown worker"));
        let child = spawn_child(&conv, "root-scope", "call-scope")
            .await
            .expect("child");
        let scope = db
            .thread_scope(child.as_str())
            .expect("scope")
            .expect("scope row after spawn");
        assert_eq!(scope.thread_id, child.as_str());
        assert_eq!(scope.parent_thread_id.as_deref(), Some("root-scope"));
        assert_eq!(scope.root_thread_id.as_deref(), Some("root-scope"));
        assert_eq!(scope.role, "worker");
        assert_eq!(scope.depth, 1);
        assert_eq!(scope.rounds, 0);
        assert_eq!(scope.total_tokens, 0);
        assert_eq!(scope.tool_calls, 0);
        assert!(scope.spawned_at > 0);
        assert_eq!(scope.stopped_reason, None);
        assert_eq!(
            db.thread_parent(child.as_str()).expect("child parent"),
            Some("root-scope".to_string())
        );
        assert!(db.is_worker_thread(child.as_str()).expect("child worker"));
        assert_eq!(db.bump_tool_calls(child.as_str()).expect("bump 1"), 1);
        assert_eq!(db.bump_tool_calls(child.as_str()).expect("bump 2"), 2);
        db.add_child_usage(child.as_str(), 2, 150).expect("usage");
        let scope = db
            .thread_scope(child.as_str())
            .expect("scope")
            .expect("scope row after bumps");
        assert_eq!(scope.tool_calls, 2);
        assert_eq!(scope.rounds, 2);
        assert_eq!(scope.total_tokens, 150);
        // bump_tool_calls creates a minimal worker scope for a pre-ledger thread.
        ensure_root(&conv, "legacy-root").await;
        assert_eq!(db.thread_scope("legacy-root").expect("legacy scope"), None);
        assert_eq!(db.bump_tool_calls("legacy-root").expect("legacy bump"), 1);
        let legacy = db
            .thread_scope("legacy-root")
            .expect("legacy scope")
            .expect("legacy scope created");
        assert_eq!(legacy.role, "worker");
        assert_eq!(legacy.depth, 0);
        assert_eq!(legacy.tool_calls, 1);
    }

    #[tokio::test]
    async fn close_thread_if_open_flips_exactly_once() {
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::new(db.clone());
        ensure_root(&conv, "root-close").await;
        let child = spawn_child(&conv, "root-close", "call-close")
            .await
            .expect("child");
        assert!(db
            .close_thread_if_open(child.as_str())
            .expect("first close"));
        assert!(!db
            .close_thread_if_open(child.as_str())
            .expect("second close"));
        assert!(!db.close_thread_if_open("unknown").expect("unknown close"));
        assert!(conv.is_thread_closed(&child).await.expect("is closed"));
    }

    #[tokio::test]
    async fn record_stop_is_first_wins() {
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::new(db.clone());
        ensure_root(&conv, "root-stop").await;
        let child = spawn_child(&conv, "root-stop", "call-stop")
            .await
            .expect("child");
        assert!(db
            .record_stop(child.as_str(), "budget exceeded")
            .expect("record stop"));
        assert!(!db
            .record_stop(child.as_str(), "other reason")
            .expect("record stop again"));
        let scope = db
            .thread_scope(child.as_str())
            .expect("scope")
            .expect("scope row");
        assert_eq!(scope.stopped_reason.as_deref(), Some("budget exceeded"));
    }

    #[tokio::test]
    async fn mark_compaction_flips_scope_role() {
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::new(db.clone());
        ensure_root(&conv, "root-compact").await;
        let child = spawn_child(&conv, "root-compact", "call-compact")
            .await
            .expect("child");
        conv.mark_thread_as_compaction(&child)
            .await
            .expect("mark compaction");
        let scope = db
            .thread_scope(child.as_str())
            .expect("scope")
            .expect("scope row");
        assert_eq!(scope.role, "compaction");
    }

    fn usage_row(
        model: &str,
        input: u64,
        output: u64,
        cached: u64,
        reasoning: Option<u64>,
        cost: Option<f64>,
        created_at: f64,
    ) -> NewMessageUsage {
        NewMessageUsage {
            model: model.into(),
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_tokens: Some(cached),
            cache_write_tokens: None,
            reasoning_tokens: reasoning,
            cost_usd: cost,
            created_at,
        }
    }

    #[test]
    fn usage_aggregates_per_thread_model_and_day() {
        let (_dir, db) = open_test_db();
        let day1 = 86400.0 * 20_000.0 + 3600.0;
        let day2 = day1 + 86400.0;
        db.record_usage(
            "thread-a",
            0,
            &usage_row("m/1", 100, 40, 10, Some(7), Some(0.5), day1),
        )
        .expect("row1");
        db.record_usage(
            "thread-a",
            1,
            &usage_row("m/1", 200, 60, 20, None, None, day1),
        )
        .expect("row2");
        db.record_usage(
            "thread-b",
            0,
            &usage_row("m/2", 50, 25, 0, Some(3), Some(0.25), day2),
        )
        .expect("row3");

        let total = db.usage_totals().expect("totals");
        assert_eq!(total.api_calls, 3);
        assert_eq!(total.input_tokens, 350);
        assert_eq!(total.output_tokens, 125);
        assert_eq!(total.cache_read_tokens, 30);
        assert_eq!(total.reasoning_tokens, 10);
        assert_eq!(total.cost_usd, Some(0.75));

        let a = db.usage_for_thread("thread-a").expect("thread a");
        assert_eq!(a.api_calls, 2);
        assert_eq!(a.input_tokens, 300);
        assert_eq!(a.cost_usd, Some(0.5));
        let none = db.usage_for_thread("thread-unknown").expect("unknown");
        assert_eq!(none.api_calls, 0);
        assert_eq!(none.cost_usd, None);

        let by_model = db.usage_by_model().expect("by model");
        assert_eq!(by_model.len(), 2);
        assert_eq!(by_model[0].model, "m/1");
        assert_eq!(by_model[0].api_calls, 2);
        assert_eq!(by_model[0].sessions, 1);
        assert_eq!(by_model[0].input_tokens, 300);
        assert_eq!(by_model[0].cache_read_tokens, 30);
        assert_eq!(by_model[0].reasoning_tokens, 7);
        assert_eq!(by_model[1].model, "m/2");
        assert_eq!(by_model[1].sessions, 1);
        assert_eq!(by_model[1].cost_usd, Some(0.25));

        let days = db.usage_by_day(day1).expect("by day");
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].day, (day1 / 86400.0) as i64);
        assert_eq!(days[0].api_calls, 2);
        assert_eq!(days[0].input_tokens, 300);
        assert_eq!(days[0].sessions, 1);
        assert_eq!(days[1].day, (day1 / 86400.0) as i64 + 1);
        assert_eq!(days[1].input_tokens, 50);
        assert_eq!(days[1].sessions, 1);
    }

    #[tokio::test]
    async fn prechange_db_opens_with_rows_intact_and_zero_usage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("old.db");
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE threads (
                    thread_id TEXT PRIMARY KEY,
                    parent_thread_id TEXT,
                    root_thread_id TEXT NOT NULL,
                    spawn_message_order INTEGER,
                    spawn_tool_call_id TEXT,
                    closed INTEGER NOT NULL DEFAULT 0,
                    is_subscription INTEGER NOT NULL DEFAULT 0,
                    is_compaction INTEGER NOT NULL DEFAULT 0,
                    fresh_context INTEGER NOT NULL DEFAULT 0,
                    deleted_at INTEGER,
                    spawn_memory_seq INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE messages (
                    thread_id TEXT NOT NULL,
                    ord INTEGER NOT NULL,
                    dedup_id TEXT NOT NULL,
                    message_json TEXT NOT NULL,
                    PRIMARY KEY (thread_id, ord)
                );",
            )
            .expect("old schema");
            conn.execute(
                "INSERT INTO threads (thread_id, root_thread_id) VALUES ('legacy', 'legacy')",
                [],
            )
            .expect("old thread");
            let msg = InfinityMessage::from_message(infinity_provider_protocol::Message::user(
                "legacy hello",
            ));
            let json = serde_json::to_string(&msg).expect("json");
            conn.execute(
                "INSERT INTO messages (thread_id, ord, dedup_id, message_json) VALUES ('legacy',0,'d0',?1)",
                params![json],
            )
            .expect("old message");
        }
        let db = Db::open(&path).expect("migrated open");
        let conv = SqliteConversationStore::new(db.clone());
        let tid = ThreadId::from("legacy".to_string());
        let hist = conv
            .load_history_up_to(&tid, None, None)
            .await
            .expect("load legacy");
        assert_eq!(hist.len(), 1);
        let totals = db.usage_totals().expect("totals");
        assert_eq!(totals.api_calls, 0);
        assert_eq!(totals.input_tokens, 0);
        assert!(db.usage_by_model().expect("by model").is_empty());
    }

    #[tokio::test]
    async fn append_persists_queued_usage_with_assistant_only() {
        use infinity_provider_protocol::message::{AssistantContent, Text};
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::new(db.clone());
        let tid = ThreadId::from("thread-link".to_string());
        conv.ensure_root_thread(&tid).await.expect("ensure");
        db.queue_pending_usage(
            "thread-link",
            usage_row("m/1", 10, 5, 2, Some(1), None, now_unix() as f64),
        );
        let user = InfinityMessage::from_message(infinity_provider_protocol::Message::user("hi"));
        conv.append_messages(&tid, vec![(user, "d-user".into())])
            .await
            .expect("append user");
        assert_eq!(
            db.usage_totals().expect("totals").api_calls,
            0,
            "user rows never consume usage"
        );
        let assistant = InfinityMessage::Assistant {
            content: AssistantContent::Text(Text {
                text: "reply".into(),
            }),
        };
        conv.append_messages(&tid, vec![(assistant, "d-asst".into())])
            .await
            .expect("append assistant");
        let totals = db.usage_totals().expect("totals");
        assert_eq!(totals.api_calls, 1);
        assert_eq!(totals.input_tokens, 10);
        assert_eq!(totals.reasoning_tokens, 1);
        let conn = db.conn.lock().expect("lock");
        let ord: i64 = conn
            .query_row(
                "SELECT ord FROM message_usage WHERE thread_id='thread-link'",
                [],
                |r| r.get(0),
            )
            .expect("ord row");
        assert_eq!(ord, 1);
        drop(conn);

        assert!(db.purge_thread_scope("thread-link").expect("purge"));
        assert_eq!(db.usage_totals().expect("totals").api_calls, 0);
    }

    fn pending_len(db: &Db, thread_id: &str) -> usize {
        db.pending_usage
            .lock()
            .expect("pending lock")
            .get(thread_id)
            .map(|q| q.len())
            .unwrap_or(0)
    }

    fn assistant_reply(text: &str) -> InfinityMessage {
        use infinity_provider_protocol::message::{AssistantContent, Text};
        InfinityMessage::Assistant {
            content: AssistantContent::Text(Text { text: text.into() }),
        }
    }

    #[tokio::test]
    async fn failed_append_preserves_pending_usage_for_retry() {
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::new(db.clone());
        let tid = ThreadId::from("thread-retry".to_string());
        conv.ensure_root_thread(&tid).await.expect("ensure");
        db.queue_pending_usage(
            "thread-retry",
            usage_row("m/1", 10, 5, 2, Some(1), None, now_unix() as f64),
        );
        // Injected failure: every messages insert aborts.
        {
            let conn = db.conn.lock().expect("lock");
            conn.execute_batch(
                "CREATE TRIGGER fail_messages BEFORE INSERT ON messages \
                 BEGIN SELECT RAISE(ABORT, 'injected append failure'); END;",
            )
            .expect("trigger");
        }
        let err = conv
            .append_messages(&tid, vec![(assistant_reply("reply"), "d-asst".into())])
            .await;
        assert!(err.is_err(), "append must fail under injected trigger");
        assert_eq!(
            pending_len(&db, "thread-retry"),
            1,
            "failed append must not consume pending usage"
        );
        assert_eq!(db.usage_totals().expect("totals").api_calls, 0);
        {
            let conn = db.conn.lock().expect("lock");
            conn.execute_batch("DROP TRIGGER fail_messages;")
                .expect("drop trigger");
        }
        // Retry pairs the same queued entry with the retried message.
        conv.append_messages(&tid, vec![(assistant_reply("reply"), "d-asst".into())])
            .await
            .expect("retry append");
        assert_eq!(pending_len(&db, "thread-retry"), 0);
        let totals = db.usage_totals().expect("totals");
        assert_eq!(totals.api_calls, 1);
        assert_eq!(totals.input_tokens, 10);
    }

    #[tokio::test]
    async fn usage_insert_failure_does_not_lose_message() {
        let (_dir, db) = open_test_db();
        let conv = SqliteConversationStore::new(db.clone());
        let tid = ThreadId::from("thread-usage-fail".to_string());
        conv.ensure_root_thread(&tid).await.expect("ensure");
        db.queue_pending_usage(
            "thread-usage-fail",
            usage_row("m/1", 10, 5, 2, Some(1), None, now_unix() as f64),
        );
        // Injected failure: every message_usage insert aborts (RAISE(ABORT)
        // errors even under INSERT OR IGNORE).
        {
            let conn = db.conn.lock().expect("lock");
            conn.execute_batch(
                "CREATE TRIGGER fail_usage BEFORE INSERT ON message_usage \
                 BEGIN SELECT RAISE(ABORT, 'injected usage failure'); END;",
            )
            .expect("trigger");
        }
        conv.append_messages(&tid, vec![(assistant_reply("reply"), "d-asst".into())])
            .await
            .expect("message append must succeed despite usage failure");
        {
            let conn = db.conn.lock().expect("lock");
            let messages: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE thread_id='thread-usage-fail'",
                    [],
                    |r| r.get(0),
                )
                .expect("count messages");
            assert_eq!(messages, 1, "message must survive usage insert failure");
        }
        assert_eq!(db.usage_totals().expect("totals").api_calls, 0);
        assert_eq!(
            pending_len(&db, "thread-usage-fail"),
            0,
            "failed usage entry is dropped so later pairings stay aligned"
        );
    }

    #[test]
    fn pending_usage_queue_is_bounded() {
        let (_dir, db) = open_test_db();
        for _ in 0..(MAX_PENDING_USAGE_PER_THREAD + 5) {
            db.queue_pending_usage(
                "thread-cap",
                usage_row("m/1", 1, 1, 0, None, None, now_unix() as f64),
            );
        }
        assert_eq!(pending_len(&db, "thread-cap"), MAX_PENDING_USAGE_PER_THREAD);
    }

    #[test]
    fn record_usage_partial_fields_stay_null() {
        let (_dir, db) = open_test_db();
        let mut u = usage_row("m/1", 10, 5, 2, Some(1), None, now_unix() as f64);
        u.output_tokens = None;
        u.cache_read_tokens = None;
        u.reasoning_tokens = None;
        db.record_usage("thread-nulls", 0, &u).expect("record");
        type PartialRow = (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<f64>,
        );
        let conn = db.conn.lock().expect("lock");
        let row: PartialRow = conn
            .query_row(
                "SELECT input_tokens, output_tokens, cache_read_tokens, reasoning_tokens, cost_usd \
                 FROM message_usage WHERE thread_id='thread-nulls'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .expect("row");
        assert_eq!(row.0, Some(10));
        assert_eq!(row.1, None, "unreported output must persist as NULL");
        assert_eq!(row.2, None, "unreported cache_read must persist as NULL");
        assert_eq!(row.3, None, "unreported reasoning must persist as NULL");
        assert_eq!(row.4, None);
    }
}
