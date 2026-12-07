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
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug)]
pub struct WorkflowError(pub String);

impl std::fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "workflow: {}", self.0)
    }
}
impl std::error::Error for WorkflowError {}

fn werr(msg: impl Into<String>) -> WorkflowError {
    WorkflowError(msg.into())
}

impl From<SqliteStoreError> for WorkflowError {
    fn from(e: SqliteStoreError) -> Self {
        WorkflowError(e.0)
    }
}
impl From<std::io::Error> for WorkflowError {
    fn from(e: std::io::Error) -> Self {
        WorkflowError(e.to_string())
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
        other => Err(werr(format!(
            "unknown workflow kind '{other}' (expected app|service)"
        ))),
    }
}

// ---- SHA-256 (in-crate, no new dependency; verified vs known vectors) ----

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

// ---- artifact manifest ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ManifestEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), WorkflowError> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        entries.push(entry?.path());
    }
    entries.sort();
    for path in entries {
        let md = std::fs::symlink_metadata(&path)?;
        let ft = md.file_type();
        if ft.is_symlink() {
            return Err(werr(format!(
                "artifact tree contains a symlink: {}",
                path.display()
            )));
        }
        if ft.is_dir() {
            collect_files(&path, out)?;
        } else if ft.is_file() {
            out.push(path);
        } else {
            return Err(werr(format!(
                "artifact tree contains a non-regular file: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Compute the sorted manifest of a directory tree. Rejects symlinks,
/// non-regular files, and empty trees; relative paths only.
pub fn compute_manifest(root: &Path) -> Result<Vec<ManifestEntry>, WorkflowError> {
    if !root.is_dir() {
        return Err(werr(format!(
            "artifact source is not a directory: {}",
            root.display()
        )));
    }
    let mut files = Vec::new();
    collect_files(root, &mut files)?;
    if files.is_empty() {
        return Err(werr(format!(
            "artifact source tree is empty: {}",
            root.display()
        )));
    }
    let mut entries = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(root)
            .map_err(|_| werr(format!("path escapes artifact root: {}", path.display())))?
            .to_path_buf();
        for component in rel.components() {
            match component {
                std::path::Component::Normal(_) => {}
                _ => {
                    return Err(werr(format!(
                        "unsafe path component in artifact: {}",
                        path.display()
                    )))
                }
            }
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let bytes = std::fs::read(&path)?;
        entries.push(ManifestEntry {
            path: rel_str,
            size: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

pub fn revision_hash(entries: &[ManifestEntry]) -> String {
    let mut canonical = String::new();
    for e in entries {
        canonical.push_str(&e.path);
        canonical.push('\0');
        canonical.push_str(&e.size.to_string());
        canonical.push('\0');
        canonical.push_str(&e.sha256);
        canonical.push('\n');
    }
    sha256_hex(canonical.as_bytes())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), WorkflowError> {
    // Validate (rejects symlinks) before copying anything.
    let _ = compute_manifest(src)?;
    std::fs::create_dir_all(dst)?;
    let mut files = Vec::new();
    collect_files(src, &mut files)?;
    for path in files {
        let rel = path
            .strip_prefix(src)
            .map_err(|_| werr(format!("path escapes artifact root: {}", path.display())))?;
        let target = dst.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&path, &target)?;
    }
    Ok(())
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
        .ok_or_else(|| werr(format!("unknown workflow run: {run_id}")))
}

fn ensure_not_escalated(run: &WorkflowRunRecord) -> Result<(), WorkflowError> {
    if run.status == "escalated" {
        return Err(werr(format!(
            "run {} is escalated to the operator (rework cap reached); \
             approve/promote/preview are blocked",
            run.run_id
        )));
    }
    Ok(())
}

/// Terminal runs (`deployed`/`previewed`) accept no further evidence:
/// the recorded artifact, evidence, and outcome are final.
fn ensure_not_terminal(run: &WorkflowRunRecord) -> Result<(), WorkflowError> {
    if run.status == "deployed" || run.status == "previewed" {
        return Err(werr(format!(
            "evidence refused: run {} is in terminal state '{}'",
            run.run_id, run.status
        )));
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
            return Err(werr(format!(
                "snapshot store corruption for revision {revision}"
            )));
        }
    } else {
        copy_tree(source_dir, &snapshot_dir)?;
    }
    let manifest_json = serde_json::to_string(&entries).map_err(|e| werr(e.to_string()))?;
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
        .ok_or_else(|| werr(format!("run {} has no artifact snapshot yet", run.run_id)))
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
        return Err(werr(format!(
            "test evidence refused in stage '{}' (run status '{}'): test evidence is only accepted in the test stage or rework build stage",
            run.current_stage, run.status
        )));
    }
    let revision = current_revision(&run)?;
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(work_dir)
        .output()?;
    let exit_code = output.status.code().unwrap_or(-1);
    let mut log_bytes = output.stdout.clone();
    log_bytes.extend_from_slice(b"\n--- stderr ---\n");
    log_bytes.extend_from_slice(&output.stderr);
    let log_dir = log_root.join(run_id);
    std::fs::create_dir_all(&log_dir)?;
    let existing = db.list_workflow_evidence(run_id)?.len();
    let log_path = log_dir.join(format!("test-{}.log", existing + 1));
    std::fs::write(&log_path, &log_bytes)?;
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
        return Err(werr(format!(
            "review verdict must be pass|fail, got '{verdict}'"
        )));
    }
    if reviewer.trim().is_empty() || reviewer == run.created_by {
        return Err(werr(format!(
            "independent review required: reviewer '{reviewer}' must differ from builder '{}'",
            run.created_by
        )));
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
                return Err(werr(format!(
                    "review pass refused: latest test evidence for current revision {revision} is {} (evidence {}); a passing test is required before review pass",
                    ev.status, ev.id
                )))
            }
            None => {
                return Err(werr(format!(
                    "review pass refused: no test evidence recorded for current revision {revision}; a passing test is required before review pass"
                )))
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
                return Err(werr(format!(
                    "blocked: latest {kind} evidence for revision {revision} is {} (evidence {})",
                    ev.status, ev.id
                )))
            }
            None => {
                return Err(werr(format!(
                    "blocked: no {kind} evidence recorded for revision {revision}"
                )))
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
        return Err(werr(format!("unknown approval action '{action}'")));
    }
    if approver.trim().is_empty() {
        return Err(werr("approver identity is required"));
    }
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    let revision = current_revision(&run)?;
    if expected_revision != revision {
        return Err(werr(format!(
            "stale approval: artifact revision changed (current {revision}, expected {expected_revision}); prior approval is invalidated"
        )));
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
    let snapshot = run
        .artifact_snapshot
        .clone()
        .ok_or_else(|| werr("run has no artifact snapshot"))?;
    Ok(PathBuf::from(snapshot))
}

fn verify_tree_hash(dir: &Path, expected: &str, what: &str) -> Result<(), WorkflowError> {
    let entries = compute_manifest(dir)?;
    let got = revision_hash(&entries);
    if got != expected {
        return Err(werr(format!(
            "{what} hash mismatch: expected {expected}, got {got}"
        )));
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
        return Err(werr(format!(
            "blocked: no staging_deploy approval for current revision {revision}"
        )));
    }
    let snapshot = snapshot_dir_of(&run)?;
    verify_tree_hash(&snapshot, &revision, "artifact snapshot")?;
    let dest = staging_root.join(run_id);
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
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
        .ok_or_else(|| werr(format!("no staging deployment for run {run_id}")))?;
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
        return Err(werr("private preview is only for service briefs"));
    }
    let revision = current_revision(&run)?;
    gates_pass(db, &run)?;
    if approval_for(db, run_id, "private_preview", &revision)?.is_none() {
        return Err(werr(format!(
            "blocked: no private_preview approval for current revision {revision}"
        )));
    }
    let snapshot = snapshot_dir_of(&run)?;
    verify_tree_hash(&snapshot, &revision, "artifact snapshot")?;
    let dest = preview_root.join(run_id);
    if dest.exists() {
        verify_tree_hash(&dest, &revision, "private preview")?;
    } else {
        std::fs::create_dir_all(preview_root)?;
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
            serde_json::to_string_pretty(&manifest).map_err(|e| werr(e.to_string()))?,
        )?;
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
        return Err(werr(format!(
            "external action must be send|publish|dns, got '{action}'"
        )));
    }
    let run = get_run(db, run_id)?;
    ensure_not_escalated(&run)?;
    let revision = current_revision(&run)?;
    // Use-time gate recheck, same as promote/preview: an approval was
    // granted when the gates passed, but a later failing review (same
    // revision) must block the external action until gates pass again.
    gates_pass(db, &run)?;
    let approval = approval_for(db, run_id, action, &revision)?.ok_or_else(|| {
        werr(format!(
            "separate authorization required: no '{action}' approval for current revision {revision}"
        ))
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
