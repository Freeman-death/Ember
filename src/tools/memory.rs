//! `remember`: store one durable fact in the calling thread's scoped
//! memory (P1 slice 5). Root threads only — workers stay read-only, so
//! `remember` is never in the worker toolset; the runtime check here is
//! defense in depth for a stale/cached tool list. Recall is preamble
//! injection via the config source, not a tool.

use crate::store::Db;
use crate::tools::send_tool_result;
use async_trait::async_trait;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use rap_protocol::{ProviderCallId, ToolCallId};

pub struct RememberTool {
    pub approver: std::sync::Arc<dyn crate::approver::Approver>,
    pub db: Db,
}

#[async_trait]
impl Tool<ChannelSender> for RememberTool {
    fn name(&self) -> &str {
        "remember"
    }
    fn description(&self) -> &str {
        "Store a durable fact in this thread tree's scoped memory (recalled in later prompts for this thread and its inherit-context children). Args: key (string, required), value (string, required)."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "key": {"type": "string", "description": "Short fact name"},
                "value": {"type": "string", "description": "Fact text to recall later"}
            },
            "required": ["key", "value"]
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
        // Fail closed: workers (and store errors) never write memory.
        match self.db.is_worker_thread(&caller) {
            Ok(false) => {}
            _ => {
                send_tool_result(
                    context,
                    &id,
                    call_id,
                    "Error: worker threads are read-only: remember is not available in worker threads".into(),
                )
                .await?;
                return Ok(());
            }
        }
        let key = args
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let value = args
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if key.is_empty() || value.is_empty() {
            send_tool_result(
                context,
                &id,
                call_id,
                "Error: remember requires non-empty string args 'key' and 'value'".into(),
            )
            .await?;
            return Ok(());
        }
        if let Err(denial) = crate::safety::authorize(
            &self.db,
            self.approver.as_ref(),
            "remember",
            &args.to_string(),
            &caller,
            id.as_str(),
        ) {
            send_tool_result(context, &id, call_id, denial.tool_error("remember")).await?;
            return Ok(());
        }
        let root = self
            .db
            .thread_root(&caller)
            .ok()
            .flatten()
            .unwrap_or_else(|| caller.clone());
        match self.db.upsert_memory(&root, &caller, key, value) {
            Ok(_) => send_tool_result(
                context,
                &id,
                call_id,
                format!("remembered {key} in this thread scope; it will be recalled from the next resolve"),
            )
            .await?,
            Err(e) => {
                send_tool_result(context, &id, call_id, format!("Error: remember failed: {e}"))
                    .await?;
            }
        }
        Ok(())
    }
}
