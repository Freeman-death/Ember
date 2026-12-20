use crate::approver::Approver;
use crate::store::SqliteConversationStore;
use crate::tools;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::traits::ConversationStore as _;
use infinity_agent_core::ThreadId;
use std::sync::Arc;

use super::prompt::{assemble_profile_prompt, is_worker_thread};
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

fn measure_tool_schema_bytes(session: &Session, is_worker: bool) -> usize {
    // Tool schemas do not depend on the approver/workspace, so a
    // deny placeholder measures the same bytes `resolve` returns.
    let placeholder: Arc<dyn Approver> = Arc::new(crate::approver::FixedApprover(
        crate::approver::Decision::Deny,
    ));
    let workspace = Arc::new(tools::local::Workspace::new(
        session.config.workspace.clone(),
    ));
    if is_worker {
        tools::worker_tools(
            &workspace,
            &placeholder,
            &session.db,
            session.config.budget.child_max_tool_calls,
        )
        .iter()
        .map(|tool| tools_schema_bytes::<ChannelSender>(tool.as_ref()))
        .sum()
    } else {
        tools::all_tools(
            &workspace,
            &placeholder,
            &session.db,
            session.config.data_dir.clone(),
            session.config.budget.child_max_tool_calls,
            session.stop_sender.clone(),
        )
        .iter()
        .map(|tool| tools_schema_bytes::<ChannelSender>(tool.as_ref()))
        .sum()
    }
}

async fn measure_history_bytes(session: &Session, tid: &ThreadId<String>) -> (usize, usize, usize) {
    let store = SqliteConversationStore::new(session.db.clone());
    let (history, _compacted_up_to, _prefix) = store
        .load_history_with_ancestors(tid)
        .await
        .unwrap_or_default();
    let msg_bytes = |m: &infinity_agent_core::message::InfinityMessage| {
        serde_json::to_string(m)
            .map(|s| s.len())
            .unwrap_or_else(|_| format!("{m:?}").len())
    };
    let history_bytes: usize = history.iter().map(&msg_bytes).sum();
    let total_bytes: usize = store
        .load_history_up_to(tid, None, None)
        .await
        .unwrap_or_default()
        .iter()
        .map(&msg_bytes)
        .sum();
    let compacted_away = total_bytes.saturating_sub(history_bytes);
    (history.len(), history_bytes, compacted_away)
}

impl Session {
    fn prompt_sections_from_snapshot(
        sources: &crate::store::SnapshotDbSources,
    ) -> Result<super::prompt::PromptSectionBytes, crate::store::SqliteStoreError> {
        let mut sections = super::prompt::PromptSectionBytes::default();
        let mut prompt_bytes = if sources.worker_thread {
            format!(
                "{}\n\n{}",
                sources.agent_profile.system_prompt, sources.agent_profile.worker_preamble
            )
            .len()
        } else {
            sources.agent_profile.system_prompt.len()
        };
        sections.system = prompt_bytes;
        if !sources.worker_thread && !sources.skills.is_empty() {
            let start = prompt_bytes;
            prompt_bytes += "\n\nAvailable skills (activate explicitly with load_skill; bodies are not included until activated):".len();
            for skill in &sources.skills {
                prompt_bytes += format!("\n- {}: {}", skill.name, skill.description).len();
            }
            sections.catalogue = prompt_bytes - start;
        }
        let start = prompt_bytes;
        let mut available_skill_bytes = sources.activated_skill_budget;
        for record in &sources.activations {
            let (verified, bytes_read) = crate::skills::verified_skill_body_bounded(
                std::path::Path::new(&record.path),
                &record.body_hash,
                available_skill_bytes,
            )
            .map_err(|_| crate::store::SqliteStoreError::ResponseTooLarge)?;
            available_skill_bytes = available_skill_bytes
                .checked_sub(bytes_read)
                .ok_or(crate::store::SqliteStoreError::ResponseTooLarge)?;
            if let Some((name, body)) = verified {
                sections.activated_names.push(name.clone());
                prompt_bytes += format!(
                    "\n\n<activated_skill name=\"{name}\">\n{}\n</activated_skill>",
                    body.trim()
                )
                .len();
            }
        }
        sections.activated_skills = prompt_bytes - start;
        if !sources.memory.is_empty() {
            let start = prompt_bytes;
            sections.memory_rows = sources.memory.len();
            prompt_bytes += "\n\n[scoped memory]".len();
            for row in &sources.memory {
                prompt_bytes += format!("\n- {}: {}", row.key, row.value).len();
            }
            sections.memory = prompt_bytes - start;
        }
        Ok(sections)
    }

    pub(crate) fn context_breakdown_from_sources(
        &self,
        sources: &crate::store::SnapshotDbSources,
    ) -> Result<crate::tui::app::ContextSnapshot, crate::store::SqliteStoreError> {
        use crate::tui::app::{ContextSegment, ContextSnapshot};
        let sections = Self::prompt_sections_from_snapshot(sources)?;
        let tool_bytes = measure_tool_schema_bytes(self, sources.worker_thread);
        Ok(ContextSnapshot {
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
                    label: format!("Conversation history ({} msgs)", sources.history_messages),
                    bytes: sources.history_bytes,
                },
            ],
            compacted_away_bytes: sources.compacted_away_bytes,
        })
    }

    /// Measured `/context` breakdown (P4 §3) from the actual
    /// resolve-time sections: prompt sections via [`assemble_profile_prompt`]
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
        let sections = match assemble_profile_prompt(
            &self.db,
            &self.profile_id.borrow(),
            &thread_id,
            is_worker,
        ) {
            Ok((_, sections)) => sections,
            Err(_) => {
                return ContextSnapshot {
                    segments: vec![ContextSegment {
                        label: "System prompt unavailable".into(),
                        bytes: 0,
                    }],
                    compacted_away_bytes: 0,
                };
            }
        };
        let tool_bytes = measure_tool_schema_bytes(self, is_worker);
        let (history_len, history_bytes, compacted_away) = measure_history_bytes(self, &tid).await;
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
                    label: format!("Conversation history ({history_len} msgs)"),
                    bytes: history_bytes,
                },
            ],
            compacted_away_bytes: compacted_away,
        }
    }
}
