pub mod errors;
pub mod job;
pub mod local;
pub mod memory;
mod run;
pub mod skill;
pub mod subagent;
pub mod workflow;
pub mod workspace;

use crate::approver::Approver;
use crate::store::Db;
use infinity_agent_core::message::{InputMessage, InputMessageContent};
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_agent_core::traits::InputSender;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use rap_protocol::{ProviderCallId, ToolCallId};
use std::sync::Arc;

pub use local::worker_tools;

/// Deliver `text` back to the calling thread as this tool call's result
/// (shared by the async Ember tools). This is the single conversion
/// point from the typed `ToolDeliveryError` to the upstream trait's
/// boxed-error return, via `?` in each `execute` impl.
pub(crate) async fn send_tool_result(
    context: &ToolContext<ChannelSender>,
    id: &ToolCallId,
    call_id: Option<ProviderCallId>,
    text: String,
) -> Result<(), errors::ToolDeliveryError> {
    let tool_call_id = id.as_str().to_owned();
    let msg = InputMessage {
        content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
            id: tool_call_id.clone(),
            call_id: call_id.map(|c| c.into_inner()),
            content: vec![ToolResultContent::Text(Text { text })],
        })),
        group_id: context.group_id.clone(),
        metadata: None,
        synthetic: None,
        display_as: None,
        subscription: false,
    };
    context
        .message_sender
        .send_to_input_queue(msg, &tool_call_id)
        .await
        .map_err(|source| errors::ToolDeliveryError::SendFailed {
            tool_call_id: tool_call_id.clone(),
            source,
        })?;
    Ok(())
}

pub fn all_tools(
    workspace: &Arc<local::Workspace>,
    approver: &Arc<dyn Approver>,
    db: &Db,
    data_dir: std::path::PathBuf,
    child_max_tool_calls: u64,
    stop_sender: subagent::StopChildSender,
) -> Vec<Box<dyn Tool<ChannelSender>>> {
    let mut tools = local::local_tools(workspace, approver, db, child_max_tool_calls);
    tools.push(Box::new(job::DelayedJobTool {
        db: db.clone(),
        approver: approver.clone(),
        data_dir: data_dir.clone(),
    }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(subagent::StopChildTool {
        db: db.clone(),
        stop_sender,
    }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(memory::RememberTool { db: db.clone() }) as Box<dyn Tool<ChannelSender>>);
    run::register(&mut tools, db, approver, &data_dir);
    let shell = workflow::WorkflowToolShell {
        db: db.clone(),
        approver: approver.clone(),
        data_dir,
        cfg: crate::config::WorkflowConfig::from_env(),
    };
    tools.push(Box::new(skill::LoadSkillTool { db: db.clone() }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(workflow::WorkflowCreateTool {
        shell: shell.clone(),
    }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(workflow::WorkflowStatusTool {
        shell: shell.clone(),
    }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(workflow::WorkflowApproveTool {
        shell: shell.clone(),
    }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(workflow::WorkflowPromoteTool {
        shell: shell.clone(),
    }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(workflow::WorkflowPreviewTool { shell }) as Box<dyn Tool<ChannelSender>>);
    tools
}

pub const TOOL_NAMES: &[&str] = &[
    "read",
    "list",
    "search",
    "write",
    "edit",
    "shell",
    "run_delayed_job",
    "stop_child",
    "remember",
    "load_skill",
    "workflow_create",
    "workflow_status",
    "workflow_approve",
    "workflow_promote",
    "workflow_preview",
    "run_start",
    "run_status",
    "run_command",
];

mod policy;
pub(crate) use policy::workflow_tools;
