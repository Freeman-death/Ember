use crate::approver::Approver;
use crate::store::SqliteConversationStore;
use crate::tools;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::traits::ConversationStore as _;
use infinity_agent_core::ThreadId;
use std::sync::Arc;

use super::prompt::{assemble_prompt, is_worker_thread};
use super::Session;

/// Serialized schema bytes for one resolved tool (name + description +
/// parameters JSON) — the `/context` tool-definitions measurement.
fn tools_schema_bytes<M: infinity_agent_core::traits::InputSender>(
    tool: &dyn infinity_agent_core::tools::Tool<M>,
) -> usize {
    serde_json::json!({
        "name": tool.name(),
        "description": tool.description(),
        "parameters": tool.parameters(),
    })
    .to_string()
    .len()
}

impl Session {
    /// Measured `/context` breakdown (P4 §3) from the actual
    /// resolve-time sections: prompt sections via [`assemble_prompt`]
    /// (the same strings `resolve` injects), tool definitions from the
    /// tool objects this thread resolves to (name/description/
    /// parameters JSON — the schemas upstream serializes; upstream
    /// built-ins appended by the runtime are not constructed here and
    /// are therefore not counted), and history from
    /// `load_history_with_ancestors` (the history actually injected,
    /// compaction summary included), serialized per message.
    pub async fn context_breakdown(&self) -> crate::tui::app::ContextSnapshot {
        use crate::tui::app::{ContextSegment, ContextSnapshot};
        let thread_id = self.thread_id();
        let tid = ThreadId::from(thread_id.clone());
        let is_worker = is_worker_thread(&self.db, &thread_id);
        let (_prompt, sections) = assemble_prompt(&self.db, &thread_id, is_worker);
        // Tool schemas do not depend on the approver/workspace, so a
        // deny placeholder measures the same bytes `resolve` returns.
        let placeholder: Arc<dyn Approver> = Arc::new(crate::approver::FixedApprover(
            crate::approver::Decision::Deny,
        ));
        let workspace = Arc::new(tools::local::Workspace::new(self.config.workspace.clone()));
        let tool_bytes: usize = if is_worker {
            tools::worker_tools(
                workspace,
                placeholder,
                self.db.clone(),
                self.config.budget.child_max_tool_calls,
            )
            .iter()
            .map(|tool| tools_schema_bytes::<ChannelSender>(tool.as_ref()))
            .sum()
        } else {
            tools::all_tools(
                workspace,
                placeholder,
                self.db.clone(),
                self.config.data_dir.clone(),
                self.config.budget.child_max_tool_calls,
                self.stop_sender.clone(),
            )
            .iter()
            .map(|tool| tools_schema_bytes::<ChannelSender>(tool.as_ref()))
            .sum()
        };
        let store = SqliteConversationStore::new(self.db.clone());
        let (history, _compacted_up_to, _prefix) = store
            .load_history_with_ancestors(&tid)
            .await
            .unwrap_or_default();
        let msg_bytes = |m: &infinity_agent_core::message::InfinityMessage| {
            serde_json::to_string(m)
                .map(|s| s.len())
                .unwrap_or_else(|_| format!("{m:?}").len())
        };
        let history_bytes: usize = history.iter().map(&msg_bytes).sum();
        let total_bytes: usize = store
            .load_history_up_to(&tid, None, None)
            .await
            .unwrap_or_default()
            .iter()
            .map(&msg_bytes)
            .sum();
        let compacted_away = total_bytes.saturating_sub(history_bytes);
        ContextSnapshot {
            segments: vec![
                ContextSegment {
                    label: "System prompt".into(),
                    bytes: sections.system,
                },
                ContextSegment {
                    label: format!("Scoped memory ({} rows)", sections.memory_rows),
                    bytes: sections.memory,
                },
                ContextSegment {
                    label: "Activated skills".into(),
                    bytes: sections.activated_skills,
                },
                ContextSegment {
                    label: "Skill catalogue".into(),
                    bytes: sections.catalogue,
                },
                ContextSegment {
                    label: "Tool definitions".into(),
                    bytes: tool_bytes,
                },
                ContextSegment {
                    label: format!("Conversation history ({} msgs)", history.len()),
                    bytes: history_bytes,
                },
            ],
            compacted_away_bytes: compacted_away,
        }
    }
}
