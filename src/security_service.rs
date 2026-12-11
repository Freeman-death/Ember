//! P7 milestone 1: authenticated security-service skeleton + honest job
//! states (local/disposable only; nothing here deploys anything).
//!
//! Design source: `docs/P7.md` sections 5.1, 5.6, 6 and 7 (milestone 1).
//! The P3 ingress patterns are reused (fail-closed bearer+tenant auth with
//! constant-time compare, minimum-secret startup refusal, bounded body/key
//! sizes, immediate-transaction SQLite ledger discipline — see
//! `crate::ingress`), but the P3 callback recorder is deliberately NOT the
//! analyst service: this module builds the missing job queue beside it.
//!
//! Honest states (the core M1 contract):
//! * Submission returns an acknowledgement meaning "recorded, not
//!   completed" (`completed: false`, `result_ref: null`). No response may
//!   claim completion before a linked worker result exists.
//! * `completed` is reachable only via [`JobStore::complete`] from
//!   `running`, and that transition refuses an empty result reference. A
//!   database CHECK constraint enforces `completed` implies a result ref.
//! * Lifecycle: `accepted` -> `queued` -> `running` ->
//!   `completed` / `failed` / `cancelled` / `dead_lettered` /
//!   `expired_dropped`. Failures are terminal with `finished_at` set.
//!
//! Queue semantics (section 5.6, M1-scoped):
//! * Idempotent enqueue: replay of the same key + same request fingerprint
//!   returns the original job; same key with a different fingerprint or a
//!   different tenant is a conflict (409), never a merge and never a new job.
//! * Cancellation: accepted/queued/running jobs cancel; a cancelled job can
//!   never afterwards complete (completion requires `running`). Cancelling
//!   an already-cancelled job is idempotent; cancelling other terminal
//!   jobs is a conflict. "Stop at the next safe boundary" during a real run
//!   is the M2 worker's duty; the store guarantees the state race outcome.
//! * Retry caps: transient failures requeue with backoff until
//!   `max_attempts` (default 3, ceiling 5, snapshotted per job), then the
//!   job is `dead_lettered` and stays visible with its error class and
//!   request hash. Deterministic failures go straight to `failed`.
//! * Expiry drop: queued/accepted jobs whose `expires_at` has passed are
//!   dropped at pickup (claim) or sweep to `expired_dropped` with reason
//!   class `scope_expired`; attempts are not consumed and no result exists.
//! * Overload: per-tenant queued cap enforced inside the submission
//!   transaction; overflow is refused with backpressure (429) and does not
//!   burn the idempotency key.
//! * Recovery: on open, `accepted` jobs promote to `queued` and `running`
//!   jobs return to `queued` with class `worker_interrupted` (the
//!   interrupted attempt was already counted at claim) — EXCEPT a job
//!   interrupted at `attempts >= max_attempts`, which dead-letters visibly
//!   on recovery instead of being requeued. The retry cap is a hard
//!   ceiling in every layer (recovery, claim, fail): no path may run a job
//!   past its snapshotted `max_attempts`. Lease/checkpoint fencing is M2
//!   worker composition, out of scope here.
//!
//! Non-goals (later milestones): driving the real security loop (M2),
//! isolation/deploy spec (M3), connectors (M4), ops/backup hardening (M5),
//! release governance (M6). Queue rows carry references and hashes only —
//! never raw findings or evidence content.

use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

use crate::ingress::{
    constant_time_eq, read_request, HttpRequest, HttpResponse, MAX_BODY_LEN, MAX_KEY_LEN,
    MIN_SECRET_LEN,
};
use crate::update::sha256_hex;

/// Activities a job may request (P7 section 5.1: import/triage/draft only).
pub const ALLOWED_ACTIVITIES: [&str; 3] = ["import", "triage", "draft"];
/// Default per-job attempt cap (adopted M1 default; P7 states no number).
pub const DEFAULT_MAX_ATTEMPTS: i64 = 3;
/// Hard ceiling for `max_attempts`.
pub const MAX_ATTEMPTS_CEILING: i64 = 5;
/// Default per-tenant queued (accepted+queued) cap (adopted M1 default).
pub const DEFAULT_MAX_QUEUED: i64 = 100;
/// Default per-tenant running cap enforced at claim (adopted M1 default).
pub const DEFAULT_MAX_RUNNING: i64 = 4;
/// Maximum evidence references per job.
pub const MAX_EVIDENCE_REFS: usize = 32;
/// Maximum length of one evidence reference.
pub const MAX_REF_LEN: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("service token is missing or shorter than {0} characters")]
    WeakToken(usize),
    #[error("tenant must not be empty")]
    EmptyTenant,
    #[error("invalid service configuration: {0}")]
    BadConfig(String),
    #[error("database error: {0}")]
    Db(String),
    #[error("idempotency key conflict")]
    Conflict,
    #[error("queue full: backpressure")]
    QueueFull,
    #[error("job not found")]
    NotFound,
    #[error("invalid job state transition: {0}")]
    InvalidTransition(String),
    #[error("completion requires a non-empty result reference")]
    MissingResultRef,
}

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub token: String,
    pub tenant: String,
    /// Build/deploy revision reported by /healthz for readback checks.
    pub revision: String,
    /// Attempt cap snapshotted onto each submitted job.
    pub max_attempts: i64,
    /// Per-tenant cap on accepted+queued jobs; overflow gets backpressure.
    pub max_queued: i64,
    /// Per-tenant cap on concurrently running jobs, enforced at claim.
    pub max_running: i64,
}

fn parse_cap(name: &str, default: i64, min: i64, max: i64) -> Result<i64, ServiceError> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => {
            let n: i64 = v
                .trim()
                .parse()
                .map_err(|_| ServiceError::BadConfig(format!("{name} is not an integer")))?;
            if n < min || n > max {
                return Err(ServiceError::BadConfig(format!(
                    "{name}={n} outside allowed range {min}..={max}"
                )));
            }
            Ok(n)
        }
        _ => Ok(default),
    }
}

impl ServiceConfig {
    /// Build config from the environment. Fails closed: a missing or short
    /// token is an error, never a default (P3 pattern, section 5.4).
    pub fn from_env() -> Result<Self, ServiceError> {
        let token = std::env::var("EMBER_SECURITY_SERVICE_TOKEN").unwrap_or_default();
        if token.len() < MIN_SECRET_LEN {
            return Err(ServiceError::WeakToken(MIN_SECRET_LEN));
        }
        let tenant = std::env::var("EMBER_SECURITY_SERVICE_TENANT")
            .unwrap_or_else(|_| "operator".to_string());
        if tenant.trim().is_empty() {
            return Err(ServiceError::EmptyTenant);
        }
        let revision = std::env::var("EMBER_REVISION").unwrap_or_else(|_| "unknown".to_string());
        Ok(Self {
            token,
            tenant,
            revision,
            max_attempts: parse_cap(
                "EMBER_SECURITY_SERVICE_MAX_ATTEMPTS",
                DEFAULT_MAX_ATTEMPTS,
                1,
                MAX_ATTEMPTS_CEILING,
            )?,
            max_queued: parse_cap(
                "EMBER_SECURITY_SERVICE_MAX_QUEUED",
                DEFAULT_MAX_QUEUED,
                1,
                1_000_000,
            )?,
            max_running: parse_cap(
                "EMBER_SECURITY_SERVICE_MAX_RUNNING",
                DEFAULT_MAX_RUNNING,
                1,
                10_000,
            )?,
        })
    }

    /// Test/fixture convenience (never used for service startup). Fails
    /// closed like startup: a short token or empty tenant panics here
    /// rather than silently building a config `from_env` would refuse.
    pub fn new(token: impl Into<String>, tenant: impl Into<String>) -> Self {
        let token = token.into();
        let tenant = tenant.into();
        assert!(
            token.len() >= MIN_SECRET_LEN,
            "ServiceConfig::new token must be at least {MIN_SECRET_LEN} chars"
        );
        assert!(
            !tenant.trim().is_empty(),
            "ServiceConfig::new tenant must be non-empty"
        );
        Self {
            token,
            tenant,
            revision: "test".to_string(),
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            max_queued: DEFAULT_MAX_QUEUED,
            max_running: DEFAULT_MAX_RUNNING,
        }
    }
}

/// Current time as unix seconds (0 before the epoch, never negative here).
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Backoff before a transient-failure retry becomes claimable again.
/// Attempt counts are 1-based (the attempt that just failed).
pub fn backoff_secs(attempts: i64) -> i64 {
    match attempts {
        i64::MIN..=1 => 5,
        2 => 30,
        _ => 120,
    }
}

/// Validate a service bind address fail-closed (P7 section 5.x: loopback
/// or private networks only in M1; deployment is a later approval).
/// Accepts only an `IP:port` literal whose address is loopback, RFC1918
/// private, or link-local. Wildcard (`0.0.0.0`/`[::]`), public, and
/// hostname forms are refused — never resolved, so there is no
/// DNS-rebinding gap between validation and bind.
pub fn validate_bind_addr(addr: &str) -> Result<std::net::SocketAddr, ServiceError> {
    use std::net::{IpAddr, SocketAddr};
    let parsed: SocketAddr = addr.parse().map_err(|_| {
        ServiceError::BadConfig(format!(
            "bind address `{addr}` must be an IP:port literal (loopback/private only)"
        ))
    })?;
    let allowed = match parsed.ip() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            // Loopback, unique-local fc00::/7, unicast link-local fe80::/10.
            let seg0 = v6.segments()[0];
            v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    };
    if !allowed {
        return Err(ServiceError::BadConfig(format!(
            "bind address `{addr}` refused: must be loopback, RFC1918 private, or link-local (wildcard/public bind is not permitted in M1)"
        )));
    }
    Ok(parsed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Accepted,
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    DeadLettered,
    ExpiredDropped,
}

impl JobState {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobState::Accepted => "accepted",
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Completed => "completed",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
            JobState::DeadLettered => "dead_lettered",
            JobState::ExpiredDropped => "expired_dropped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "accepted" => JobState::Accepted,
            "queued" => JobState::Queued,
            "running" => JobState::Running,
            "completed" => JobState::Completed,
            "failed" => JobState::Failed,
            "cancelled" => JobState::Cancelled,
            "dead_lettered" => JobState::DeadLettered,
            "expired_dropped" => JobState::ExpiredDropped,
            _ => return None,
        })
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            JobState::Completed
                | JobState::Failed
                | JobState::Cancelled
                | JobState::DeadLettered
                | JobState::ExpiredDropped
        )
    }
}

/// A submission request (already authenticated and tenant-bound by caller).
#[derive(Debug, Clone)]
pub struct SubmitJob {
    pub workspace_id: String,
    pub scope_hash: String,
    /// Opaque evidence references (ids/hashes only, never content).
    pub evidence_refs: Vec<String>,
    pub activity: String,
    pub budget_profile: String,
    /// Scope/job expiry as unix seconds; None means no expiry recorded.
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub job_id: String,
    pub idempotency_key: String,
    pub tenant: String,
    pub workspace_id: String,
    pub scope_hash: String,
    pub evidence_refs: Vec<String>,
    pub activity: String,
    pub budget_profile: String,
    /// Hash of the canonical request (tenant, workspace, scope, refs,
    /// activity, budget, expiry). Never contains raw content beyond refs.
    pub request_hash: String,
    pub state: JobState,
    pub attempts: i64,
    pub max_attempts: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub next_attempt_at: Option<i64>,
    /// Present only when `state == Completed` (enforced by CHECK + code).
    pub result_ref: Option<String>,
    pub last_error_class: Option<String>,
    pub expires_at: Option<i64>,
}

impl Job {
    /// Honesty invariant: completion is claimed only for a completed job
    /// that actually carries a result reference.
    pub fn is_completed(&self) -> bool {
        self.state == JobState::Completed
            && self.result_ref.as_deref().is_some_and(|r| !r.is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct SubmitOutcome {
    pub job: Job,
    /// True when this submission created the job; false on idempotent replay.
    pub created: bool,
}

fn request_hash(tenant: &str, req: &SubmitJob) -> String {
    let canonical = json!({
        "tenant": tenant,
        "workspace_id": req.workspace_id,
        "scope_hash": req.scope_hash,
        "evidence_refs": req.evidence_refs,
        "activity": req.activity,
        "budget_profile": req.budget_profile,
        "expires_at": req.expires_at,
    });
    sha256_hex(canonical.to_string().as_bytes())
}

const COLUMNS: &str = "job_id, idempotency_key, tenant, workspace_id, scope_hash, \
    evidence_refs, activity, budget_profile, request_hash, state, attempts, \
    max_attempts, created_at, updated_at, started_at, finished_at, \
    next_attempt_at, result_ref, last_error_class, expires_at";

fn row_to_job(row: &rusqlite::Row<'_>) -> Result<Job, rusqlite::Error> {
    let refs_json: String = row.get(5)?;
    let evidence_refs: Vec<String> = serde_json::from_str(&refs_json).unwrap_or_default();
    let state_raw: String = row.get(9)?;
    let state = JobState::parse(&state_raw).unwrap_or(JobState::Failed);
    Ok(Job {
        job_id: row.get(0)?,
        idempotency_key: row.get(1)?,
        tenant: row.get(2)?,
        workspace_id: row.get(3)?,
        scope_hash: row.get(4)?,
        evidence_refs,
        activity: row.get(6)?,
        budget_profile: row.get(7)?,
        request_hash: row.get(8)?,
        state,
        attempts: row.get(10)?,
        max_attempts: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        started_at: row.get(14)?,
        finished_at: row.get(15)?,
        next_attempt_at: row.get(16)?,
        result_ref: row.get(17)?,
        last_error_class: row.get(18)?,
        expires_at: row.get(19)?,
    })
}

/// Durable scoped job queue (SQLite, WAL, immediate transactions — the P3
/// ledger discipline applied to job records).
pub struct JobStore {
    conn: Mutex<Connection>,
}

impl JobStore {
    pub fn open(path: &Path) -> Result<Self, ServiceError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| ServiceError::Db(e.to_string()))?;
            }
        }
        let conn = Connection::open(path).map_err(|e| ServiceError::Db(e.to_string()))?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS security_jobs (
                job_id TEXT PRIMARY KEY,
                idempotency_key TEXT NOT NULL UNIQUE,
                tenant TEXT NOT NULL,
                workspace_id TEXT NOT NULL,
                scope_hash TEXT NOT NULL,
                evidence_refs TEXT NOT NULL,
                activity TEXT NOT NULL
                    CHECK (activity IN ('import', 'triage', 'draft')),
                budget_profile TEXT NOT NULL,
                request_hash TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN (
                    'accepted', 'queued', 'running', 'completed', 'failed',
                    'cancelled', 'dead_lettered', 'expired_dropped')),
                attempts INTEGER NOT NULL DEFAULT 0,
                max_attempts INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                started_at INTEGER,
                finished_at INTEGER,
                next_attempt_at INTEGER,
                result_ref TEXT,
                last_error_class TEXT,
                expires_at INTEGER,
                CHECK (attempts >= 0),
                CHECK (max_attempts >= 1),
                CHECK (attempts <= max_attempts),
                CHECK (CASE WHEN state IN ('accepted', 'queued', 'running')
                            THEN finished_at IS NULL
                            ELSE finished_at IS NOT NULL END),
                CHECK (CASE WHEN state = 'completed'
                            THEN result_ref IS NOT NULL AND length(result_ref) > 0
                            ELSE result_ref IS NULL END)
            );
            CREATE INDEX IF NOT EXISTS security_jobs_pickup_idx
                ON security_jobs (tenant, state, created_at, job_id);
            CREATE INDEX IF NOT EXISTS security_jobs_state_idx
                ON security_jobs (tenant, state, created_at);",
        )
        .map_err(|e| ServiceError::Db(e.to_string()))?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.recover_on_open(now_secs())?;
        Ok(store)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, ServiceError> {
        self.conn
            .lock()
            .map_err(|_| ServiceError::Db("queue lock poisoned".to_string()))
    }

    /// Restart recovery: accepted jobs promote to queued; jobs interrupted
    /// mid-run return to queued with their attempt already counted —
    /// EXCEPT jobs interrupted at `attempts >= max_attempts`, which
    /// dead-letter visibly here (error class `worker_interrupted`) instead
    /// of being requeued to run past their snapshot cap. Without this a
    /// crash-looping worker would execute a job unboundedly on the final
    /// attempt and never dead-letter (review round 1, BLOCKING-1).
    fn recover_on_open(&self, now: i64) -> Result<(), ServiceError> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        tx.execute(
            "UPDATE security_jobs SET state = 'queued', updated_at = ?1 \
             WHERE state = 'accepted'",
            params![now],
        )
        .map_err(|e| ServiceError::Db(e.to_string()))?;
        // Exhausted first: interrupted at the cap dead-letters, visibly.
        tx.execute(
            "UPDATE security_jobs \
             SET state = 'dead_lettered', updated_at = ?1, finished_at = ?1, \
                 last_error_class = 'worker_interrupted' \
             WHERE state = 'running' AND attempts >= max_attempts",
            params![now],
        )
        .map_err(|e| ServiceError::Db(e.to_string()))?;
        // Remaining interrupted jobs (attempts remain) requeue as before.
        tx.execute(
            "UPDATE security_jobs \
             SET state = 'queued', updated_at = ?1, \
                 last_error_class = 'worker_interrupted', \
                 next_attempt_at = NULL \
             WHERE state = 'running'",
            params![now],
        )
        .map_err(|e| ServiceError::Db(e.to_string()))?;
        tx.commit().map_err(|e| ServiceError::Db(e.to_string()))?;
        Ok(())
    }

    fn fetch(conn: &Connection, tenant: &str, job_id: &str) -> Result<Option<Job>, ServiceError> {
        conn.query_row(
            &format!("SELECT {COLUMNS} FROM security_jobs WHERE tenant = ?1 AND job_id = ?2"),
            params![tenant, job_id],
            row_to_job,
        )
        .optional()
        .map_err(|e| ServiceError::Db(e.to_string()))
    }

    /// Idempotently enqueue a job. Replay (same key, tenant and request
    /// fingerprint) returns the existing job and creates nothing. The same
    /// key under a different tenant or with a different fingerprint is a
    /// conflict. Queue-cap overflow refuses before insert (key not burned).
    pub fn submit(
        &self,
        tenant: &str,
        idempotency_key: &str,
        req: &SubmitJob,
        max_attempts: i64,
        max_queued: i64,
        now: i64,
    ) -> Result<SubmitOutcome, ServiceError> {
        let hash = request_hash(tenant, req);
        let refs_json = serde_json::to_string(&req.evidence_refs)
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT tenant, request_hash FROM security_jobs WHERE idempotency_key = ?1",
                params![idempotency_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        if let Some((existing_tenant, existing_hash)) = existing {
            if existing_tenant == tenant && existing_hash == hash {
                let job_id: String = tx
                    .query_row(
                        "SELECT job_id FROM security_jobs WHERE idempotency_key = ?1",
                        params![idempotency_key],
                        |r| r.get(0),
                    )
                    .map_err(|e| ServiceError::Db(e.to_string()))?;
                let job = Self::fetch(&tx, tenant, &job_id)?
                    .ok_or(ServiceError::Db("job vanished during replay".into()))?;
                tx.commit().map_err(|e| ServiceError::Db(e.to_string()))?;
                return Ok(SubmitOutcome {
                    job,
                    created: false,
                });
            }
            return Err(ServiceError::Conflict);
        }
        let queued: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM security_jobs \
                 WHERE tenant = ?1 AND state IN ('accepted', 'queued')",
                params![tenant],
                |r| r.get(0),
            )
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        if queued >= max_queued {
            return Err(ServiceError::QueueFull);
        }
        let job_id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO security_jobs (
                job_id, idempotency_key, tenant, workspace_id, scope_hash,
                evidence_refs, activity, budget_profile, request_hash, state,
                attempts, max_attempts, created_at, updated_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'accepted', 0, ?10, ?11, ?11, ?12)",
            params![
                job_id,
                idempotency_key,
                tenant,
                req.workspace_id,
                req.scope_hash,
                refs_json,
                req.activity,
                req.budget_profile,
                hash,
                max_attempts,
                now,
                req.expires_at,
            ],
        )
        .map_err(|e| ServiceError::Db(e.to_string()))?;
        // Promotion accepted -> queued happens in the same committed
        // transaction. The acknowledgement still reports the `accepted`
        // recorded step (see handler); recovery-on-open promotes any
        // `accepted` row a future split-commit change might leave behind.
        tx.execute(
            "UPDATE security_jobs SET state = 'queued', updated_at = ?1 \
             WHERE job_id = ?2 AND state = 'accepted'",
            params![now, job_id],
        )
        .map_err(|e| ServiceError::Db(e.to_string()))?;
        let job = Self::fetch(&tx, tenant, &job_id)?
            .ok_or(ServiceError::Db("job vanished after insert".into()))?;
        tx.commit().map_err(|e| ServiceError::Db(e.to_string()))?;
        Ok(SubmitOutcome { job, created: true })
    }

    /// Drop accepted/queued jobs whose recorded expiry has passed.
    /// Returns how many jobs were dropped. Attempts are not consumed.
    pub fn sweep_expired(&self, tenant: &str, now: i64) -> Result<usize, ServiceError> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE security_jobs \
                 SET state = 'expired_dropped', updated_at = ?1, \
                     finished_at = ?1, last_error_class = 'scope_expired' \
                 WHERE tenant = ?2 AND state IN ('accepted', 'queued') \
                   AND expires_at IS NOT NULL AND expires_at <= ?1",
                params![now, tenant],
            )
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        Ok(n)
    }

    /// Atomically claim the oldest due queued job for the tenant:
    /// expired jobs are dropped first, exhausted jobs (attempts at cap,
    /// e.g. legacy rows requeued before the recovery fix) dead-letter
    /// visibly and are never claimed, the per-tenant running cap applies,
    /// and claiming increments the attempt counter — never past the
    /// job's snapshotted `max_attempts`.
    pub fn claim_next(
        &self,
        tenant: &str,
        max_running: i64,
        now: i64,
    ) -> Result<Option<Job>, ServiceError> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        tx.execute(
            "UPDATE security_jobs \
             SET state = 'expired_dropped', updated_at = ?1, \
                 finished_at = ?1, last_error_class = 'scope_expired' \
             WHERE tenant = ?2 AND state IN ('accepted', 'queued') \
               AND expires_at IS NOT NULL AND expires_at <= ?1",
            params![now, tenant],
        )
        .map_err(|e| ServiceError::Db(e.to_string()))?;
        // Defense in depth for BLOCKING-1: any queued/accepted row already
        // at its cap (however it got there) dead-letters instead of running
        // again; the prior error class is preserved when one is recorded.
        tx.execute(
            "UPDATE security_jobs \
             SET state = 'dead_lettered', updated_at = ?1, finished_at = ?1, \
                 last_error_class = COALESCE(last_error_class, 'retry_exhausted') \
             WHERE tenant = ?2 AND state IN ('accepted', 'queued') \
               AND attempts >= max_attempts",
            params![now, tenant],
        )
        .map_err(|e| ServiceError::Db(e.to_string()))?;
        let running: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM security_jobs WHERE tenant = ?1 AND state = 'running'",
                params![tenant],
                |r| r.get(0),
            )
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        if running >= max_running {
            tx.commit().map_err(|e| ServiceError::Db(e.to_string()))?;
            return Ok(None);
        }
        let next_id: Option<String> = tx
            .query_row(
                "SELECT job_id FROM security_jobs \
                 WHERE tenant = ?1 AND state = 'queued' \
                   AND attempts < max_attempts \
                   AND (next_attempt_at IS NULL OR next_attempt_at <= ?2) \
                 ORDER BY created_at, rowid LIMIT 1",
                params![tenant, now],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        let Some(job_id) = next_id else {
            tx.commit().map_err(|e| ServiceError::Db(e.to_string()))?;
            return Ok(None);
        };
        let changed = tx
            .execute(
                "UPDATE security_jobs \
                 SET state = 'running', attempts = attempts + 1, updated_at = ?1, \
                     started_at = COALESCE(started_at, ?1), next_attempt_at = NULL \
                 WHERE tenant = ?2 AND job_id = ?3 AND state = 'queued' \
                   AND attempts < max_attempts",
                params![now, tenant, job_id],
            )
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        if changed != 1 {
            return Err(ServiceError::Db("claim race lost".into()));
        }
        let job = Self::fetch(&tx, tenant, &job_id)?
            .ok_or(ServiceError::Db("claimed job vanished".into()))?;
        tx.commit().map_err(|e| ServiceError::Db(e.to_string()))?;
        Ok(Some(job))
    }

    /// The ONLY path to `completed`: from `running`, with a non-empty
    /// result reference. Anything else is refused and changes nothing.
    pub fn complete(
        &self,
        tenant: &str,
        job_id: &str,
        result_ref: &str,
        now: i64,
    ) -> Result<Job, ServiceError> {
        if result_ref.trim().is_empty() {
            return Err(ServiceError::MissingResultRef);
        }
        let conn = self.lock()?;
        let changed = conn
            .execute(
                "UPDATE security_jobs \
                 SET state = 'completed', updated_at = ?1, finished_at = ?1, \
                     result_ref = ?2, last_error_class = NULL \
                 WHERE tenant = ?3 AND job_id = ?4 AND state = 'running'",
                params![now, result_ref, tenant, job_id],
            )
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        if changed != 1 {
            return Err(Self::transition_refusal(&conn, tenant, job_id, "complete")?);
        }
        Self::fetch(&conn, tenant, job_id)?.ok_or(ServiceError::Db("completed job vanished".into()))
    }

    /// Transient failure: requeue with backoff while attempts remain,
    /// otherwise dead-letter (visible, with error class and request hash).
    pub fn fail_transient(
        &self,
        tenant: &str,
        job_id: &str,
        error_class: &str,
        now: i64,
    ) -> Result<Job, ServiceError> {
        let conn = self.lock()?;
        let current = Self::fetch(&conn, tenant, job_id)?.ok_or(ServiceError::NotFound)?;
        if current.state != JobState::Running {
            return Err(ServiceError::InvalidTransition(format!(
                "cannot fail_transient from {}",
                current.state.as_str()
            )));
        }
        if current.attempts >= current.max_attempts {
            let changed = conn
                .execute(
                    "UPDATE security_jobs \
                     SET state = 'dead_lettered', updated_at = ?1, finished_at = ?1, \
                         last_error_class = ?2 \
                     WHERE tenant = ?3 AND job_id = ?4 AND state = 'running'",
                    params![now, error_class, tenant, job_id],
                )
                .map_err(|e| ServiceError::Db(e.to_string()))?;
            if changed != 1 {
                return Err(Self::transition_refusal(
                    &conn,
                    tenant,
                    job_id,
                    "fail_transient",
                )?);
            }
        } else {
            let due = now + backoff_secs(current.attempts);
            let changed = conn
                .execute(
                    "UPDATE security_jobs \
                     SET state = 'queued', updated_at = ?1, next_attempt_at = ?2, \
                         last_error_class = ?3 \
                     WHERE tenant = ?4 AND job_id = ?5 AND state = 'running'",
                    params![now, due, error_class, tenant, job_id],
                )
                .map_err(|e| ServiceError::Db(e.to_string()))?;
            if changed != 1 {
                return Err(Self::transition_refusal(
                    &conn,
                    tenant,
                    job_id,
                    "fail_transient",
                )?);
            }
        }
        Self::fetch(&conn, tenant, job_id)?
            .ok_or(ServiceError::Db("job vanished after failure".into()))
    }

    /// Deterministic failure: terminal `failed`, never retried.
    pub fn fail_deterministic(
        &self,
        tenant: &str,
        job_id: &str,
        error_class: &str,
        now: i64,
    ) -> Result<Job, ServiceError> {
        let conn = self.lock()?;
        let changed = conn
            .execute(
                "UPDATE security_jobs \
                 SET state = 'failed', updated_at = ?1, finished_at = ?1, \
                     last_error_class = ?2 \
                 WHERE tenant = ?3 AND job_id = ?4 AND state = 'running'",
                params![now, error_class, tenant, job_id],
            )
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        if changed != 1 {
            return Err(Self::transition_refusal(&conn, tenant, job_id, "fail")?);
        }
        Self::fetch(&conn, tenant, job_id)?.ok_or(ServiceError::Db("failed job vanished".into()))
    }

    /// Cancel accepted/queued/running jobs. Idempotent for an already
    /// cancelled job; other terminal states are a conflict (returned as
    /// InvalidTransition naming the current state).
    pub fn cancel(&self, tenant: &str, job_id: &str, now: i64) -> Result<Job, ServiceError> {
        let conn = self.lock()?;
        let current = Self::fetch(&conn, tenant, job_id)?.ok_or(ServiceError::NotFound)?;
        if current.state == JobState::Cancelled {
            return Ok(current);
        }
        if current.state.is_terminal() {
            return Err(ServiceError::InvalidTransition(format!(
                "cannot cancel from {}",
                current.state.as_str()
            )));
        }
        let changed = conn
            .execute(
                "UPDATE security_jobs \
                 SET state = 'cancelled', updated_at = ?1, finished_at = ?1 \
                 WHERE tenant = ?2 AND job_id = ?3 \
                   AND state IN ('accepted', 'queued', 'running')",
                params![now, tenant, job_id],
            )
            .map_err(|e| ServiceError::Db(e.to_string()))?;
        if changed != 1 {
            return Err(Self::transition_refusal(&conn, tenant, job_id, "cancel")?);
        }
        Self::fetch(&conn, tenant, job_id)?.ok_or(ServiceError::Db("cancelled job vanished".into()))
    }

    fn transition_refusal(
        conn: &Connection,
        tenant: &str,
        job_id: &str,
        op: &str,
    ) -> Result<ServiceError, ServiceError> {
        match Self::fetch(conn, tenant, job_id)? {
            None => Ok(ServiceError::NotFound),
            Some(job) => Ok(ServiceError::InvalidTransition(format!(
                "cannot {op} from {}",
                job.state.as_str()
            ))),
        }
    }

    pub fn get(&self, tenant: &str, job_id: &str) -> Result<Option<Job>, ServiceError> {
        let conn = self.lock()?;
        Self::fetch(&conn, tenant, job_id)
    }

    pub fn list(
        &self,
        tenant: &str,
        state: Option<JobState>,
        limit: usize,
    ) -> Result<Vec<Job>, ServiceError> {
        let conn = self.lock()?;
        let mut jobs = Vec::new();
        if let Some(state) = state {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {COLUMNS} FROM security_jobs \
                     WHERE tenant = ?1 AND state = ?2 ORDER BY created_at, rowid LIMIT ?3"
                ))
                .map_err(|e| ServiceError::Db(e.to_string()))?;
            let rows = stmt
                .query_map(params![tenant, state.as_str(), limit as i64], row_to_job)
                .map_err(|e| ServiceError::Db(e.to_string()))?;
            for row in rows {
                jobs.push(row.map_err(|e| ServiceError::Db(e.to_string()))?);
            }
        } else {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {COLUMNS} FROM security_jobs \
                     WHERE tenant = ?1 ORDER BY created_at, rowid LIMIT ?2"
                ))
                .map_err(|e| ServiceError::Db(e.to_string()))?;
            let rows = stmt
                .query_map(params![tenant, limit as i64], row_to_job)
                .map_err(|e| ServiceError::Db(e.to_string()))?;
            for row in rows {
                jobs.push(row.map_err(|e| ServiceError::Db(e.to_string()))?);
            }
        }
        Ok(jobs)
    }

    /// Dead-letter visibility: tenant-scoped dead-lettered jobs with error
    /// class and request hash only (never content).
    pub fn dead_letters(&self, tenant: &str) -> Result<Vec<Job>, ServiceError> {
        self.list(tenant, Some(JobState::DeadLettered), 1000)
    }

    pub fn count(&self, tenant: &str) -> Result<i64, ServiceError> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT COUNT(*) FROM security_jobs WHERE tenant = ?1",
            params![tenant],
            |r| r.get(0),
        )
        .map_err(|e| ServiceError::Db(e.to_string()))
    }
}

fn json_response(status: u16, body: &Value) -> HttpResponse {
    HttpResponse {
        status,
        body: body.to_string(),
    }
}

fn error_response(status: u16, message: &str) -> HttpResponse {
    json_response(status, &json!({ "error": message }))
}

fn job_json(job: &Job) -> Value {
    json!({
        "job_id": job.job_id,
        "state": job.state.as_str(),
        "completed": job.is_completed(),
        "result_ref": job.result_ref,
        "idempotency_key": job.idempotency_key,
        "tenant": job.tenant,
        "workspace_id": job.workspace_id,
        "scope_hash": job.scope_hash,
        "evidence_refs": job.evidence_refs,
        "activity": job.activity,
        "budget_profile": job.budget_profile,
        "request_hash": job.request_hash,
        "attempts": job.attempts,
        "max_attempts": job.max_attempts,
        "created_at": job.created_at,
        "updated_at": job.updated_at,
        "started_at": job.started_at,
        "finished_at": job.finished_at,
        "next_attempt_at": job.next_attempt_at,
        "last_error_class": job.last_error_class,
        "expires_at": job.expires_at,
    })
}

fn str_field<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(Value::as_str)
}

/// Parse and validate a submission body. Returns (idempotency_key, job).
fn parse_submit(req: &HttpRequest, value: &Value) -> Result<(String, SubmitJob), HttpResponse> {
    let bad = |m: &str| error_response(400, m);
    let key = req
        .header("idempotency-key")
        .map(str::to_string)
        .filter(|k| !k.is_empty())
        .or_else(|| str_field(value, "idempotency_key").map(str::to_string))
        .filter(|k| k.len() <= MAX_KEY_LEN)
        .ok_or_else(|| bad("idempotency_key required (bounded length)"))?;
    let workspace_id = str_field(value, "workspace_id")
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| bad("workspace_id required"))?
        .to_string();
    let scope_hash = str_field(value, "scope_hash")
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| bad("scope_hash required"))?
        .to_string();
    let activity = str_field(value, "activity")
        .filter(|a| ALLOWED_ACTIVITIES.contains(a))
        .ok_or_else(|| bad("unsupported activity (allowed: import, triage, draft)"))?
        .to_string();
    let budget_profile = str_field(value, "budget_profile")
        .unwrap_or("default")
        .to_string();
    let mut evidence_refs = Vec::new();
    if let Some(refs) = value.get("evidence_refs") {
        let arr = refs
            .as_array()
            .ok_or_else(|| bad("evidence_refs must be an array of references"))?;
        if arr.len() > MAX_EVIDENCE_REFS {
            return Err(bad("too many evidence_refs"));
        }
        for r in arr {
            let Some(s) = r
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= MAX_REF_LEN)
            else {
                return Err(bad("evidence_refs entries must be bounded strings"));
            };
            evidence_refs.push(s.to_string());
        }
    }
    let expires_at = match value.get("expires_at") {
        None | Some(Value::Null) => None,
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| bad("expires_at must be integer unix seconds"))?,
    };
    Ok((
        key,
        SubmitJob {
            workspace_id,
            scope_hash,
            evidence_refs,
            activity,
            budget_profile,
            expires_at,
        },
    ))
}

/// Pure request handling (no socket I/O), mirroring the P3 handler shape.
///
/// Routes:
/// * `GET  /healthz` — unauthenticated by design; coarse status + revision
///   only (P7 section 5.1). Nothing else is reachable without auth.
/// * `POST /v1/jobs` — authenticated submit (202 recorded-not-completed).
/// * `GET  /v1/jobs` — authenticated tenant-scoped list (`?state=` filter).
/// * `GET  /v1/jobs/{id}` — authenticated status (tenant-scoped).
/// * `GET  /v1/jobs/{id}/result` — 200 only for a completed job's stored
///   result reference; 409 with the current honest state otherwise.
/// * `POST /v1/jobs/{id}/cancel` — authenticated cancel.
pub fn handle_service(store: &JobStore, config: &ServiceConfig, req: &HttpRequest) -> HttpResponse {
    if req.method == "GET" && req.path == "/healthz" {
        return json_response(
            200,
            &json!({
                "status": "ok",
                "service": "ember-security-service",
                "milestone": "m1-skeleton",
                "revision": config.revision,
            }),
        );
    }
    let presented = req
        .header("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if presented.is_empty() || !constant_time_eq(presented, &config.token) {
        return error_response(401, "unauthorized");
    }
    match req.header("x-ember-tenant") {
        Some(t) if constant_time_eq(t, &config.tenant) => {}
        _ => return error_response(403, "unknown or missing tenant"),
    }

    let path = req.path.split('?').next().unwrap_or(&req.path);
    let segments: Vec<&str> = path.split('/').collect();
    // ["", "v1", "jobs", ...]
    if segments.len() >= 3 && segments[1] == "v1" && segments[2] == "jobs" {
        match (req.method.as_str(), segments.len()) {
            ("POST", 3) => return handle_submit(store, config, req),
            ("GET", 3) => return handle_list(store, config, req),
            ("GET", 4) => return handle_status(store, config, segments[3]),
            ("GET", 5) if segments[4] == "result" => {
                return handle_result(store, config, segments[3])
            }
            ("POST", 5) if segments[4] == "cancel" => {
                return handle_cancel(store, config, segments[3])
            }
            _ => {}
        }
    }
    error_response(404, "not found")
}

fn store_error(e: &ServiceError) -> HttpResponse {
    match e {
        ServiceError::Conflict => error_response(409, "idempotency key conflict"),
        ServiceError::QueueFull => json_response(
            429,
            &json!({
                "error": "backpressure: queue full",
                "error_class": "queue-overload",
            }),
        ),
        ServiceError::NotFound => error_response(404, "job not found"),
        ServiceError::InvalidTransition(m) => json_response(
            409,
            &json!({ "error": "invalid job state transition", "detail": m }),
        ),
        ServiceError::MissingResultRef => {
            error_response(400, "completion requires a result reference")
        }
        _ => error_response(500, "job store unavailable"),
    }
}

fn handle_submit(store: &JobStore, config: &ServiceConfig, req: &HttpRequest) -> HttpResponse {
    if req.body.len() > MAX_BODY_LEN {
        return error_response(413, "payload too large");
    }
    let value: Value = match serde_json::from_str(&req.body) {
        Ok(v) => v,
        Err(_) => return error_response(400, "invalid json body"),
    };
    let (key, job_req) = match parse_submit(req, &value) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match store.submit(
        &config.tenant,
        &key,
        &job_req,
        config.max_attempts,
        config.max_queued,
        now_secs(),
    ) {
        Ok(outcome) if outcome.created => {
            // Acknowledgement: "recorded, not completed". The stored job is
            // already queued; completion needs a real worker result (M2).
            let mut body = job_json(&outcome.job);
            body["state"] = json!("accepted");
            body["completed"] = json!(false);
            body["result_ref"] = Value::Null;
            body["recorded_not_completed"] = json!(true);
            body["message"] = json!("recorded, not completed");
            body["duplicate"] = json!(false);
            json_response(202, &body)
        }
        Ok(outcome) => {
            let mut body = job_json(&outcome.job);
            body["duplicate"] = json!(true);
            if !outcome.job.is_completed() {
                body["recorded_not_completed"] = json!(true);
                body["message"] = json!("recorded, not completed");
            }
            json_response(200, &body)
        }
        Err(e) => store_error(&e),
    }
}

fn handle_list(store: &JobStore, config: &ServiceConfig, req: &HttpRequest) -> HttpResponse {
    let mut state: Option<JobState> = None;
    if let Some((_, query)) = req.path.split_once('?') {
        for pair in query.split('&') {
            if let Some(v) = pair.strip_prefix("state=") {
                state = JobState::parse(v);
                if state.is_none() {
                    return error_response(400, "unknown state filter");
                }
            }
        }
    }
    match store.list(&config.tenant, state, 1000) {
        Ok(jobs) => {
            let items: Vec<Value> = jobs.iter().map(job_json).collect();
            json_response(200, &json!({ "jobs": items, "count": items.len() }))
        }
        Err(e) => store_error(&e),
    }
}

fn handle_status(store: &JobStore, config: &ServiceConfig, job_id: &str) -> HttpResponse {
    match store.get(&config.tenant, job_id) {
        Ok(Some(job)) => json_response(200, &job_json(&job)),
        Ok(None) => error_response(404, "job not found"),
        Err(e) => store_error(&e),
    }
}

fn handle_result(store: &JobStore, config: &ServiceConfig, job_id: &str) -> HttpResponse {
    match store.get(&config.tenant, job_id) {
        Ok(Some(job)) if job.is_completed() => json_response(
            200,
            &json!({
                "job_id": job.job_id,
                "state": "completed",
                "completed": true,
                "result_ref": job.result_ref,
            }),
        ),
        Ok(Some(job)) => json_response(
            409,
            &json!({
                "job_id": job.job_id,
                "state": job.state.as_str(),
                "completed": false,
                "result_ref": Value::Null,
                "error": "result-not-ready",
                "message": "recorded, not completed",
            }),
        ),
        Ok(None) => error_response(404, "job not found"),
        Err(e) => store_error(&e),
    }
}

fn handle_cancel(store: &JobStore, config: &ServiceConfig, job_id: &str) -> HttpResponse {
    match store.cancel(&config.tenant, job_id, now_secs()) {
        Ok(job) => json_response(200, &job_json(&job)),
        Err(e) => store_error(&e),
    }
}

/// Accept loop: one thread per connection (P3 pattern). `stop` lets tests
/// shut the fixture down cleanly; the real binary never sets it.
pub fn serve_security(
    listener: &TcpListener,
    store: &Arc<JobStore>,
    config: &Arc<ServiceConfig>,
    stop: &Arc<AtomicBool>,
) {
    listener.set_nonblocking(true).ok();
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let store = Arc::clone(store);
                let config = Arc::clone(config);
                std::thread::spawn(move || {
                    // Accepted sockets may inherit O_NONBLOCK from the
                    // listener on BSD/macOS; the reader expects blocking.
                    let _ = stream.set_nonblocking(false);
                    if let Some(req) = read_request(&mut stream) {
                        let resp = handle_service(&store, &config, &req);
                        let reason = match resp.status {
                            200 => "OK",
                            202 => "Accepted",
                            400 => "Bad Request",
                            401 => "Unauthorized",
                            403 => "Forbidden",
                            404 => "Not Found",
                            409 => "Conflict",
                            413 => "Payload Too Large",
                            429 => "Too Many Requests",
                            _ => "Internal Server Error",
                        };
                        let out = format!(
                            "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                            resp.status,
                            reason,
                            resp.body.len(),
                            resp.body
                        );
                        let _ = stream.write_all(out.as_bytes());
                        let _ = stream.flush();
                    }
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}
