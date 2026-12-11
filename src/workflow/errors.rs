//! Typed workflow errors (T00b B4; formerly a String wrapper).
//! Moved verbatim from workflow/mod.rs (split so the module stays
//! under the 800-line budget; public path re-exported unchanged).

use crate::store::SqliteStoreError;
use std::path::PathBuf;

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
