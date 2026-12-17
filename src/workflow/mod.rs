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

use crate::store::{now_unix, Db, WorkflowRunRecord};

pub mod canonical;
pub(crate) mod command;
pub mod def;
pub mod errors;
mod evidence;
pub(crate) use evidence::current_approval_for;
pub use evidence::graph;
pub mod actions;
pub mod executors;
pub(crate) mod gate;
pub mod interchange;
pub mod manifest;
pub(crate) mod runner;
pub(crate) mod snapshot;
mod test_log;
pub mod validate;
use errors::io_with;
pub use errors::WorkflowError;
pub use evidence::{
    approval_for, approve, authorize_external_action, create_private_preview, gates_pass,
    promote_to_staging, record_review_evidence, run_test_evidence, snapshot_artifact,
    verify_staging, APPROVE_ACTIONS,
};
pub use manifest::{compute_manifest, revision_hash, sha256_hex, ManifestEntry};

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
    create_run_with_id(db, uuid::Uuid::new_v4(), kind, title, created_by)
}

/// The compatibility CLI reserves the event's run identity before dispatch.
pub fn create_run_with_id(
    db: &Db,
    id: uuid::Uuid,
    kind: &str,
    title: &str,
    created_by: &str,
) -> Result<String, WorkflowError> {
    let template = stage_template(kind)?;
    let run_id = id.to_string();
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
