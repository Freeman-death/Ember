//! Trusted workflow-host operations. No commands or gate policies run here.
//! A revision binds both content and the run's snapshot generation.

use super::{compute_manifest, copy_tree, io_with, revision_hash, WorkflowError};
use crate::store::{now_unix, Db, SqliteStoreError};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    #[error("workflow: inactive or superseded graph attempt")]
    Inactive,
    #[error("workflow: missing or stale artifact revision")]
    Stale,
    #[error("workflow: invalid graph evidence metadata")]
    Invalid,
    #[error("workflow: graph evidence storage failure")]
    Storage(#[from] rusqlite::Error),
    #[error(transparent)]
    Store(#[from] SqliteStoreError),
    #[error(transparent)]
    Snapshot(#[from] WorkflowError),
}

#[derive(Debug, Copy, Clone)]
pub struct Attempt<'a> {
    pub run_id: &'a str,
    pub node_key: &'a str,
    pub branch_id: &'a str,
    pub attempt: i64,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Revision {
    pub hash: String,
    pub generation: i64,
}

#[derive(Debug)]
pub struct Artifact {
    pub tainted: bool,
    pub revision: Revision,
    pub role: Option<String>,
    pub node_key: String,
    pub branch_id: String,
    pub attempt: i64,
    pub snapshot: PathBuf,
}

#[derive(Debug)]
pub struct Evidence {
    pub attempt: i64,
    pub role_version: Option<i64>,
    pub id: i64,
    pub revision: Revision,
    pub role: Option<String>,
    pub status: String,
    pub actor: String,
    pub summary: String,
    pub command: String,
    pub exit_code: Option<i64>,
    pub log_path: Option<String>,
    pub log_hash: Option<String>,
}

#[derive(Debug)]
pub struct Approval {
    pub id: i64,
    pub revision: Revision,
    pub role: Option<String>,
    pub approver: String,
}

#[derive(Debug)]
pub struct TestResult<'a> {
    pub command: &'a str,
    pub exit_code: i64,
    pub log_path: &'a str,
    pub log_hash: &'a str,
}

#[derive(Clone, Copy)]
enum WriteScope {
    Running,
    Active,
    Settling,
}

fn role_on(
    conn: &Connection,
    key: Attempt<'_>,
    scope: WriteScope,
) -> Result<Option<String>, GraphError> {
    conn.query_row(
        "SELECT n.role FROM node_runs n JOIN runs r USING(run_id)
         WHERE n.run_id=?1 AND n.node_key=?2 AND n.branch_id=?3 AND n.attempt=?4
         AND n.status='running' AND (r.status='running' OR (?5 AND r.status='waiting_input') OR (?6 AND r.status='paused'))
         AND NOT EXISTS(SELECT 1 FROM workflow_runs WHERE run_id=?1)
         AND NOT EXISTS(SELECT 1 FROM node_runs WHERE run_id=?1 AND node_key=?2
                         AND branch_id=?3 AND attempt>?4)",
        params![
            key.run_id,
            key.node_key,
            key.branch_id,
            key.attempt,
            !matches!(scope, WriteScope::Running), matches!(scope, WriteScope::Settling)
        ],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(GraphError::Inactive)
}

fn generation(conn: &Connection, run_id: &str) -> Result<i64, GraphError> {
    conn.query_row(
        "SELECT generation FROM run_artifact_epochs WHERE run_id=?1
             UNION ALL SELECT 0 WHERE NOT EXISTS(SELECT 1 FROM run_artifacts WHERE run_id=?1)
             AND NOT EXISTS(SELECT 1 FROM run_artifact_epochs WHERE run_id=?1)",
        [run_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(GraphError::Stale)
}

// Check the nearest existing ancestor before creating any directories.
// Check again after creation so a nested store can never recurse into itself.
fn artifact_store(source: &Path, root: &Path) -> Result<PathBuf, GraphError> {
    let source = source
        .canonicalize()
        .map_err(|e| io_with("resolve source", &e))?;
    let dir = std::path::absolute(root)
        .map_err(|e| io_with("resolve store", &e))?
        .join("artifacts");
    if dir
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(GraphError::Invalid);
    }
    let resolve = |path: &Path| {
        path.canonicalize()
            .map_err(|e| io_with("resolve store", &e))
    };
    for ancestor in dir.ancestors() {
        if ancestor
            .try_exists()
            .map_err(|e| io_with("inspect store", &e))?
        {
            if resolve(ancestor)?.starts_with(&source) {
                return Err(GraphError::Invalid);
            }
            break;
        }
    }
    std::fs::create_dir_all(&dir).map_err(|e| io_with("create graph artifact store", &e))?;
    let dir = resolve(&dir)?;
    if dir.starts_with(source) {
        return Err(GraphError::Invalid);
    }
    Ok(dir)
}

/// The caller supplies trusted host paths. A private temporary directory
/// prevents partial copies from becoming visible through run_artifacts.
pub fn snapshot(
    db: &Db,
    key: Attempt<'_>,
    expected_generation: i64,
    source: &Path,
    root: &Path,
) -> Result<Revision, GraphError> {
    {
        let conn = db.lock()?;
        role_on(&conn, key, WriteScope::Running)?;
        if generation(&conn, key.run_id)? != expected_generation {
            return Err(GraphError::Stale);
        }
    }
    let entries = compute_manifest(source)?;
    let hash = revision_hash(&entries);
    let manifest = serde_json::to_string(&entries).map_err(WorkflowError::from)?;
    let dir = artifact_store(source, root)?;
    let staged = crate::workflow::manifest::private_directory()
        .tempdir_in(&dir)
        .map_err(|e| io_with("stage graph artifact", &e))?;
    copy_tree(source, staged.path())?;
    if compute_manifest(staged.path())? != entries {
        return Err(WorkflowError::SnapshotCorruption { revision: hash }.into());
    }
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let revision = install(
        &tx,
        key,
        expected_generation,
        &SnapshotMetadata {
            hash,
            manifest,
            source: source.to_owned(),
            path: staged.path().to_owned(),
        },
        false,
    )?;
    commit_publication(db, tx)?;
    let _ = staged.keep();
    Ok(revision)
}

// install, record_review_on and record_test_on all end with wake_pending's
// INSERT ... ON CONFLICT DO NOTHING. Capture its count before committing;
// no gate or a duplicate reevaluation should not disturb an idle dispatcher.
fn commit_publication(db: &Db, tx: rusqlite::Transaction<'_>) -> Result<(), GraphError> {
    let queued = tx.changes() > 0;
    tx.commit()?;
    if queued {
        db.event_ready.notify_one();
    }
    Ok(())
}

pub(crate) struct SnapshotMetadata {
    pub hash: String,
    pub manifest: String,
    pub source: PathBuf,
    pub path: PathBuf,
}

pub(crate) fn install(
    tx: &Connection,
    key: Attempt<'_>,
    expected_generation: i64,
    snapshot: &SnapshotMetadata,
    settling: bool,
) -> Result<Revision, GraphError> {
    let SnapshotMetadata {
        hash,
        manifest,
        source,
        path,
    } = snapshot;
    let role = role_on(
        tx,
        key,
        if settling {
            WriteScope::Settling
        } else {
            WriteScope::Running
        },
    )?;
    if generation(tx, key.run_id)? != expected_generation {
        return Err(GraphError::Stale);
    }
    tx.execute(
        "INSERT INTO run_artifacts(run_id,artifact_revision,artifact_manifest_json,
       artifact_source,artifact_snapshot,node_key,branch_id,attempt,role,updated_at)
       VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
       ON CONFLICT(run_id) DO UPDATE SET artifact_revision=excluded.artifact_revision,
       artifact_manifest_json=excluded.artifact_manifest_json,artifact_source=excluded.artifact_source,
       artifact_snapshot=excluded.artifact_snapshot,node_key=excluded.node_key,
       branch_id=excluded.branch_id,attempt=excluded.attempt,role=excluded.role,
       updated_at=excluded.updated_at",
       params![
            key.run_id, hash, manifest,
            source.to_str().ok_or(GraphError::Invalid)?,
            path.to_str().ok_or(GraphError::Invalid)?,
            key.node_key, key.branch_id, key.attempt, role, now_unix(),
        ],
    )?;
    let generation = generation(tx, key.run_id)?;
    if generation <= expected_generation {
        return Err(GraphError::Stale);
    }
    crate::safety::trust::snapshot(tx, key.run_id, generation)?;
    crate::workflow::gate::wake_pending(tx, key.run_id)?;
    Ok(Revision {
        hash: hash.clone(),
        generation,
    })
}

pub fn current_artifact(db: &Db, run_id: &str) -> Result<Option<Artifact>, GraphError> {
    artifact_on(&*db.lock()?, run_id)
}

pub(crate) fn artifact_on(conn: &Connection, run_id: &str) -> Result<Option<Artifact>, GraphError> {
    Ok(conn
        .query_row(
            "SELECT artifact_revision,generation,role,node_key,branch_id,attempt,
                artifact_snapshot,COALESCE(t.tainted,1)
         FROM run_artifacts JOIN run_artifact_epochs USING(run_id)
         LEFT JOIN artifact_trust t USING(run_id,generation)
         WHERE run_id=?1 AND NOT EXISTS(SELECT 1 FROM workflow_runs WHERE run_id=?1)",
            [run_id],
            |r| {
                Ok(Artifact {
                    tainted: r.get(7)?,
                    revision: Revision {
                        hash: r.get(0)?,
                        generation: r.get(1)?,
                    },
                    role: r.get(2)?,
                    node_key: r.get(3)?,
                    branch_id: r.get(4)?,
                    attempt: r.get(5)?,
                    snapshot: PathBuf::from(r.get::<_, String>(6)?),
                })
            },
        )
        .optional()?)
}

fn write_on(
    tx: &Connection,
    key: Attempt<'_>,
    revision: &Revision,
    scope: WriteScope,
    insert: impl FnOnce(&Connection, Option<String>) -> rusqlite::Result<usize>,
) -> Result<i64, GraphError> {
    let role = role_on(tx, key, scope)?;
    let current: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_artifacts WHERE run_id=?1 AND artifact_revision=?2)",
        params![key.run_id, revision.hash],
        |r| r.get(0),
    )?;
    if !current || generation(tx, key.run_id)? != revision.generation {
        return Err(GraphError::Stale);
    }
    if insert(tx, role)? != 1 {
        return Err(GraphError::Invalid);
    }
    Ok(tx.last_insert_rowid())
}

pub fn record_review(
    db: &Db,
    key: Attempt<'_>,
    revision: &Revision,
    actor: &str,
    passed: bool,
    summary: &str,
) -> Result<i64, GraphError> {
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Only the sealed job's completion may speak for its reviewer thread.
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_agent_jobs j
         JOIN node_runs n USING(run_id,node_key,branch_id,attempt)
         WHERE j.run_id=?1 AND j.node_key=?2 AND j.branch_id=?3
         AND j.attempt=?4 AND n.role='reviewer')",
        params![key.run_id, key.node_key, key.branch_id, key.attempt],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(GraphError::Invalid);
    }
    let id = record_review_on(&tx, key, revision, actor, passed, summary, false)?;
    commit_publication(db, tx)?;
    Ok(id)
}

pub(crate) fn record_review_on(
    conn: &Connection,
    key: Attempt<'_>,
    revision: &Revision,
    actor: &str,
    passed: bool,
    summary: &str,
    settling: bool,
) -> Result<i64, GraphError> {
    if actor.trim().is_empty() {
        return Err(GraphError::Invalid);
    }
    let scope = if settling {
        WriteScope::Settling
    } else {
        WriteScope::Running
    };
    let id = write_on(conn, key, revision, scope, |tx, role| {
        tx.execute(
            "INSERT INTO workflow_evidence(run_id,stage_key,node_key,branch_id,attempt,role,
         revision_hash,created_at,kind,status,actor,summary)
         VALUES(?1,?2,?2,?3,?4,?5,?6,?7,'review',?8,?9,?10)",
            params![
                key.run_id,
                key.node_key,
                key.branch_id,
                key.attempt,
                role,
                revision.hash,
                now_unix(),
                if passed { "pass" } else { "fail" },
                actor,
                summary
            ],
        )
    })?;
    crate::workflow::gate::wake_pending(conn, key.run_id)?;
    Ok(id)
}

pub fn record_test(
    db: &Db,
    key: Attempt<'_>,
    revision: &Revision,
    result: &TestResult<'_>,
) -> Result<i64, GraphError> {
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = record_test_on(&tx, key, revision, result)?;
    commit_publication(db, tx)?;
    Ok(id)
}

pub(crate) fn record_test_on(
    conn: &Connection,
    key: Attempt<'_>,
    revision: &Revision,
    result: &TestResult<'_>,
) -> Result<i64, GraphError> {
    if [result.command, result.log_path, result.log_hash]
        .iter()
        .any(|s| s.trim().is_empty())
    {
        return Err(GraphError::Invalid);
    }
    let id = write_on(conn, key, revision, WriteScope::Active, |tx, role| {
        tx.execute(
            "INSERT INTO workflow_evidence(run_id,stage_key,node_key,branch_id,attempt,role,
         revision_hash,created_at,kind,status,command,exit_code,log_path,log_hash)
         VALUES(?1,?2,?2,?3,?4,?5,?6,?7,'test',?8,?9,?10,?11,?12)",
            params![
                key.run_id,
                key.node_key,
                key.branch_id,
                key.attempt,
                role,
                revision.hash,
                now_unix(),
                if result.exit_code == 0 {
                    "pass"
                } else {
                    "fail"
                },
                result.command,
                result.exit_code,
                result.log_path,
                result.log_hash
            ],
        )
    })?;
    crate::workflow::gate::wake_pending(conn, key.run_id)?;
    Ok(id)
}

pub fn approve(
    db: &Db,
    key: Attempt<'_>,
    revision: &Revision,
    action: &str,
    approver: &str,
) -> Result<i64, GraphError> {
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = approve_on(&tx, key, revision, action, approver)?;
    tx.commit()?;
    Ok(id)
}

pub(crate) fn approve_on(
    conn: &Connection,
    key: Attempt<'_>,
    revision: &Revision,
    action: &str,
    approver: &str,
) -> Result<i64, GraphError> {
    if action.trim().is_empty() || approver.trim().is_empty() {
        return Err(GraphError::Invalid);
    }
    write_on(conn, key, revision, WriteScope::Active, |tx, role| {
        tx.execute(
            "INSERT INTO workflow_approvals(run_id,stage_key,node_key,branch_id,attempt,role,
         revision_hash,created_at,action,approver)
         VALUES(?1,?2,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                key.run_id,
                key.node_key,
                key.branch_id,
                key.attempt,
                role,
                revision.hash,
                now_unix(),
                action,
                approver
            ],
        )
    })
}

pub fn current_evidence(
    db: &Db,
    key: Attempt<'_>,
    kind: &str,
) -> Result<Option<Evidence>, GraphError> {
    Ok(db
        .lock()?
        .query_row(
            "SELECT e.id,e.revision_hash,generation,e.role,e.status,e.actor,
                e.summary,e.command,e.exit_code,e.log_path,e.log_hash,e.attempt,n.role_version
         FROM workflow_evidence e JOIN run_artifacts a USING(run_id)
         JOIN run_artifact_epochs USING(run_id)
         LEFT JOIN node_runs n ON n.run_id=e.run_id AND n.node_key=e.node_key
          AND n.branch_id=e.branch_id AND n.attempt=e.attempt AND n.role=e.role
          AND n.thread_id=e.actor AND e.kind='review'
         WHERE e.run_id=?1 AND e.node_key=?2 AND e.branch_id=?3 AND e.attempt=?4
         AND e.kind=?5 AND e.revision_hash=a.artifact_revision AND e.id>evidence_floor
         AND NOT EXISTS(SELECT 1 FROM workflow_runs WHERE run_id=?1)
         AND NOT EXISTS(SELECT 1 FROM node_runs WHERE run_id=?1 AND node_key=?2
                        AND branch_id=?3 AND attempt>?4)
         ORDER BY e.id DESC LIMIT 1",
            params![key.run_id, key.node_key, key.branch_id, key.attempt, kind],
            |r| {
                Ok(Evidence {
                    attempt: r.get(11)?,
                    role_version: r.get(12)?,
                    id: r.get(0)?,
                    revision: Revision {
                        hash: r.get(1)?,
                        generation: r.get(2)?,
                    },
                    role: r.get(3)?,
                    status: r.get(4)?,
                    actor: r.get(5)?,
                    summary: r.get(6)?,
                    command: r.get(7)?,
                    exit_code: r.get(8)?,
                    log_path: r.get(9)?,
                    log_hash: r.get(10)?,
                })
            },
        )
        .optional()?)
}

pub fn current_approval(
    db: &Db,
    key: Attempt<'_>,
    action: &str,
) -> Result<Option<Approval>, GraphError> {
    Ok(db
        .lock()?
        .query_row(
            "SELECT e.id,e.revision_hash,generation,e.role,e.approver
         FROM workflow_approvals e JOIN run_artifacts a USING(run_id)
         JOIN run_artifact_epochs USING(run_id)
         WHERE e.run_id=?1 AND e.node_key=?2 AND e.branch_id=?3 AND e.attempt=?4
         AND e.action=?5 AND e.revision_hash=a.artifact_revision AND e.id>approval_floor
         AND NOT EXISTS(SELECT 1 FROM workflow_runs WHERE run_id=?1)
         AND NOT EXISTS(SELECT 1 FROM node_runs WHERE run_id=?1 AND node_key=?2
                        AND branch_id=?3 AND attempt>?4)
         ORDER BY e.id DESC LIMIT 1",
            params![key.run_id, key.node_key, key.branch_id, key.attempt, action],
            |r| {
                Ok(Approval {
                    id: r.get(0)?,
                    revision: Revision {
                        hash: r.get(1)?,
                        generation: r.get(2)?,
                    },
                    role: r.get(3)?,
                    approver: r.get(4)?,
                })
            },
        )
        .optional()?)
}
