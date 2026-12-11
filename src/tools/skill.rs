//! `load_skill`: explicit per-thread skill activation (P1 slice 6).
//! Root threads only; workers are never offered this tool. Activation
//! records a per-thread row and takes effect from the next resolve —
//! the tool result announces that and deliberately does NOT carry the
//! skill body (the config source injects it, hash-verified, on the
//! resolving thread only). No auto-activation, ever.

use crate::store::Db;
use crate::tools::send_tool_result;
use async_trait::async_trait;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use rap_protocol::{ProviderCallId, ToolCallId};

pub struct LoadSkillTool {
    pub db: Db,
}

#[async_trait]
impl Tool<ChannelSender> for LoadSkillTool {
    fn name(&self) -> &str {
        "load_skill"
    }
    fn description(&self) -> &str {
        "Explicitly activate a discovered skill for this thread only (applies from the next resolve). Use an exact name from the Available skills catalogue in your prompt. Args: name (string, required)."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Exact discovered skill name"}
            },
            "required": ["name"]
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
        let text = load_skill_result(&self.db, &caller, &args);
        send_tool_result(context, &id, call_id, text).await?;
        Ok(())
    }
}

/// Result text for `load_skill`: worker gate, arg parse, catalogue
/// check, activation. Extracted verbatim from `execute` so the
/// tool body is a single send at the boundary.
fn load_skill_result(db: &Db, caller: &str, args: &serde_json::Value) -> String {
    // Fail closed: workers (and store errors) cannot activate.
    match db.is_worker_thread(caller) {
        Ok(false) => {}
        _ => {
            return "Error: worker threads are read-only: load_skill is root-only in P1".into();
        }
    }
    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return "Error: load_skill requires string arg 'name'".into();
    };
    let name = name.trim().to_string();
    match db.skill_by_name(&name) {
        Ok(Some(_)) => {}
        Ok(None) => {
            let available = db
                .list_skills()
                .unwrap_or_default()
                .iter()
                .map(|s| format!("{}: {}", s.name, s.description))
                .collect::<Vec<_>>()
                .join("; ");
            return if available.is_empty() {
                format!("Error: unknown skill '{name}'; no skills are currently discovered")
            } else {
                format!("Error: unknown skill '{name}'. Available skills: {available}")
            };
        }
        Err(e) => return format!("Error: load_skill failed: {e}"),
    }
    match db.activate_skill(caller, &name) {
        Ok(true) => format!(
            "Skill {name} activated for this thread; applies from the next resolve (thread reload)"
        ),
        Ok(false) => format!("Skill {name} is already active for this thread"),
        Err(e) => format!("Error: load_skill failed: {e}"),
    }
}
