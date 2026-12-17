//! Workflow attempts have an isolated Infinity system. Built-ins are
//! configured system-wide, so sharing the interactive system would allow
//! a workflow role to spawn children outside its tool policy.
use super::{
    build_registry, check_budget, interactive::interactive_error, model::select_model, EmberSystem,
    SessionError, TurnStats,
};
use crate::approver::{Approver, WorkflowApprover};
use crate::config::{AppConfig, BudgetConfig};
use crate::provider::{registry::WorkflowModel, ProviderRegistry, ScriptedProvider};
use crate::store::{AgentRoleRecord, Db, SqliteConversationStore, SqliteStateStore};
use crate::tools;
use infinity_agent_core::system::local::{ChannelSender, ThreadHandle};
use infinity_agent_core::system::{
    AgentEvent, AgentSystemBuilder, NoRapHttp, ThreadConfig, ThreadConfigSource,
};
use infinity_agent_core::ThreadId;
use std::{rc::Rc, sync::Arc, time::Duration};

#[cfg(test)]
mod tests;

struct RoleConfig {
    db: Db,
    role: AgentRoleRecord,
    workspace: Arc<tools::local::Workspace>,
    data_dir: std::path::PathBuf,
    budget: BudgetConfig,
}

#[async_trait::async_trait(?Send)]
impl ThreadConfigSource<ChannelSender, NoRapHttp> for RoleConfig {
    async fn resolve(
        &self,
        id: &ThreadId<str>,
    ) -> Result<ThreadConfig<ChannelSender, NoRapHttp>, Box<dyn std::error::Error + Send + Sync>>
    {
        let approver: Arc<dyn Approver> = Arc::new(WorkflowApprover::new(self.db.clone()));
        let (stop, _) = tokio::sync::mpsc::unbounded_channel();
        let candidates = tools::all_tools(
            &self.workspace,
            &approver,
            &self.db,
            self.data_dir.clone(),
            self.budget.child_max_tool_calls,
            stop,
        );
        let allowed = tools::workflow_tools(
            candidates,
            &self.db,
            id.as_str(),
            &self.role,
            &self.workspace,
        );
        Ok(ThreadConfig {
            tools: allowed.into_iter().map(Rc::from).collect(),
            extra_system_prompt: Some(format!(
                "{}\n\nFinish by calling complete_node with port, summary and outputs.",
                self.role.system_prompt
            )),
            rap_notifier: None,
        })
    }
}

pub(crate) struct WorkflowSession {
    system: EmberSystem,
    handle: ThreadHandle,
    budget: BudgetConfig,
}

impl WorkflowSession {
    pub(crate) async fn launch(
        config: &AppConfig,
        db: Db,
        role: AgentRoleRecord,
        model_override: Option<String>,
    ) -> Result<Self, SessionError> {
        let (registry, scripted) = build_registry(config);
        Self::start(config, db, role, model_override, registry, scripted).await
    }

    async fn start(
        config: &AppConfig,
        db: Db,
        role: AgentRoleRecord,
        model_override: Option<String>,
        registry: Arc<ProviderRegistry>,
        scripted: Option<Arc<ScriptedProvider>>,
    ) -> Result<Self, SessionError> {
        let requested =
            model_override.or_else(|| (!role.model.is_empty()).then(|| role.model.clone()));
        let selection = select_model(config, &registry, None, requested, false).await;
        let model = tokio::time::timeout(
            Duration::from_secs(20),
            WorkflowModel::pin(&registry, selection, db.clone(), &role.budgets_json),
        )
        .await
        .map_err(|_| "workflow model catalog timed out")??;
        let system = AgentSystemBuilder::new_local(
            SqliteConversationStore::with_limits(db.clone(), 0, 0),
            SqliteStateStore(db.clone()),
            model,
        )
        .without_builtin_tools()
        .thread_config(RoleConfig {
            db,
            role,
            workspace: Arc::new(tools::local::Workspace::new(config.workspace.clone())),
            data_dir: config.data_dir.clone(),
            budget: config.budget.clone(),
        })
        .start();
        let handle = system.thread_builder().launch().await;
        if let Some(scripted) = scripted {
            scripted.set_root_id(handle.thread_id().as_str());
        }
        Ok(Self {
            system,
            handle,
            budget: config.budget.clone(),
        })
    }

    pub(crate) fn thread_id(&self) -> &str {
        self.handle.thread_id().as_str()
    }

    pub(crate) async fn shutdown(self) {
        self.system.shutdown().await;
    }

    pub(crate) async fn turn(&mut self, brief: &str) -> Result<TurnStats, SessionError> {
        self.handle.send_user_text(brief.to_owned()).await?;
        let mut stats = TurnStats::default();
        let mut pending = 0_usize;
        while let Some(event) = self.handle.recv().await {
            match event {
                // Synchronous tools can call the model again before a single
                // CompletionFinished. Only unmatched calls need another event.
                AgentEvent::CompletionStarted => pending = 0,
                AgentEvent::ToolCall { .. } => pending += 1,
                AgentEvent::ToolResult { .. } => pending = pending.saturating_sub(1),
                AgentEvent::CompletionFinished { usage } => {
                    stats.rounds += 1;
                    if let Some(u) = usage {
                        stats.input_tokens = stats.input_tokens.saturating_add(u.input_tokens);
                        stats.output_tokens = stats.output_tokens.saturating_add(u.output_tokens);
                        stats.total_tokens = stats.total_tokens.saturating_add(u.total_tokens);
                    }
                    check_budget(stats.rounds, stats.total_tokens, &self.budget)?;
                    if pending == 0 {
                        return Ok(stats);
                    }
                }
                AgentEvent::Info { text } if interactive_error(&text).is_some() => {
                    return Err("workflow model failed".into())
                }
                _ => {}
            }
        }
        Err("workflow thread closed".into())
    }
}
