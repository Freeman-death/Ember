//! Agent session wiring: Infinity system construction, thread
//! attach-or-launch (resume), turn driving, pending-job reconciliation on
//! startup, and the `/model` selection flow.

use crate::approver::Approver;
use crate::config::AppConfig;
use crate::picker::{pick, PickerItem};
use crate::provider::openrouter::OpenRouterProvider;
use crate::provider::{
    DynamicModelSource, ModelSelection, ProviderRegistry, ScriptedProvider, FAKE_PROVIDER_ID,
    OPENROUTER_PROVIDER_ID, SCRIPTED_MODEL_ID,
};
use crate::store::{now_unix, Db, SqliteConversationStore, SqliteStateStore};
use crate::tools;
use infinity_agent_core::system::local::{LaunchingSystem, ThreadHandle};
use infinity_agent_core::system::{AgentEvent, AgentSystemBuilder, NoRapHttp};
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::Usage;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const SYSTEM_PROMPT: &str = "\
You are Ember, a local-first coding agent running in the user's project workspace. \
Be direct and precise. Use the available tools to inspect and modify code instead of guessing \
about file contents. Read-only tools (read, list, search) are safe to use freely. \
Write, edit, and shell tools may be declined by the user; if a tool result says execution was \
denied, do not retry the same action — explain and ask how to proceed. \
The run_delayed_job tool starts work in a separate worker process and yields until its result \
arrives; use it only for genuinely delayed/asynchronous work the user asked to background. \
Paths are confined to the workspace root. Report completed work with the exact files/commands \
involved, and say plainly when something is unverified.";

pub type EmberSystem = LaunchingSystem<SqliteConversationStore, SqliteStateStore, NoRapHttp>;

pub struct Session {
    pub system: EmberSystem,
    pub handle: ThreadHandle,
    pub db: Db,
    pub selection: Arc<Mutex<ModelSelection>>,
    pub registry: Arc<ProviderRegistry>,
    pub config: AppConfig,
}

#[derive(Default, Debug)]
pub struct TurnStats {
    pub text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub rounds: usize,
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

pub fn build_registry(config: &AppConfig) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new();
    let api_key = crate::config::resolve_openrouter_key();
    registry.register(
        OPENROUTER_PROVIDER_ID,
        "OpenRouter",
        Arc::new(OpenRouterProvider::new(api_key)),
    );
    if config.fake_model {
        registry.register(
            FAKE_PROVIDER_ID,
            "Scripted (offline test model)",
            Arc::new(ScriptedProvider::default()),
        );
    }
    Arc::new(registry)
}

pub async fn initial_selection(
    config: &AppConfig,
    registry: &ProviderRegistry,
    cli_provider: Option<String>,
    cli_model: Option<String>,
) -> ModelSelection {
    let settings = config.current_settings();
    let has_cli_provider = cli_provider.is_some();
    let mut provider_id = cli_provider
        .clone()
        .or_else(|| settings.provider_id.clone())
        .unwrap_or_else(|| {
            if config.fake_model {
                FAKE_PROVIDER_ID.to_string()
            } else {
                OPENROUTER_PROVIDER_ID.to_string()
            }
        });
    if config.fake_model && !has_cli_provider && settings.provider_id.is_none() {
        provider_id = FAKE_PROVIDER_ID.to_string();
    }
    let mut model_id = cli_model
        .or_else(|| settings.model_id.clone())
        .or_else(|| std::env::var("EMBER_MODEL").ok().filter(|v| !v.is_empty()));
    if model_id.is_none() && provider_id == FAKE_PROVIDER_ID {
        model_id = Some(SCRIPTED_MODEL_ID.to_string());
    }
    if model_id.is_none() {
        if let Some(provider) = registry.get(&provider_id) {
            if let Ok(Ok(models)) =
                tokio::time::timeout(Duration::from_secs(20), provider.list_models()).await
            {
                model_id = models.first().map(|m| m.model_id.clone());
            }
        }
    }
    ModelSelection {
        provider_id,
        model_id,
    }
}

impl Session {
    pub async fn start(
        config: AppConfig,
        approver: Arc<dyn Approver>,
        cli_provider: Option<String>,
        cli_model: Option<String>,
    ) -> Result<Session, Box<dyn std::error::Error + Send + Sync>> {
        let db = Db::open(&config.db_path)?;
        let registry = build_registry(&config);
        let selection = Arc::new(Mutex::new(
            initial_selection(&config, &registry, cli_provider, cli_model).await,
        ));
        let model_source = DynamicModelSource {
            registry: registry.clone(),
            selection: selection.clone(),
        };
        let workspace = Arc::new(tools::local::Workspace::new(config.workspace.clone()));
        let system = AgentSystemBuilder::new_local(
            SqliteConversationStore(db.clone()),
            SqliteStateStore(db.clone()),
            model_source,
        )
        .tools(tools::all_tools(
            workspace,
            approver,
            db.clone(),
            config.data_dir.clone(),
        ))
        .extra_system_prompt(SYSTEM_PROMPT)
        .start();

        // Attach-or-launch: system-level tools/prompt/model were registered
        // above (not per-thread), so a thread resumed after restart resolves
        // the same configuration.
        let settings = config.current_settings();
        let mut handle: Option<ThreadHandle> = None;
        if let Some(saved_id) = settings.thread_id.clone() {
            let tid = ThreadId::from(saved_id);
            handle = system.thread_handle(&tid).await?;
        }
        let handle = match handle {
            Some(h) => h,
            None => {
                let h = system.thread_builder().launch().await;
                let tid = h.thread_id().as_str().to_string();
                config.update_settings(|s| s.thread_id = Some(tid));
                h
            }
        };
        Ok(Session {
            system,
            handle,
            db,
            selection,
            registry,
            config,
        })
    }

    pub fn thread_id(&self) -> String {
        self.handle.thread_id().as_str().to_string()
    }

    pub fn current_selection(&self) -> ModelSelection {
        self.selection
            .lock()
            .map(|g| g.clone())
            .unwrap_or(ModelSelection {
                provider_id: OPENROUTER_PROVIDER_ID.into(),
                model_id: None,
            })
    }

    /// Drive one user turn to completion, printing streamed text to stdout.
    ///
    /// Turn-end semantics (verified against upstream infinity-agent-core
    /// 0.2.0): `CompletionFinished` is emitted once per *step*, not per
    /// completion round. Synchronous tools loop back inside the same step
    /// (`ToolCall → ToolResult → continuation → CompletionFinished`), while
    /// asynchronous tools yield (`ToolCall → CompletionFinished` … later
    /// `ToolResult → … → CompletionFinished`). A turn therefore ends at a
    /// `CompletionFinished` with no *pending* tool call, tracked as a
    /// counter: `ToolCall` increments, `ToolResult` (or a fresh
    /// `CompletionStarted`) clears it. This mirrors upstream's own TUI
    /// client. Note `close_thread` never produces a result, so it is not
    /// counted as pending.
    pub async fn drive_turn(
        &mut self,
    ) -> Result<TurnStats, Box<dyn std::error::Error + Send + Sync>> {
        use std::io::Write;
        let mut stats = TurnStats::default();
        let mut pending_tool_calls: usize = 0;
        let deadline_secs = std::env::var("EMBER_TURN_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(900);
        let started = now_unix();
        loop {
            if now_unix() - started > deadline_secs {
                return Err(format!("turn timed out after {deadline_secs}s").into());
            }
            let event = match self.handle.recv().await {
                Some(e) => e,
                None => return Err("agent system closed the thread event stream".into()),
            };
            match event {
                AgentEvent::CompletionStarted => {
                    // A result echo for any previously pending call is
                    // emitted before CompletionStarted, so a new step
                    // starts with nothing pending.
                    pending_tool_calls = 0;
                }
                AgentEvent::TextChunk { text } => {
                    stats.text.push_str(&text);
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                }
                AgentEvent::ToolCall { name, args, .. } => {
                    if name != "close_thread" {
                        pending_tool_calls += 1;
                    }
                    eprintln!("\n[tool] {} {}", name, truncate(&args.to_string(), 400));
                }
                AgentEvent::ToolResult { segments } => {
                    pending_tool_calls = pending_tool_calls.saturating_sub(1);
                    eprintln!(
                        "\n[tool result] {}",
                        truncate(&format!("{segments:?}"), 400)
                    );
                }
                AgentEvent::CompletionFinished { usage } => {
                    stats.rounds += 1;
                    if let Some(u) = usage {
                        stats.input_tokens = stats.input_tokens.saturating_add(u.input_tokens);
                        stats.output_tokens = stats.output_tokens.saturating_add(u.output_tokens);
                        stats.total_tokens = stats.total_tokens.saturating_add(u.total_tokens);
                    }
                    if pending_tool_calls == 0 {
                        println!();
                        break;
                    }
                    // Async tool still in flight: this step yielded at the
                    // tool call. Keep pulling events; the tool result echo
                    // starts the next step.
                }
                AgentEvent::Info { text } => {
                    eprintln!("[info] {}", truncate(&text, 400));
                }
                AgentEvent::SubscriptionEvent { name, text } => {
                    eprintln!("[event:{name}] {}", truncate(&text, 400));
                }
                AgentEvent::UserChoiceRequired { choice } => {
                    eprintln!(
                        "[user choice needed] {} (v1 CLI cannot answer RAP choices yet)",
                        choice.prompt
                    );
                }
                AgentEvent::OAuthRequired { auth_url } => {
                    eprintln!("[oauth required] {auth_url}");
                }
                AgentEvent::ThinkingStarted | AgentEvent::ThinkingEnded => {}
                AgentEvent::ThinkingChunk { .. } => {}
                AgentEvent::UserInput { .. } => {}
                AgentEvent::CompactionApplied => {
                    eprintln!("[history compacted]");
                }
                AgentEvent::UserChoiceDismissed { .. } => {}
            }
        }
        Ok(stats)
    }

    pub async fn send_and_drive(
        &mut self,
        text: &str,
    ) -> Result<TurnStats, Box<dyn std::error::Error + Send + Sync>> {
        self.handle.send_user_text(text.to_string()).await?;
        self.drive_turn().await
    }

    /// Reconcile durable jobs for this thread: wait for running workers,
    /// deliver finished results (stable dedup id per job), and drive the
    /// continuation turn(s). Returns stats if a continuation ran.
    pub async fn resume_pending_jobs(
        &mut self,
    ) -> Result<Option<TurnStats>, Box<dyn std::error::Error + Send + Sync>> {
        let thread_id = self.thread_id();
        let mut delivered_any = false;
        let mut waited_secs: i64 = 0;
        loop {
            let pending = self.db.pending_jobs_for_thread(&thread_id)?;
            if pending.is_empty() {
                break;
            }
            let mut any_done = false;
            for job in &pending {
                if job.status == "done" || job.status == "failed" {
                    let msg = Db::job_result_message(job);
                    let dedup = job.tool_call_id.clone();
                    self.handle.send(msg, &dedup).await?;
                    // Mark only after a successful send; a crash in between
                    // redelivers with the same dedup id and the runtime
                    // deduplicates against history.
                    self.db.mark_job_delivered(&thread_id, &job.tool_call_id)?;
                    eprintln!(
                        "[resumed] delivered result for job {} ({})",
                        job.tool_call_id, job.label
                    );
                    any_done = true;
                    delivered_any = true;
                }
            }
            if any_done {
                // Drive continuation(s) for what we just delivered; more
                // jobs may still be running, loop afterwards.
                let stats = self.drive_turn().await?;
                let _ = stats;
                if self.db.pending_jobs_for_thread(&thread_id)?.is_empty() {
                    return Ok(Some(stats));
                }
                continue;
            }
            if waited_secs > 3700 {
                return Err("timed out waiting for pending job workers".into());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            waited_secs += 1;
            if waited_secs % 40 == 0 {
                eprintln!("[resume] waiting for {} pending job(s)…", pending.len());
            }
        }
        Ok(if delivered_any {
            Some(TurnStats::default())
        } else {
            None
        })
    }

    /// `/model` flow: provider picker, then model picker. Persists the
    /// selection; the next completion round uses it.
    pub async fn pick_model_interactive(&self) -> bool {
        let current = self.current_selection();
        let provider_items: Vec<PickerItem> = self
            .registry
            .infos()
            .iter()
            .map(|p| PickerItem {
                title: p.display_name.clone(),
                subtitle: format!("({})", p.id),
            })
            .collect();
        let provider_initial = self
            .registry
            .infos()
            .iter()
            .position(|p| p.id == current.provider_id)
            .unwrap_or(0);
        let Some(provider_idx) = pick("Select a provider:", &provider_items, provider_initial)
        else {
            eprintln!("Model selection cancelled.");
            return false;
        };
        let provider_id = self.registry.infos()[provider_idx].id.clone();
        let Some(provider) = self.registry.get(&provider_id) else {
            return false;
        };
        let models = match provider.list_models().await {
            Ok(m) => m,
            Err(e) => {
                eprintln!("Could not list models for {provider_id}: {e}");
                return false;
            }
        };
        if models.is_empty() {
            eprintln!("Provider {provider_id} returned no models.");
            return false;
        }
        let model_items: Vec<PickerItem> = models
            .iter()
            .map(|m| PickerItem {
                title: m.model_id.clone(),
                subtitle: format!("— {} · {} ctx", m.display_name, m.context_window),
            })
            .collect();
        let model_initial = models
            .iter()
            .position(|m| Some(m.model_id.as_str()) == current.model_id.as_deref())
            .unwrap_or(0);
        let Some(model_idx) = pick("Select a model:", &model_items, model_initial) else {
            eprintln!("Model selection cancelled.");
            return false;
        };
        let model_id = models[model_idx].model_id.clone();
        {
            let mut guard = match self.selection.lock() {
                Ok(g) => g,
                Err(_) => return false,
            };
            guard.provider_id = provider_id.clone();
            guard.model_id = Some(model_id.clone());
        }
        let provider_for_settings = provider_id.clone();
        let model_for_settings = model_id.clone();
        self.config.update_settings(|s| {
            s.provider_id = Some(provider_for_settings);
            s.model_id = Some(model_for_settings);
        });
        eprintln!("Model set to {provider_id}/{model_id} (applies from the next round).");
        true
    }

    pub async fn shutdown(self) {
        self.system.shutdown().await;
    }
}

/// Recorded usage accumulator gets the `Usage` import used even if fields
/// change shape during development.
#[allow(dead_code)]
fn _usage_marker(u: Usage) -> Usage {
    u
}
