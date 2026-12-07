pub mod job;
pub mod local;
pub mod memory;
pub mod skill;
pub mod subagent;

use crate::agent::EmberSystem;
use crate::approver::Approver;
use crate::store::Db;
use infinity_agent_core::message::{InputMessage, InputMessageContent};
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_agent_core::traits::InputSender;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use rap_protocol::{ProviderCallId, ToolCallId};
use std::sync::{Arc, Mutex};

pub use local::worker_tools;

/// Deliver `text` back to the calling thread as this tool call's result
/// (shared by the async Ember tools).
pub(crate) async fn send_tool_result(
    context: &ToolContext<ChannelSender>,
    id: &ToolCallId,
    call_id: Option<ProviderCallId>,
    text: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
    Ok(())
}

pub fn all_tools(
    workspace: Arc<local::Workspace>,
    approver: Arc<dyn Approver>,
    db: Db,
    data_dir: std::path::PathBuf,
    child_max_tool_calls: u64,
    system_slot: Arc<Mutex<Option<EmberSystem>>>,
) -> Vec<Box<dyn Tool<ChannelSender>>> {
    let mut tools = local::local_tools(
        workspace,
        approver.clone(),
        db.clone(),
        child_max_tool_calls,
    );
    tools.push(Box::new(job::DelayedJobTool {
        db: db.clone(),
        approver,
        data_dir,
    }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(subagent::StopChildTool {
        db: db.clone(),
        system_slot: system_slot.clone(),
    }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(memory::RememberTool { db: db.clone() }) as Box<dyn Tool<ChannelSender>>);
    tools.push(Box::new(skill::LoadSkillTool { db }) as Box<dyn Tool<ChannelSender>>);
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
];
