pub mod job;
pub mod local;

use crate::approver::Approver;
use crate::store::Db;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::Tool;
use std::sync::Arc;

pub fn all_tools(
    workspace: Arc<local::Workspace>,
    approver: Arc<dyn Approver>,
    db: Db,
    data_dir: std::path::PathBuf,
) -> Vec<Box<dyn Tool<ChannelSender>>> {
    let mut tools = local::local_tools(workspace, approver.clone());
    tools.push(Box::new(job::DelayedJobTool {
        db,
        approver,
        data_dir,
    }) as Box<dyn Tool<ChannelSender>>);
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
];
