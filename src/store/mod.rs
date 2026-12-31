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

use rusqlite::Connection;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod agent_profiles;
pub mod errors;
pub mod events;
pub mod jobs;
mod legacy_command;
pub mod memory;
pub mod messages;
pub mod roles;
pub mod runs;
pub mod scopes;
pub mod skills;
mod snapshot_sources;
pub mod threads;
pub mod usage;
pub mod workflow;
pub mod workflow_defs;

#[cfg(test)]
mod tests;

pub(crate) use agent_profiles::agent_profile_on_connection;
pub use agent_profiles::{AgentProfile, DEFAULT_AGENT_PROFILE_ID};
pub use errors::SqliteStoreError;
pub use events::{
    configured_event_lease_secs, configured_event_max_attempts, event_lease_secs_setting,
    event_max_attempts_setting, event_retry_available_at, event_retry_backoff_secs, EnqueueResult,
    EventClaim, EventRecord, EventStatusCounts, NewEvent, WebhookEnqueueResult,
    DEFAULT_EVENT_LEASE_SECS, DEFAULT_EVENT_MAX_ATTEMPTS, EVENT_BACKOFF_BASE_SECS,
    EVENT_BACKOFF_MAX_SECS, EVENT_STATUS_CLAIMED, EVENT_STATUS_DEAD, EVENT_STATUS_DONE,
    EVENT_STATUS_FAILED, EVENT_STATUS_PENDING, WEBHOOK_CALLBACK_KIND, WEBHOOK_TELEGRAM_KIND,
};
pub use messages::{SqliteConversationStore, SqliteStateStore};
pub use roles::AgentRoleRecord;
pub(crate) use snapshot_sources::SnapshotDbSources;

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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
    /// Coalescing hint shared by clones. SQLite remains the source of truth.
    pub(crate) event_ready: Arc<tokio::sync::Notify>,
    pub path: std::path::PathBuf,
    pub(crate) deferred_errors: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) deferred_unsettled: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) command_slots: Option<Arc<tokio::sync::Semaphore>>,
    pub(crate) command_data_path: Option<std::path::PathBuf>,
    pub(crate) command_workspace: Option<Arc<(cap_std::fs::Dir, cap_std::fs::Dir)>>,
    root_history: Arc<std::sync::OnceLock<messages::RootHistory>>,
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

/// Schema records for T02. JSON fields retain their stored representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowDefRecord {
    pub def_id: String,
    pub name: String,
    pub description: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowDefVersionRecord {
    pub def_id: String,
    pub version: i64,
    pub status: String,
    pub input_schema_json: Option<String>,
    pub settings_json: String,
    pub created_at: i64,
    pub published_at: Option<i64>,
    pub checksum: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowNodeRecord {
    pub def_id: String,
    pub version: i64,
    pub node_key: String,
    pub kind: String,
    pub label: String,
    pub config_json: String,
    pub break_before: bool,
    pub pos_x: Option<f64>,
    pub pos_y: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowEdgeRecord {
    pub def_id: String,
    pub version: i64,
    pub edge_id: String,
    pub from_node: String,
    pub from_port: String,
    pub to_node: String,
    pub max_traversals: Option<i64>,
    pub on_exhausted: Option<String>,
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

impl Db {
    /// Enable trusted workflow definitions on this handle and its future clones.
    /// Both directories come from the host, never from event or graph input.
    pub fn with_command_workspace(
        mut self,
        workspace: &Path,
        data_dir: &Path,
    ) -> std::io::Result<Self> {
        use cap_std::{ambient_authority, fs::Dir};
        self.command_data_path = Some(data_dir.canonicalize()?);
        self.command_workspace = Some(Arc::new((
            Dir::open_ambient_dir(workspace, ambient_authority())?,
            Dir::open_ambient_dir(data_dir, ambient_authority())?,
        )));
        Ok(self)
    }

    pub fn open(path: &Path) -> Result<Db, SqliteStoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| SqliteStoreError::CreateDir {
                kind: errors::io_kind(&e),
            })?;
        }
        let mut conn = Connection::open(path).map_err(|e| SqliteStoreError::Open {
            kind: errors::rusqlite_kind(&e),
        })?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "cache_size", -16_000)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        // T00 Q4: numbered migrations (src/migrate.rs) replace the
        // former SCHEMA batch + ad-hoc ALTER/rebuild blocks. 0001 is
        // the old SCHEMA verbatim; 0002/0003 are the old ad-hoc repairs.
        crate::migrate::run(&mut conn)?;
        crate::agent::roles::seed_roles(&mut conn)?;
        Ok(Db {
            command_data_path: None,
            command_workspace: None,
            deferred_errors: Default::default(),
            deferred_unsettled: Default::default(),
            command_slots: None,
            conn: Arc::new(Mutex::new(conn)),
            event_ready: Arc::default(),
            path: path.to_path_buf(),
            root_history: Arc::default(),
            pending_usage: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(crate) fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, SqliteStoreError> {
        self.conn.lock().map_err(|_| SqliteStoreError::LockPoisoned)
    }

    // ---- job ledger (Ember-owned) ----
}
