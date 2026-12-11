//! Typed errors for the tools boundary (T00b B4).
//!
//! Each tool submodule has its own error enum; conversion to
//! model-visible text happens in exactly one place per boundary
//! (the `Tool::execute` result formatting, or `send_tool_result` for
//! delivery failures). `Display` implementations never embed raw
//! io/store/workflow messages that could carry absolute paths
//! outside the workspace, raw SQL, or secrets: underlying errors are
//! reduced to static operation/kind labels, and user-supplied paths
//! are reduced to relative (or basename-only) display forms.
//!
//! The upstream `Tool` trait still requires a boxed trait-object
//! error from `execute`; that boxing happens once, at the trait
//! boundary in each `execute` impl, via `?` conversion from these
//! typed enums. No other tool helper boxes errors across a module
//! boundary.

use crate::store::SqliteStoreError;
use crate::workflow::WorkflowError;
use infinity_agent_core::system::local::ChannelSendError;
use std::path::Path;

/// Failure to deliver a tool result back to the calling thread.
#[derive(Debug, thiserror::Error)]
pub enum ToolDeliveryError {
    #[error("failed to deliver tool result for call {tool_call_id}")]
    SendFailed {
        tool_call_id: String,
        #[source]
        source: ChannelSendError,
    },
}

/// Internal error of the workflow tools (`tools/workflow.rs`
/// `run_tool` helpers). Converted to model text once, in the
/// `workflow_tool!` macro's `execute`.
#[derive(Debug, thiserror::Error)]
pub enum WorkflowToolError {
    #[error("{0}")]
    Workflow(#[from] WorkflowError),
    #[error("{0}")]
    Store(#[from] SqliteStoreError),
    #[error("run has no artifact revision")]
    NoRevision,
    #[error("workflow approval denied by approver")]
    ApprovalDenied,
    #[error("staging promotion denied by approver")]
    PromoteDenied,
    #[error("private preview denied by approver")]
    PreviewDenied,
    #[error("blocked: no {action} approval for current revision {revision}")]
    MissingApproval { action: String, revision: String },
}

/// Errors from spawning the detached job worker (`tools/job.rs`
/// `spawn_job_worker`). The io message is reduced to its kind; the
/// error text is persisted as the job's `error_text` and later shown
/// to the model, so it must not carry paths.
#[derive(Debug, thiserror::Error)]
pub enum JobSpawnError {
    #[error("failed to determine current executable ({kind})")]
    CurrentExe { kind: &'static str },
    #[error("failed to create job log directory ({kind})")]
    CreateLogDir { kind: &'static str },
    #[error("failed to open job log file ({kind})")]
    OpenLog { kind: &'static str },
    #[error("failed to spawn job worker ({kind})")]
    Spawn { kind: &'static str },
}

impl JobSpawnError {
    pub(crate) fn current_exe(e: &std::io::Error) -> Self {
        JobSpawnError::CurrentExe {
            kind: crate::store::errors::io_kind(e),
        }
    }
    pub(crate) fn create_log_dir(e: &std::io::Error) -> Self {
        JobSpawnError::CreateLogDir {
            kind: crate::store::errors::io_kind(e),
        }
    }
    pub(crate) fn open_log(e: &std::io::Error) -> Self {
        JobSpawnError::OpenLog {
            kind: crate::store::errors::io_kind(e),
        }
    }
    pub(crate) fn spawn(e: &std::io::Error) -> Self {
        JobSpawnError::Spawn {
            kind: crate::store::errors::io_kind(e),
        }
    }
}

/// Display-safe form of a user/model-supplied path: relative paths
/// verbatim (including `..` escapes the caller typed), absolute
/// paths reduced to their final component so an outside-workspace
/// absolute path is never echoed back.
pub(crate) fn display_path(path: &str) -> String {
    let p = Path::new(path);
    if p.is_absolute() {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "<absolute path>".to_string())
    } else {
        path.to_string()
    }
}

/// Workspace confinement failures from `Workspace::resolve_inside`
/// (`tools/local.rs`). Carries only the sanitized display path; in
/// particular the absolute workspace root is never included.
#[derive(Debug, thiserror::Error)]
pub enum WorkspacePathError {
    #[error("path '{display_path}' has too many symlinks (possible loop)")]
    TooManySymlinks { display_path: String },
    #[error("path '{display_path}': cannot resolve symlink ({kind})")]
    ResolveSymlink {
        display_path: String,
        kind: &'static str,
    },
    #[error("path '{display_path}' escapes workspace")]
    EscapesWorkspace { display_path: String },
    #[error("cannot open workspace root ({kind})")]
    RootOpen { kind: &'static str },
}

impl WorkspacePathError {
    pub(crate) fn too_many_symlinks(path: &str) -> Self {
        WorkspacePathError::TooManySymlinks {
            display_path: display_path(path),
        }
    }
    pub(crate) fn resolve_symlink(path: &str, e: &std::io::Error) -> Self {
        WorkspacePathError::ResolveSymlink {
            display_path: display_path(path),
            kind: crate::store::errors::io_kind(e),
        }
    }
    pub(crate) fn escapes_workspace(path: &str) -> Self {
        WorkspacePathError::EscapesWorkspace {
            display_path: display_path(path),
        }
    }
    pub(crate) fn root_open(e: &std::io::Error) -> Self {
        WorkspacePathError::RootOpen {
            kind: crate::store::errors::io_kind(e),
        }
    }
}
