//! P2 model tools: root-only workflow status / approve / promote /
//! preview. Workers never see these tools and the runtime gate fails
//! closed before the approver is consulted. Approve/promote/preview run
//! the domain gates first (test+review evidence for the exact current
//! revision, existing approval where required) and only then ask the
//! bound approver, whose summary carries run + action + revision hash.
//! The model cannot record test/review evidence through any tool.

use crate::approver::Approver;
use crate::config::WorkflowConfig;
use crate::store::Db;
use crate::tools::errors::WorkflowToolError;
use crate::tools::send_tool_result;
use crate::workflow;
use async_trait::async_trait;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use rap_protocol::{ProviderCallId, ToolCallId};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub struct WorkflowToolShell {
    pub db: Db,
    pub approver: Arc<dyn Approver>,
    pub data_dir: PathBuf,
    pub cfg: WorkflowConfig,
}

fn arg_str(args: &serde_json::Value, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

macro_rules! workflow_tool {
    ($name:literal, $struct:ident, $desc:literal) => {
        #[async_trait]
        impl Tool<ChannelSender> for $struct {
            fn name(&self) -> &str {
                $name
            }
            fn description(&self) -> &str {
                $desc
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "run_id": {"type": "string", "description": "Workflow run id"},
                        "kind": {"type": "string", "description": "app|service (create only)"},
                        "title": {"type": "string", "description": "Run title (create only)"},
                        "action": {"type": "string", "description": "staging_deploy|private_preview|send|publish|dns (approve only)"}
                    }
                })
            }
            fn supports_sync(&self) -> bool {
                false
            }
            async fn execute(
                &self,
                args: serde_json::Value,
                id: ToolCallId,
                call_id: Option<ProviderCallId>,
                context: &ToolContext<ChannelSender>,
            ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                let caller = context.group_id.as_str().to_owned();
                match self.shell.db.is_worker_thread(&caller) {
                    Ok(false) => {}
                    _ => {
                        send_tool_result(
                            context,
                            &id,
                            call_id,
                            format!(
                                "Error: worker threads are read-only: {} is not available in worker threads",
                                $name
                            ),
                        )
                        .await?;
                        return Ok(());
                    }
                }
                // Single conversion point: typed tool error -> model text.
                let text = match self.run_tool(&args, &caller, &id, context) {
                    Ok(t) => t,
                    Err(e) => format!("Error: {e}"),
                };
                send_tool_result(context, &id, call_id, text).await?;
                Ok(())
            }
        }
    };
}

pub struct WorkflowCreateTool {
    pub shell: WorkflowToolShell,
}
pub struct WorkflowStatusTool {
    pub shell: WorkflowToolShell,
}
pub struct WorkflowApproveTool {
    pub shell: WorkflowToolShell,
}
pub struct WorkflowPromoteTool {
    pub shell: WorkflowToolShell,
}
pub struct WorkflowPreviewTool {
    pub shell: WorkflowToolShell,
}

impl WorkflowCreateTool {
    fn run_tool(
        &self,
        args: &serde_json::Value,
        caller: &str,
        id: &ToolCallId,
        _context: &ToolContext<ChannelSender>,
    ) -> Result<String, WorkflowToolError> {
        crate::safety::authorize(
            &self.shell.db,
            self.shell.approver.as_ref(),
            "workflow_create",
            &args.to_string(),
            caller,
            id.as_str(),
        )
        .map_err(|_| WorkflowToolError::ApprovalDenied)?;
        let kind = arg_str(args, "kind");
        let title = arg_str(args, "title");
        let run_id = workflow::create_run(&self.shell.db, &kind, &title, caller)?;
        Ok(format!("created workflow run {run_id} kind={kind}"))
    }
}
workflow_tool!(
    "workflow_create",
    WorkflowCreateTool,
    "Create a versioned P2 workflow run. Args: kind (app|service, required), title (string, required)."
);

impl WorkflowStatusTool {
    fn run_tool(
        &self,
        args: &serde_json::Value,
        _caller: &str,
        _id: &ToolCallId,
        _context: &ToolContext<ChannelSender>,
    ) -> Result<String, WorkflowToolError> {
        let run_id = arg_str(args, "run_id");
        workflow::status_summary(&self.shell.db, &run_id).map_err(WorkflowToolError::Workflow)
    }
}
workflow_tool!(
    "workflow_status",
    WorkflowStatusTool,
    "Show a P2 workflow run: stages, evidence, approvals, staging. Args: run_id (required)."
);

impl WorkflowApproveTool {
    fn run_tool(
        &self,
        args: &serde_json::Value,
        caller: &str,
        id: &ToolCallId,
        _context: &ToolContext<ChannelSender>,
    ) -> Result<String, WorkflowToolError> {
        let run_id = arg_str(args, "run_id");
        let action = arg_str(args, "action");
        let run = workflow::get_run(&self.shell.db, &run_id)?;
        let revision = run
            .artifact_revision
            .clone()
            .ok_or(WorkflowToolError::NoRevision)?;
        workflow::gates_pass(&self.shell.db, &run)?;
        let summary = format!("workflow approve run={run_id} action={action} revision={revision}");
        if crate::safety::authorize(
            &self.shell.db,
            self.shell.approver.as_ref(),
            "workflow_approve",
            &summary,
            caller,
            id.as_str(),
        )
        .is_err()
        {
            return Err(WorkflowToolError::ApprovalDenied);
        }
        let approver_id = format!("tool-approval:{caller}");
        let approval_id =
            workflow::approve(&self.shell.db, &run_id, &action, &approver_id, &revision)?;
        Ok(format!(
            "approved action={action} run={run_id} revision={revision} approval={approval_id}"
        ))
    }
}
workflow_tool!(
    "workflow_approve",
    WorkflowApproveTool,
    "Approve one exact workflow action for the current artifact revision (approver-bound). Args: run_id, action (staging_deploy|private_preview|send|publish|dns), all required."
);

impl WorkflowPromoteTool {
    fn run_tool(
        &self,
        args: &serde_json::Value,
        caller: &str,
        id: &ToolCallId,
        _context: &ToolContext<ChannelSender>,
    ) -> Result<String, WorkflowToolError> {
        let run_id = arg_str(args, "run_id");
        let run = workflow::get_run(&self.shell.db, &run_id)?;
        let revision = run
            .artifact_revision
            .clone()
            .ok_or(WorkflowToolError::NoRevision)?;
        workflow::gates_pass(&self.shell.db, &run)?;
        if workflow::current_approval_for(&self.shell.db, &run_id, "staging_deploy", &revision)?
            .is_none()
        {
            return Err(WorkflowToolError::MissingApproval {
                action: "staging_deploy".to_string(),
                revision,
            });
        }
        let summary = format!("workflow promote staging run={run_id} revision={revision}");
        if crate::safety::authorize(
            &self.shell.db,
            self.shell.approver.as_ref(),
            "workflow_promote",
            &summary,
            caller,
            id.as_str(),
        )
        .is_err()
        {
            return Err(WorkflowToolError::PromoteDenied);
        }
        let staging_root = self.shell.data_dir.join("workflow").join("staging");
        let dep = workflow::promote_to_staging(&self.shell.db, &run_id, &staging_root)?;
        Ok(format!(
            "promoted run={run_id} revision={} verified={} path={}",
            dep.revision_hash,
            dep.verified_hash.as_deref().unwrap_or("none"),
            dep.staging_path
        ))
    }
}
workflow_tool!(
    "workflow_promote",
    WorkflowPromoteTool,
    "Promote the approved artifact revision to staging only and verify by hash read-back (approver-bound). Args: run_id (required)."
);

impl WorkflowPreviewTool {
    fn run_tool(
        &self,
        args: &serde_json::Value,
        caller: &str,
        id: &ToolCallId,
        _context: &ToolContext<ChannelSender>,
    ) -> Result<String, WorkflowToolError> {
        let run_id = arg_str(args, "run_id");
        let run = workflow::get_run(&self.shell.db, &run_id)?;
        let revision = run
            .artifact_revision
            .clone()
            .ok_or(WorkflowToolError::NoRevision)?;
        workflow::gates_pass(&self.shell.db, &run)?;
        if workflow::current_approval_for(&self.shell.db, &run_id, "private_preview", &revision)?
            .is_none()
        {
            return Err(WorkflowToolError::MissingApproval {
                action: "private_preview".to_string(),
                revision,
            });
        }
        let summary = format!("workflow private preview run={run_id} revision={revision}");
        if crate::safety::authorize(
            &self.shell.db,
            self.shell.approver.as_ref(),
            "workflow_preview",
            &summary,
            caller,
            id.as_str(),
        )
        .is_err()
        {
            return Err(WorkflowToolError::PreviewDenied);
        }
        let preview_root = self.shell.data_dir.join("workflow").join("previews");
        let dest = workflow::create_private_preview(&self.shell.db, &run_id, &preview_root)?;
        Ok(format!(
            "private preview run={run_id} revision={revision} path={}",
            dest.display()
        ))
    }
}
workflow_tool!(
    "workflow_preview",
    WorkflowPreviewTool,
    "Create the private preview for an approved service brief revision (approver-bound). Args: run_id (required)."
);
