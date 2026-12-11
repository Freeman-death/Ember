//! P2 workflow engine: versioned stage definitions, artifact revision
//! handoffs, test-evidence capture, independent review, bounded rework,
//! and staging-only promotion of the approved artifact. See `docs/P2.md`.
//!
//! Invariants:
//! - An approval binds one exact artifact revision (SHA-256 manifest
//!   hash). Re-snapshotting a changed tree creates a new current
//!   revision, and promotion/preview look up approval for the *current*
//!   revision only, so a revision change invalidates prior approval.
//! - Failed or missing required test/review evidence for the current
//!   revision blocks approve/promote/preview/external actions.
//! - Stage order is enforced when evidence is recorded: test evidence
//!   is accepted only in the test stage (or the rework `build` stage a
//!   failure returns to), a review pass requires passing test evidence
//!   for the current revision, and no evidence is accepted once a run
//!   is terminal (`deployed`/`previewed`) or escalated. A review *fail*
//!   may still be recorded after approval; it supersedes the earlier
//!   pass, which is exactly what the use-time gate rechecks catch.
//! - Rework is bounded by `WorkflowConfig.max_rework_attempts`; hitting
//!   the cap escalates the run to the operator instead of looping.
//! - The only deploy target in P2 is a local staging directory
//!   (`environment = "staging"` hard-coded). There is no production
//!   promotion path in this module.

use crate::config::WorkflowConfig;
use crate::store::{
    now_unix, Db, ExternalActionRecord, SqliteStoreError, StagingDeploymentRecord,
    WorkflowApprovalRecord, WorkflowEvidenceRecord, WorkflowRunRecord,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub mod manifest;
use manifest::copy_tree;
pub use manifest::{compute_manifest, revision_hash, sha256_hex, ManifestEntry};

/// Typed workflow errors (T00b B4; formerly a String wrapper).
///
/// `Display` is the text shown at the CLI and tool-result boundaries,
/// so it carries only structured context — run/stage/action ids,
/// revision hashes, and paths *relative* to the artifact root (or a
/// sanitized source basename). Underlying io/serde errors are reduced
/// to a static operation + kind label at conversion time; their raw
/// messages (which can embed absolute paths) are never displayed.
/// Store errors delegate to `SqliteStoreError`'s already-sanitized
/// `Display`.
#[derive(Debug, Clone, thiserror::Error)]
pub enum WorkflowError {
    #[error("workflow: unknown workflow kind '{kind}' (expected app|service)")]
    UnknownKind { kind: String },
    #[error("workflow: unknown workflow run: {run_id}")]
    UnknownRun { run_id: String },
    #[error(
        "workflow: run {run_id} is escalated to the operator (rework cap reached); approve/promote/preview are blocked"
    )]
    Escalated { run_id: String },
    #[error("workflow: evidence refused: run {run_id} is in terminal state '{status}'")]
    Terminal { run_id: String, status: String },
    #[error("workflow: run {run_id} has no artifact snapshot yet")]
    NoArtifactSnapshot { run_id: String },
    #[error("workflow: snapshot store corruption for revision {revision}")]
    SnapshotCorruption { revision: String },
    #[error(
        "workflow: test evidence refused in stage '{stage}' (run status '{status}'): test evidence is only accepted in the test stage or rework build stage"
    )]
    TestStageRefused { stage: String, status: String },
    #[error("workflow: review verdict must be pass|fail, got '{verdict}'")]
    InvalidVerdict { verdict: String },
    #[error(
        "workflow: independent review required: reviewer '{reviewer}' must differ from builder '{creator}'"
    )]
    ReviewerNotIndependent { reviewer: String, creator: String },
    #[error(
        "workflow: review pass refused: latest test evidence for current revision {revision} is {status} (evidence {evidence_id}); a passing test is required before review pass"
    )]
    ReviewPassTestNotPass {
        revision: String,
        status: String,
        evidence_id: i64,
    },
    #[error(
        "workflow: review pass refused: no test evidence recorded for current revision {revision}; a passing test is required before review pass"
    )]
    ReviewPassNoTestEvidence { revision: String },
    #[error(
        "workflow: blocked: latest {kind} evidence for revision {revision} is {status} (evidence {evidence_id})"
    )]
    GateLatestNotPass {
        kind: String,
        revision: String,
        status: String,
        evidence_id: i64,
    },
    #[error("workflow: blocked: no {kind} evidence recorded for revision {revision}")]
    GateNoEvidence { kind: String, revision: String },
    #[error("workflow: unknown approval action '{action}'")]
    UnknownApprovalAction { action: String },
    #[error("workflow: approver identity is required")]
    ApproverRequired,
    #[error(
        "workflow: stale approval: artifact revision changed (current {current}, expected {expected}); prior approval is invalidated"
    )]
    StaleApproval { current: String, expected: String },
    #[error("workflow: blocked: no {action} approval for current revision {revision}")]
    MissingApproval { action: String, revision: String },
    #[error(
        "workflow: separate authorization required: no '{action}' approval for current revision {revision}"
    )]
    MissingExternalApproval { action: String, revision: String },
    #[error("workflow: {what} hash mismatch: expected {expected}, got {got}")]
    HashMismatch {
        what: String,
        expected: String,
        got: String,
    },
    #[error("workflow: no staging deployment for run {run_id}")]
    NoStagingDeployment { run_id: String },
    #[error("workflow: private preview is only for service briefs")]
    PreviewServiceOnly,
    #[error("workflow: external action must be send|publish|dns, got '{action}'")]
    InvalidExternalAction { action: String },
    #[error("workflow: artifact source is not a directory: {source_name}")]
    SourceNotDirectory { source_name: String },
    #[error("workflow: artifact source tree is empty: {source_name}")]
    EmptySourceTree { source_name: String },
    #[error("workflow: artifact tree contains a symlink: {path}")]
    Symlink { path: PathBuf },
    #[error("workflow: artifact tree contains a non-regular file: {path}")]
    NonRegularFile { path: PathBuf },
    #[error("workflow: path escapes artifact root: {path}")]
    PathEscapesRoot { path: PathBuf },
    #[error("workflow: unsafe path component in artifact: {path}")]
    UnsafePathComponent { path: PathBuf },
    #[error("workflow: {0}")]
    Store(#[from] SqliteStoreError),
    #[error("workflow: {operation} failed ({kind})")]
    Io {
        operation: &'static str,
        kind: &'static str,
    },
    #[error("workflow: data serialization failed ({kind})")]
    Serialization { kind: &'static str },
}

/// Convert an io error at a known call site into a sanitized
/// `Io` variant (static operation + kind; no path-bearing message).
pub(crate) fn io_with(operation: &'static str, e: &std::io::Error) -> WorkflowError {
    WorkflowError::Io {
        operation,
        kind: crate::store::errors::io_kind(e),
    }
}

impl From<std::io::Error> for WorkflowError {
    fn from(e: std::io::Error) -> Self {
        io_with("filesystem operation", &e)
    }
}

impl From<serde_json::Error> for WorkflowError {
    fn from(e: serde_json::Error) -> Self {
        WorkflowError::Serialization {
            kind: crate::store::errors::serde_kind(&e),
        }
    }
}

pub const TEMPLATE_VERSION: i64 = 1;
pub const ENV_STAGING: &str = "staging";

/// Versioned v1 stage templates. `template_version` is persisted on the
/// run and stage rows so later templates can coexist with v1 runs.
pub fn stage_template(kind: &str) -> Result<Vec<&'static str>, WorkflowError> {
    match kind {
        "app" => Ok(vec![
            "design",
            "build",
            "test",
            "review",
            "approve",
            "staging_deploy",
        ]),
        "service" => Ok(vec![
            "brief",
            "build",
            "test",
            "review",
            "approve",
            "private_preview",
        ]),
        other => Err(WorkflowError::UnknownKind {
            kind: other.to_string(),
        }),
    }
}

// ---- runs ----

pub fn create_run(
    db: &Db,
    kind: &str,
    title: &str,
    created_by: &str,
) -> Result<String, WorkflowError> {
    let template = stage_template(kind)?;
    let run_id = uuid::Uuid::new_v4().to_string();
    let now = now_unix();
    let first = template.first().copied().unwrap_or("design").to_string();
    let run = WorkflowRunRecord {
        run_id: run_id.clone(),
        kind: kind.to_string(),
        title: title.to_string(),
        created_by: created_by.to_string(),
        template_version: TEMPLATE_VERSION,
        status: "running".to_string(),
        current_stage: first,
        artifact_revision: None,
        artifact_manifest_json: None,
        artifact_source: None,
        artifact_snapshot: None,
        rework_attempts: 0,
        created_at: now,
        updated_at: now,
    };
    let staged: Vec<(i64, &str)> = template
        .iter()
        .enumerate()
        .map(|(i, k)| (i as i64, *k))
        .collect();
    db.insert_workflow_run(&run, &staged)?;
    Ok(run_id)
}

pub fn get_run(db: &Db, run_id: &str) -> Result<WorkflowRunRecord, WorkflowError> {
    db.get_workflow_run(run_id)?
        .ok_or_else(|| WorkflowError::UnknownRun {
            run_id: run_id.to_string(),
        })
}

fn ensure_not_escalated(run: &WorkflowRunRecord) -> Result<(), WorkflowError> {
    if run.status == "escalated" {
        return Err(WorkflowError::Escalated {
            run_id: run.run_id.clone(),
        });
    }
    Ok(())
}

/// Terminal runs (`deployed`/`previewed`) accept no further evidence:
/// the recorded artifact, evidence, and outcome are final.
fn ensure_not_terminal(run: &WorkflowRunRecord) -> Result<(), WorkflowError> {
    if run.status == "deployed" || run.status == "previewed" {
        return Err(WorkflowError::Terminal {
            run_id: run.run_id.clone(),
            status: run.status.clone(),
        });
    }
    Ok(())
}

/// Snapshot `source_dir` as the run's current artifact revision and copy
/// it to `<store_root>/artifacts/<run>/<revision>/`.
pub fn snapshot_artifact(
    db: &Db,
    run_id: &str,
    source_dir: &Path,
    store_root: &Path,
) -> Result<String, WorkflowError> {
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    let entries = compute_manifest(source_dir)?;
    let revision = revision_hash(&entries);
    let snapshot_dir = store_root.join("artifacts").join(run_id).join(&revision);
    if snapshot_dir.exists() {
        let existing = compute_manifest(&snapshot_dir)?;
        if revision_hash(&existing) != revision {
            return Err(WorkflowError::SnapshotCorruption { revision });
        }
    } else {
        copy_tree(source_dir, &snapshot_dir)?;
    }
    let manifest_json = serde_json::to_string(&entries)?;
    db.update_workflow_run_artifact(
        run_id,
        &revision,
        &manifest_json,
        &source_dir.to_string_lossy(),
        &snapshot_dir.to_string_lossy(),
        "running",
        "test",
    )?;
    // Design/brief and build are evidenced by the snapshot itself; later
    // stages reset so evidence for any older revision cannot be reused.
    let template = stage_template(&run.kind)?;
    for (i, key) in template.iter().enumerate() {
        let status = if i < 2 {
            "done"
        } else if *key == "test" {
            "running"
        } else {
            "pending"
        };
        db.set_workflow_stage_status(run_id, key, status)?;
    }
    Ok(revision)
}

fn current_revision(run: &WorkflowRunRecord) -> Result<String, WorkflowError> {
    run.artifact_revision
        .clone()
        .ok_or_else(|| WorkflowError::NoArtifactSnapshot {
            run_id: run.run_id.clone(),
        })
}

fn handle_failure(
    db: &Db,
    run: &WorkflowRunRecord,
    stage_key: &str,
    evidence_id: i64,
    cfg: &WorkflowConfig,
    reason: &str,
) -> Result<(), WorkflowError> {
    let attempt = run.rework_attempts + 1;
    db.set_workflow_stage_status(&run.run_id, stage_key, "failed")?;
    if attempt > cfg.max_rework_attempts as i64 {
        db.apply_workflow_rework(
            &run.run_id,
            stage_key,
            attempt,
            reason,
            evidence_id,
            "escalated",
            "operator",
        )?;
        return Ok(());
    }
    db.apply_workflow_rework(
        &run.run_id,
        stage_key,
        attempt,
        reason,
        evidence_id,
        "running",
        "build",
    )?;
    let template = stage_template(&run.kind)?;
    for key in template.iter() {
        let status = match *key {
            "build" => "running",
            "test" | "review" | "approve" => "pending",
            _ => {
                let stages = db.list_workflow_stages(&run.run_id)?;
                if stages.iter().any(|s| s.stage_key == *key && s.ordinal < 2) {
                    "done"
                } else {
                    "pending"
                }
            }
        };
        db.set_workflow_stage_status(&run.run_id, key, status)?;
    }
    Ok(())
}

/// Wall-clock limit for one workflow test command. Configurable via
/// `EMBER_WORKFLOW_TEST_TIMEOUT_SECS` (positive integer seconds);
/// defaults to 1800s. Invalid/zero values fall back to the default so a
/// typo cannot disable the guard (T00b A4).
fn test_command_timeout() -> Duration {
    let secs = std::env::var("EMBER_WORKFLOW_TEST_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(1800);
    Duration::from_secs(secs)
}

/// Run the exact test command, capture its log, and record evidence bound
/// to the current artifact revision.
pub fn run_test_evidence(
    db: &Db,
    run_id: &str,
    command: &str,
    work_dir: &Path,
    log_root: &Path,
    cfg: &WorkflowConfig,
) -> Result<WorkflowEvidenceRecord, WorkflowError> {
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    ensure_not_terminal(&run)?;
    // Stage order: test evidence runs only in the test stage, or in the
    // rework `build` stage a failure returns the run to (fix -> retest).
    // In review/approve/deploy stages the test outcome for the current
    // revision is already decided; a late test row would rewrite history.
    if run.current_stage != "test" && run.current_stage != "build" {
        return Err(WorkflowError::TestStageRefused {
            stage: run.current_stage,
            status: run.status,
        });
    }
    let revision = current_revision(&run)?;
    let timeout = test_command_timeout();
    let mut test_cmd = Command::new("sh");
    test_cmd.arg("-c").arg(command).current_dir(work_dir);
    // T00 Q6: workflow test commands get the same allowlisted env
    // (PATH/HOME/LC_* plus EMBER_SHELL_ENV_ALLOW) as the shell tool.
    crate::sys::env::apply_allowlisted_env(&mut test_cmd);
    // T00b A4: a hanging test must not block the workflow forever. The
    // command runs in its own process group; on timeout the whole group
    // is terminated and failed evidence is recorded with exit code -1.
    let (exit_code, log_bytes) = match crate::sys::process::output_with_timeout(test_cmd, timeout)?
    {
        Some(output) => {
            let exit_code = output.status.code().unwrap_or(-1);
            let mut bytes = output.stdout;
            bytes.extend_from_slice(b"\n--- stderr ---\n");
            bytes.extend_from_slice(&output.stderr);
            (exit_code, bytes)
        }
        None => {
            let secs = timeout.as_secs();
            let mut bytes = format!("timed out after {secs}s\n").into_bytes();
            bytes.extend_from_slice(b"\n--- stderr ---\n");
            bytes.extend_from_slice(
                format!("timed out after {secs}s (process group was terminated)").as_bytes(),
            );
            (-1, bytes)
        }
    };
    let log_dir = log_root.join(run_id);
    std::fs::create_dir_all(&log_dir).map_err(|e| io_with("create evidence log directory", &e))?;
    let existing = db.list_workflow_evidence(run_id)?.len();
    let log_path = log_dir.join(format!("test-{}.log", existing + 1));
    std::fs::write(&log_path, &log_bytes).map_err(|e| io_with("write evidence log", &e))?;
    let status = if exit_code == 0 { "pass" } else { "fail" };
    let ev = WorkflowEvidenceRecord {
        id: 0,
        run_id: run_id.to_string(),
        stage_key: "test".to_string(),
        kind: "test".to_string(),
        status: status.to_string(),
        revision_hash: revision,
        actor: "test-runner".to_string(),
        command: command.to_string(),
        exit_code: Some(exit_code as i64),
        log_path: Some(log_path.to_string_lossy().to_string()),
        log_hash: Some(sha256_hex(&log_bytes)),
        summary: format!("exit {exit_code}"),
        created_at: now_unix(),
    };
    let id = db.insert_workflow_evidence(&ev)?;
    if status == "pass" {
        db.set_workflow_stage_status(run_id, "test", "done")?;
        db.set_workflow_stage_status(run_id, "review", "running")?;
        db.set_workflow_run_status(run_id, "running", "review")?;
    } else {
        let fresh = get_run(db, run_id)?;
        handle_failure(
            db,
            &fresh,
            "test",
            id,
            cfg,
            &format!("test failed: exit {exit_code}"),
        )?;
    }
    let mut recorded = ev;
    recorded.id = id;
    Ok(recorded)
}

/// Record an independent review verdict against the current revision.
/// The reviewer must differ from the run creator.
pub fn record_review_evidence(
    db: &Db,
    run_id: &str,
    reviewer: &str,
    verdict: &str,
    summary: &str,
    cfg: &WorkflowConfig,
) -> Result<WorkflowEvidenceRecord, WorkflowError> {
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    ensure_not_terminal(&run)?;
    if verdict != "pass" && verdict != "fail" {
        return Err(WorkflowError::InvalidVerdict {
            verdict: verdict.to_string(),
        });
    }
    if reviewer.trim().is_empty() || reviewer == run.created_by {
        return Err(WorkflowError::ReviewerNotIndependent {
            reviewer: reviewer.to_string(),
            creator: run.created_by,
        });
    }
    let revision = current_revision(&run)?;
    // Stage order: a review *pass* transition requires passing test
    // evidence for the current revision. Without it the run could reach
    // awaiting_approval while its test stage never ran. A review *fail*
    // is always recordable on a non-terminal run (it only ever makes
    // the gates stricter, and supersedes an earlier pass after approval).
    if verdict == "pass" {
        let evidence = db.list_workflow_evidence(run_id)?;
        match latest_evidence(&evidence, "test", &revision) {
            Some(ev) if ev.status == "pass" => {}
            Some(ev) => {
                return Err(WorkflowError::ReviewPassTestNotPass {
                    revision,
                    status: ev.status.clone(),
                    evidence_id: ev.id,
                });
            }
            None => {
                return Err(WorkflowError::ReviewPassNoTestEvidence { revision });
            }
        }
    }
    let ev = WorkflowEvidenceRecord {
        id: 0,
        run_id: run_id.to_string(),
        stage_key: "review".to_string(),
        kind: "review".to_string(),
        status: verdict.to_string(),
        revision_hash: revision,
        actor: reviewer.to_string(),
        command: String::new(),
        exit_code: None,
        log_path: None,
        log_hash: None,
        summary: summary.to_string(),
        created_at: now_unix(),
    };
    let id = db.insert_workflow_evidence(&ev)?;
    if verdict == "pass" {
        db.set_workflow_stage_status(run_id, "review", "done")?;
        db.set_workflow_stage_status(run_id, "approve", "running")?;
        db.set_workflow_run_status(run_id, "awaiting_approval", "approve")?;
    } else {
        let fresh = get_run(db, run_id)?;
        handle_failure(
            db,
            &fresh,
            "review",
            id,
            cfg,
            &format!("review failed: {summary}"),
        )?;
    }
    let mut recorded = ev;
    recorded.id = id;
    Ok(recorded)
}

fn latest_evidence<'a>(
    evidence: &'a [WorkflowEvidenceRecord],
    kind: &str,
    revision: &str,
) -> Option<&'a WorkflowEvidenceRecord> {
    evidence
        .iter()
        .filter(|e| e.kind == kind && e.revision_hash == revision)
        .max_by_key(|e| e.id)
}

/// Latest test and latest review evidence for `revision` must both pass.
pub fn gates_pass(db: &Db, run: &WorkflowRunRecord) -> Result<(), WorkflowError> {
    let revision = current_revision(run)?;
    let evidence = db.list_workflow_evidence(&run.run_id)?;
    for kind in ["test", "review"] {
        match latest_evidence(&evidence, kind, &revision) {
            Some(ev) if ev.status == "pass" => {}
            Some(ev) => {
                return Err(WorkflowError::GateLatestNotPass {
                    kind: kind.to_string(),
                    revision: revision.clone(),
                    status: ev.status.clone(),
                    evidence_id: ev.id,
                });
            }
            None => {
                return Err(WorkflowError::GateNoEvidence {
                    kind: kind.to_string(),
                    revision,
                });
            }
        }
    }
    Ok(())
}

pub const APPROVE_ACTIONS: &[&str] = &[
    "staging_deploy",
    "private_preview",
    "send",
    "publish",
    "dns",
];

/// Persist an explicit approval for `action` bound to the exact current
/// artifact revision. `expected_revision` must match it; a changed
/// revision yields a stale-approval error.
pub fn approve(
    db: &Db,
    run_id: &str,
    action: &str,
    approver: &str,
    expected_revision: &str,
) -> Result<i64, WorkflowError> {
    if !APPROVE_ACTIONS.contains(&action) {
        return Err(WorkflowError::UnknownApprovalAction {
            action: action.to_string(),
        });
    }
    if approver.trim().is_empty() {
        return Err(WorkflowError::ApproverRequired);
    }
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    let revision = current_revision(&run)?;
    if expected_revision != revision {
        return Err(WorkflowError::StaleApproval {
            current: revision,
            expected: expected_revision.to_string(),
        });
    }
    gates_pass(db, &run)?;
    let id = db.insert_workflow_approval(run_id, action, &revision, approver)?;
    if action == "staging_deploy" || action == "private_preview" {
        db.set_workflow_stage_status(run_id, "approve", "done")?;
        db.set_workflow_stage_status(run_id, action, "running")?;
        db.set_workflow_run_status(run_id, "running", action)?;
    }
    Ok(id)
}

pub fn approval_for(
    db: &Db,
    run_id: &str,
    action: &str,
    revision: &str,
) -> Result<Option<WorkflowApprovalRecord>, WorkflowError> {
    let approvals = db.list_workflow_approvals(run_id)?;
    Ok(approvals
        .into_iter()
        .filter(|a| a.action == action && a.revision_hash == revision)
        .max_by_key(|a| a.id))
}

fn snapshot_dir_of(run: &WorkflowRunRecord) -> Result<PathBuf, WorkflowError> {
    let snapshot =
        run.artifact_snapshot
            .clone()
            .ok_or_else(|| WorkflowError::NoArtifactSnapshot {
                run_id: run.run_id.clone(),
            })?;
    Ok(PathBuf::from(snapshot))
}

fn verify_tree_hash(dir: &Path, expected: &str, what: &str) -> Result<(), WorkflowError> {
    let entries = compute_manifest(dir)?;
    let got = revision_hash(&entries);
    if got != expected {
        return Err(WorkflowError::HashMismatch {
            what: what.to_string(),
            expected: expected.to_string(),
            got,
        });
    }
    Ok(())
}

/// Promote the approved snapshot to `<staging_root>/<run_id>/` (the only
/// deploy target in P2) and verify the staged tree by read-back.
pub fn promote_to_staging(
    db: &Db,
    run_id: &str,
    staging_root: &Path,
) -> Result<StagingDeploymentRecord, WorkflowError> {
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    let revision = current_revision(&run)?;
    gates_pass(db, &run)?;
    if approval_for(db, run_id, "staging_deploy", &revision)?.is_none() {
        return Err(WorkflowError::MissingApproval {
            action: "staging_deploy".to_string(),
            revision,
        });
    }
    let snapshot = snapshot_dir_of(&run)?;
    verify_tree_hash(&snapshot, &revision, "artifact snapshot")?;
    let dest = staging_root.join(run_id);
    if dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(|e| io_with("clear staging destination", &e))?;
    }
    copy_tree(&snapshot, &dest)?;
    let verified = match verify_tree_hash(&dest, &revision, "staging") {
        Ok(()) => revision.clone(),
        Err(e) => {
            let failed = StagingDeploymentRecord {
                id: 0,
                run_id: run_id.to_string(),
                environment: ENV_STAGING.to_string(),
                revision_hash: revision,
                staging_path: dest.to_string_lossy().to_string(),
                verified_hash: None,
                status: "failed".to_string(),
                created_at: now_unix(),
            };
            let _ = db.insert_staging_deployment(&failed);
            return Err(e);
        }
    };
    let record = StagingDeploymentRecord {
        id: 0,
        run_id: run_id.to_string(),
        environment: ENV_STAGING.to_string(),
        revision_hash: revision,
        staging_path: dest.to_string_lossy().to_string(),
        verified_hash: Some(verified),
        status: "deployed".to_string(),
        created_at: now_unix(),
    };
    let id = db.insert_staging_deployment(&record)?;
    db.set_workflow_stage_status(run_id, "staging_deploy", "done")?;
    db.set_workflow_run_status(run_id, "deployed", "staging_deploy")?;
    let mut out = record;
    out.id = id;
    Ok(out)
}

/// Recompute the staged tree hash from disk and compare with the latest
/// deployed revision for the run.
pub fn verify_staging(db: &Db, run_id: &str, staging_root: &Path) -> Result<String, WorkflowError> {
    let deployments = db.list_staging_deployments(run_id)?;
    let latest = deployments
        .iter()
        .filter(|d| d.status == "deployed")
        .max_by_key(|d| d.id)
        .ok_or_else(|| WorkflowError::NoStagingDeployment {
            run_id: run_id.to_string(),
        })?;
    let dest = staging_root.join(run_id);
    verify_tree_hash(&dest, &latest.revision_hash, "staging")?;
    Ok(latest.revision_hash.clone())
}

/// Create (idempotently) the private preview for a service run that has a
/// `private_preview` approval for its current revision.
pub fn create_private_preview(
    db: &Db,
    run_id: &str,
    preview_root: &Path,
) -> Result<PathBuf, WorkflowError> {
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    if run.kind != "service" {
        return Err(WorkflowError::PreviewServiceOnly);
    }
    let revision = current_revision(&run)?;
    gates_pass(db, &run)?;
    if approval_for(db, run_id, "private_preview", &revision)?.is_none() {
        return Err(WorkflowError::MissingApproval {
            action: "private_preview".to_string(),
            revision,
        });
    }
    let snapshot = snapshot_dir_of(&run)?;
    verify_tree_hash(&snapshot, &revision, "artifact snapshot")?;
    let dest = preview_root.join(run_id);
    if dest.exists() {
        verify_tree_hash(&dest, &revision, "private preview")?;
    } else {
        std::fs::create_dir_all(preview_root)
            .map_err(|e| io_with("create preview directory", &e))?;
        copy_tree(&snapshot, &dest)?;
        verify_tree_hash(&dest, &revision, "private preview")?;
        // Manifest sidecar lives next to (not inside) the preview tree so
        // the verified artifact manifest stays exact.
        let manifest = serde_json::json!({
            "run_id": run_id,
            "revision": revision,
            "visibility": "private",
        });
        std::fs::write(
            preview_root.join(format!("{run_id}.json")),
            serde_json::to_string_pretty(&manifest)?,
        )
        .map_err(|e| io_with("write preview manifest", &e))?;
    }
    db.set_workflow_stage_status(run_id, "private_preview", "done")?;
    db.set_workflow_run_status(run_id, "previewed", "private_preview")?;
    Ok(dest)
}

/// Record authorization for a separate external action (send/publish/dns).
/// Performs no real external effect in P2; each action needs its own
/// approval for the current revision.
pub fn authorize_external_action(
    db: &Db,
    run_id: &str,
    action: &str,
) -> Result<ExternalActionRecord, WorkflowError> {
    if !["send", "publish", "dns"].contains(&action) {
        return Err(WorkflowError::InvalidExternalAction {
            action: action.to_string(),
        });
    }
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    let revision = current_revision(&run)?;
    // Use-time gate recheck, same as promote/preview: an approval was
    // granted when the gates passed, but a later failing review (same
    // revision) must block the external action until gates pass again.
    gates_pass(db, &run)?;
    let approval = approval_for(db, run_id, action, &revision)?.ok_or_else(|| {
        WorkflowError::MissingExternalApproval {
            action: action.to_string(),
            revision: revision.clone(),
        }
    })?;
    let id = db.insert_external_action(run_id, action, &revision, approval.id)?;
    Ok(ExternalActionRecord {
        id,
        run_id: run_id.to_string(),
        action: action.to_string(),
        revision_hash: revision,
        approval_id: approval.id,
        external_effect: 0,
        created_at: now_unix(),
    })
}

pub fn status_summary(db: &Db, run_id: &str) -> Result<String, WorkflowError> {
    let run = get_run(db, run_id)?;
    let mut out = format!(
        "run {} kind={} title={} status={} current_stage={} template_version={} rework={}\n",
        run.run_id,
        run.kind,
        run.title,
        run.status,
        run.current_stage,
        run.template_version,
        run.rework_attempts
    );
    match &run.artifact_revision {
        Some(rev) => out.push_str(&format!("artifact_revision={rev}\n")),
        None => out.push_str("artifact_revision=none\n"),
    }
    for stage in db.list_workflow_stages(run_id)? {
        out.push_str(&format!(
            "stage {}#{:02} {}={}\n",
            stage.ordinal, stage.template_version, stage.stage_key, stage.status
        ));
    }
    for ev in db.list_workflow_evidence(run_id)? {
        out.push_str(&format!(
            "evidence {} {} {}={} revision={} actor={}\n",
            ev.id, ev.kind, ev.stage_key, ev.status, ev.revision_hash, ev.actor
        ));
    }
    for approval in db.list_workflow_approvals(run_id)? {
        out.push_str(&format!(
            "approval {} action={} revision={} approver={}\n",
            approval.id, approval.action, approval.revision_hash, approval.approver
        ));
    }
    for dep in db.list_staging_deployments(run_id)? {
        out.push_str(&format!(
            "staging {} env={} status={} revision={} verified={} path={}\n",
            dep.id,
            dep.environment,
            dep.status,
            dep.revision_hash,
            dep.verified_hash.as_deref().unwrap_or("none"),
            dep.staging_path
        ));
    }
    for ext in db.list_external_actions(run_id)? {
        out.push_str(&format!(
            "external {} action={} approval={} external_effect={}\n",
            ext.id, ext.action, ext.approval_id, ext.external_effect
        ));
    }
    Ok(out)
}
