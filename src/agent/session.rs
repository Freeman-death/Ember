use crate::approver::Approver;
use crate::config::AppConfig;
use crate::provider::{DynamicModelSource, ModelSelection, ProviderRegistry, ScriptedProvider};
use crate::store::{now_unix, Db, SqliteConversationStore, SqliteStateStore, SqliteStoreError};
use crate::tools;
use crate::tui::events::{UiEvent, UsageExtra};
use crate::tui::plain_sink::PlainSink;
use crate::tui::UiSink;
use infinity_agent_core::system::local::ThreadHandle;
use infinity_agent_core::system::{AgentEvent, AgentSystemBuilder};
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::Usage;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use super::budget::check_budget;
use super::children::stop_child_on_system;
use super::interactive::{interactive_error, InteractiveControl, InteractiveModelSource};
use super::model::{build_registry, select_model};
use super::prompt::EmberThreadConfigSource;
use super::supervisor::finalize_session_startup;
use super::SystemSlot;

/// Session-layer errors (T00b follow-up; formerly
/// `Box<dyn Error>` across the agent→CLI boundary). `Display`
/// preserves the pre-conversion text exactly: store errors keep
/// their sanitized B4 wording, upstream boxed errors are flattened
/// to their message string once at this boundary, and local
/// refuses/timeouts are carried verbatim.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("{0}")]
    Store(#[from] SqliteStoreError),
    #[error("{message}")]
    Message { message: String },
    #[error("{0}")]
    Upstream(String),
}

impl From<&str> for SessionError {
    fn from(message: &str) -> Self {
        SessionError::Message {
            message: message.to_string(),
        }
    }
}

impl From<String> for SessionError {
    fn from(message: String) -> Self {
        SessionError::Message { message }
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for SessionError {
    fn from(e: Box<dyn std::error::Error + Send + Sync>) -> Self {
        SessionError::Upstream(e.to_string())
    }
}

impl From<infinity_agent_core::system::local::ChannelSendError> for SessionError {
    fn from(e: infinity_agent_core::system::local::ChannelSendError) -> Self {
        SessionError::Upstream(e.to_string())
    }
}

impl From<std::io::Error> for SessionError {
    fn from(e: std::io::Error) -> Self {
        SessionError::Upstream(e.to_string())
    }
}

pub struct Session {
    pub system_slot: SystemSlot,
    /// Send half of the stop-child control channel (T00 Q7): the
    /// receiver is driven by a LocalSet task spawned in
    /// `Session::start` that owns interrupt delivery on the
    /// non-`Send` system. Cloned into per-thread `stop_child` tools.
    pub stop_sender: tools::subagent::StopChildSender,
    pub handle: ThreadHandle,
    pub db: Db,
    pub(crate) profile_id: std::rc::Rc<std::cell::RefCell<String>>,
    pub selection: Arc<Mutex<ModelSelection>>,
    pub registry: Arc<ProviderRegistry>,
    /// Concrete scripted provider when `--fake` registered one (tests read
    /// its recorded requests / root slot through this).
    pub scripted: Option<Arc<ScriptedProvider>>,
    pub config: AppConfig,
    /// Presentation sink for turn events (P4 M1). Defaults to
    /// `PlainSink` (legacy byte-identical rendering); the TUI replaces
    /// it via [`Session::set_ui_sink`] in M2. A field (not a
    /// `drive_turn` parameter) so existing call sites and the
    /// timeout-cancel-safe `drive_until_quiet` retry loop are untouched.
    pub(super) ui_sink: Box<dyn UiSink>,
    pub(super) interactive: InteractiveControl,
    pub(super) supervisor_root: Arc<Mutex<String>>,
    /// Set by the host and consumed at the interactive provider boundary.
    pub(super) interrupt: Arc<AtomicBool>,
    /// Set by `drive_turn` when an interrupt ended the turn, so
    /// `drive_until_quiet` does not wait for/drain children after it.
    interrupted_turn: Arc<AtomicBool>,
}

#[derive(Default, Debug)]
pub struct TurnStats {
    pub text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub rounds: usize,
}

impl TurnStats {
    /// Fold a continuation turn's stats into this accumulator.
    pub fn merge(&mut self, other: &TurnStats) {
        self.text.push_str(&other.text);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.rounds = self.rounds.saturating_add(other.rounds);
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

/// Presentational success guess for a tool result (P4 §2 `ok` field).
/// Upstream `AgentEvent::ToolResult` carries only display segments — no
/// success flag — so this looks for the denial/error wording Ember's own
/// tools produce (e.g. `Error: user denied … tool execution`). It is a
/// heuristic, not a protocol fact: a successful result whose payload
/// merely contains the word "error" would be misread. `PlainSink`
/// ignores it; M2/M3 should replace it if a real status ever surfaces.
fn tool_result_ok(summary: &str) -> bool {
    let lower = summary.to_ascii_lowercase();
    !(lower.contains("denied") || lower.contains("error"))
}

async fn attach_or_launch_root(
    system: &super::EmberSystem,
    db: &Db,
    config: &AppConfig,
) -> Result<ThreadHandle, SessionError> {
    // Attach-or-launch the root: per-thread tools/prompt/model resolve
    // through the config source above on every thread load, so a thread
    // resumed after restart resolves the same (scoped) configuration.
    let settings = config.current_settings();
    if let Some(saved_id) = settings.thread_id {
        if db.is_workflow_thread(&saved_id)? {
            return Err("Workflow threads cannot be resumed as interactive sessions.".into());
        }
        let tid = ThreadId::from(saved_id);
        if let Some(h) = system.thread_handle(&tid).await? {
            return Ok(h);
        }
    }
    let h = system.thread_builder().launch().await;
    let tid = h.thread_id().as_str().to_string();
    config.update_settings(|s| s.thread_id = Some(tid));
    Ok(h)
}

#[derive(Default)]
struct TurnDriveState {
    stats: TurnStats,
    pending_tool_calls: usize,
    pending_tool_names: VecDeque<String>,
    round_started_at: Option<Instant>,
    first_content_at: Option<Instant>,
    defer_finish: bool,
}

fn finish_turn_round(
    state: &mut TurnDriveState,
    usage: Option<Usage>,
    budget: &crate::config::BudgetConfig,
    ui_sink: &mut dyn UiSink,
) -> Result<bool, SessionError> {
    state.stats.rounds += 1;
    if let Some(u) = usage {
        state.stats.input_tokens = state.stats.input_tokens.saturating_add(u.input_tokens);
        state.stats.output_tokens = state.stats.output_tokens.saturating_add(u.output_tokens);
        state.stats.total_tokens = state.stats.total_tokens.saturating_add(u.total_tokens);
    }
    check_budget(state.stats.rounds, state.stats.total_tokens, budget)?;
    // Round metrics for the sink (P4 §4). Emitted after
    // the budget check, matching the legacy order in
    // which a budget failure printed nothing for the
    // round. `PlainSink` renders nothing for this.
    let finished_at = Instant::now();
    let (ttft, stream) = match (state.round_started_at, state.first_content_at) {
        (Some(started_at), Some(first_at)) => (
            first_at.duration_since(started_at),
            finished_at.duration_since(first_at),
        ),
        _ => (Duration::ZERO, Duration::ZERO),
    };
    ui_sink.emit(UiEvent::RoundFinished {
        usage: usage.map(UsageExtra::from),
        ttft,
        stream,
    });
    if state.pending_tool_calls == 0 {
        if !state.defer_finish {
            ui_sink.emit(UiEvent::TurnFinished);
        }
        return Ok(true);
    }
    Ok(false)
}

fn handle_turn_event(
    event: AgentEvent,
    state: &mut TurnDriveState,
    budget: &crate::config::BudgetConfig,
    ui_sink: &mut dyn UiSink,
) -> Result<bool, SessionError> {
    match event {
        AgentEvent::CompletionStarted => {
            // A result echo for any previously pending call is
            // emitted before CompletionStarted, so a new step
            // starts with nothing pending.
            state.pending_tool_calls = 0;
            state.pending_tool_names.clear();
            state.round_started_at = Some(Instant::now());
            state.first_content_at = None;
        }
        AgentEvent::TextChunk { text } => {
            state.first_content_at.get_or_insert_with(Instant::now);
            state.stats.text.push_str(&text);
            ui_sink.emit(UiEvent::TextDelta(text));
        }
        AgentEvent::ToolCall { name, args, .. } => {
            state.first_content_at.get_or_insert_with(Instant::now);
            if name != "close_thread" {
                state.pending_tool_calls += 1;
                state.pending_tool_names.push_back(name.clone());
            }
            let summary = truncate(&args.to_string(), 400);
            ui_sink.emit(UiEvent::ToolCall { name, summary });
        }
        AgentEvent::ToolResult { segments } => {
            state.pending_tool_calls = state.pending_tool_calls.saturating_sub(1);
            let name = state.pending_tool_names.pop_front().unwrap_or_default();
            let summary = truncate(&format!("{segments:?}"), 400);
            let ok = tool_result_ok(&summary);
            ui_sink.emit(UiEvent::ToolResult { name, summary, ok });
        }
        AgentEvent::CompletionFinished { usage } => {
            let finished = finish_turn_round(state, usage, budget, ui_sink);
            state.round_started_at = None;
            return finished;
        }
        AgentEvent::Info { text } => ui_sink.emit(UiEvent::Notice(truncate(&text, 400))),
        AgentEvent::SubscriptionEvent { name, text } => ui_sink.emit(UiEvent::SubscriptionNotice {
            name,
            text: truncate(&text, 400),
        }),
        AgentEvent::UserChoiceRequired { choice } => ui_sink.emit(UiEvent::UserChoiceRequired {
            prompt: choice.prompt,
        }),
        AgentEvent::OAuthRequired { auth_url } => {
            ui_sink.emit(UiEvent::OAuthRequired { url: auth_url });
        }
        AgentEvent::ThinkingChunk { text } => ui_sink.emit(UiEvent::ThinkingDelta(text)),
        AgentEvent::CompactionApplied => ui_sink.emit(UiEvent::CompactionApplied),
        AgentEvent::ThinkingStarted
        | AgentEvent::ThinkingEnded
        | AgentEvent::UserInput { .. }
        | AgentEvent::UserChoiceDismissed { .. } => {}
    }
    Ok(false)
}

fn refresh_startup_skills(db: &Db, config: &AppConfig) {
    // Refresh the frontmatter-only registry before the first thread resolves.
    let roots = crate::skills::skill_roots(&config.workspace, &config.user_skills_dir);
    let _ = db.refresh_skill_registry(&crate::skills::discover_skills(&roots));
}

impl Session {
    pub async fn start(
        config: AppConfig,
        approver: Arc<dyn Approver>,
        cli_provider: Option<String>,
        cli_model: Option<String>,
    ) -> Result<Session, SessionError> {
        Self::start_session(config, approver, cli_provider, cli_model, false).await
    }

    pub async fn start_for_tui(
        config: AppConfig,
        approver: Arc<dyn Approver>,
        cli_provider: Option<String>,
        cli_model: Option<String>,
    ) -> Result<Session, SessionError> {
        Self::start_session(config, approver, cli_provider, cli_model, true).await
    }

    // The !Send/!Sync system slot stays on its local runtime thread.
    #[allow(clippy::arc_with_non_send_sync)]
    #[allow(clippy::await_holding_lock)]
    async fn start_session(
        config: AppConfig,
        approver: Arc<dyn Approver>,
        cli_provider: Option<String>,
        cli_model: Option<String>,
        interactive_startup: bool,
    ) -> Result<Session, SessionError> {
        let db = Db::open(&config.db_path)?;
        let profile_id = std::rc::Rc::new(std::cell::RefCell::new(db.selected_agent_profile_id()?));
        refresh_startup_skills(&db, &config);
        let (registry, scripted) = build_registry(&config);
        let main = db
            .active_agent_role("main")?
            .ok_or("main role unavailable")?;
        let role_model = (cli_model.is_none() && !main.model.is_empty()).then_some(main.model);
        let selection = Arc::new(Mutex::new(
            select_model(
                &config,
                &registry,
                cli_provider,
                cli_model.or_else(|| role_model.clone()),
                !interactive_startup,
            )
            .await,
        ));
        let interactive = InteractiveControl::default();
        let model_source = InteractiveModelSource {
            source: DynamicModelSource {
                role_model,
                registry: registry.clone(),
                selection: selection.clone(),
                db: db.clone(),
            },
            control: interactive.clone(),
        };
        let workspace = Arc::new(tools::local::Workspace::new(config.workspace.clone()));
        // The system slot is shared with the budget supervisor and
        // this Session (and the stop-child control task below). It is
        // filled right after `start()` and root attach-or-launch
        // below. Per-thread `stop_child` tools never see the slot:
        // they hold only the send half of this control channel
        // (T00 Q7), whose receiver runs in a LocalSet task.
        let system_slot: SystemSlot = Arc::new(Mutex::new(None));
        let (stop_tx, stop_rx) =
            tokio::sync::mpsc::unbounded_channel::<tools::subagent::StopChildRequest>();
        let thread_config_source = EmberThreadConfigSource {
            db: db.clone(),
            profile_id: profile_id.clone(),
            workspace,
            approver,
            child_max_tool_calls: config.budget.child_max_tool_calls,
            data_dir: config.data_dir.clone(),
            stop_sender: stop_tx.clone(),
        };
        let system = AgentSystemBuilder::new_local(
            SqliteConversationStore::with_limits(
                db.clone(),
                config.budget.max_subagent_depth,
                config.budget.max_concurrent_subagents,
            ),
            SqliteStateStore(db.clone()),
            model_source,
        )
        .thread_config(thread_config_source)
        .start();

        let handle = attach_or_launch_root(&system, &db, &config).await?;
        let root_id = handle.thread_id().as_str().to_string();
        // Interactive turns also need the typed failure: a failed history
        // sync emits Info but never the CompletionFinished they wait for.
        db.observe_root_history(&root_id);
        if let Ok(mut guard) = system_slot.lock() {
            *guard = Some(system);
        }
        if config.fake_model {
            if let Some(scripted) = scripted.as_ref() {
                scripted.set_root_id(&root_id);
            }
        }
        let supervisor_root = Arc::new(Mutex::new(root_id));
        finalize_session_startup(&system_slot, &db, &config, supervisor_root.clone(), stop_rx)
            .await;
        Ok(Session {
            system_slot,
            stop_sender: stop_tx,
            handle,
            db,
            profile_id,
            selection,
            registry,
            scripted,
            config,
            ui_sink: Box::new(PlainSink::stdout_stderr()),
            interactive,
            supervisor_root,
            interrupt: Arc::new(AtomicBool::new(false)),
            interrupted_turn: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether no thread driver is currently live (upstream
    /// `LaunchingSystem::is_idle`). Uses `try_lock`: while the supervisor
    /// holds the slot across a stop, the system is by definition not
    /// quiet, and blocking here could deadlock the current-thread
    /// executor.
    fn system_is_idle(&self) -> bool {
        match self.system_slot.try_lock() {
            Ok(guard) => guard.as_ref().map(|s| s.is_idle()).unwrap_or(true),
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Poisoned(_)) => false,
        }
    }

    fn open_children_of_root(&self) -> Vec<String> {
        self.db
            .open_children_of_root(&self.thread_id())
            .unwrap_or_default()
    }

    /// Stop a child thread of this session's root thread via the shared
    /// stop path. Returns `Ok(true)` if this call stopped the child,
    /// `Ok(false)` if it was already closed.
    #[allow(clippy::await_holding_lock)]
    pub async fn stop_child(&self, target_id: &str, reason: &str) -> Result<bool, SessionError> {
        let parent_id = self.thread_id();
        // `try_lock` with async retry instead of `lock()`: the supervisor
        // briefly holds the slot across awaits, and a blocking lock on
        // the current-thread executor would starve it. The guard is
        // held across `stop_child_on_system` because the slot is the
        // sole owner of the system.
        let guard = loop {
            match self.system_slot.try_lock() {
                Ok(g) => break g,
                Err(TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(TryLockError::Poisoned(_)) => return Err("system slot mutex poisoned".into()),
            }
        };
        let Some(system) = guard.as_ref() else {
            return Err("agent system is not running".into());
        };
        stop_child_on_system(system, &self.db, &parent_id, target_id, reason).await
    }

    /// Re-run skill discovery and refresh the registry (slice 6).
    /// Returns the number of registered skills.
    pub fn refresh_skill_registry(&self) -> Result<usize, SessionError> {
        let roots =
            crate::skills::skill_roots(&self.config.workspace, &self.config.user_skills_dir);
        let found = crate::skills::discover_skills(&roots);
        Ok(self.db.refresh_skill_registry(&found)?)
    }

    /// Explicitly activate a discovered skill for this session's root
    /// thread (slice 6; the CLI `/skill` path). Returns true when a new
    /// activation was recorded. Errors on unknown names.
    pub fn activate_skill_for_current_thread(&self, name: &str) -> Result<bool, SessionError> {
        let name = name.trim();
        if self.db.skill_by_name(name)?.is_none() {
            let available = self
                .db
                .list_skills()?
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!("unknown skill '{name}' (available: {available})").into());
        }
        Ok(self.db.activate_skill(&self.thread_id(), name)?)
    }

    /// Slice-5 scoped deletion (tombstone): purge a thread in this
    /// session's tree — its messages/memory rows go, its `threads` row
    /// stays closed+deleted so the parent's spawn resolution still
    /// works. Only threads whose root is this session's root (or this
    /// thread itself) may be purged.
    pub fn purge_thread_scope(&self, thread_id: &str) -> Result<bool, SessionError> {
        let root = self.thread_id();
        match self.db.thread_root(thread_id)? {
            Some(r) if r == root => Ok(self.db.purge_thread_scope(thread_id)?),
            Some(r) => Err(format!(
                "purge refused: thread {thread_id} belongs to root {r}, not {root}"
            )
            .into()),
            None => Err(format!("purge refused: unknown thread {thread_id}").into()),
        }
    }

    pub fn thread_id(&self) -> String {
        self.handle.thread_id().as_str().to_string()
    }

    /// Replace the presentation sink (P4: `PlainSink` by default; the
    /// M2 ratatui TUI installs its own sink here).
    pub fn set_ui_sink(&mut self, sink: Box<dyn UiSink>) {
        self.ui_sink = sink;
    }

    /// Ask `drive_turn` to end the current turn at the next event
    /// boundary (P4 §5 interrupt semantics): partial assistant text is
    /// kept, in-flight tools are not killed, granted approvals stand.
    pub fn request_interrupt(&self) {
        self.interrupt.store(true, Ordering::SeqCst);
    }

    /// Shared interrupt flag handle (TUI host sets it from the UI
    /// thread while the turn task owns `&mut Session`).
    pub fn interrupt_handle(&self) -> Arc<AtomicBool> {
        self.interrupt.clone()
    }

    /// Drive one user turn to completion, emitting `UiEvent`s to the
    /// session sink (default `PlainSink`, byte-identical to the legacy
    /// inline printing; thinking chunks flow to the sink and are
    /// discarded there).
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
    pub async fn drive_turn(&mut self) -> Result<TurnStats, SessionError> {
        let interactive = self
            .interactive
            .active_for(self.handle.thread_id().as_str())
            .is_some();
        let mut state = TurnDriveState {
            defer_finish: interactive,
            ..Default::default()
        };
        let mut failure = None;
        let thread_id = self.thread_id();
        let deadline_secs = self.config.budget.turn_timeout_secs;
        let started = now_unix();
        self.interrupted_turn.store(false, Ordering::SeqCst);
        loop {
            if !interactive && self.interrupt.swap(false, Ordering::SeqCst) {
                // §5 interrupt: stop between events, keep partial text
                // (already in stats/transcript and persisted per-round
                // upstream). In-flight tools are not killed; approvals
                // already granted stand. Remaining upstream events stay
                // queued for the next drive.
                self.interrupted_turn.store(true, Ordering::SeqCst);
                self.ui_sink.emit(UiEvent::Notice(
                    "· turn interrupted — partial text kept".into(),
                ));
                self.ui_sink.emit(UiEvent::TurnFinished);
                break;
            }
            if !interactive && now_unix() - started > deadline_secs {
                return Err(format!("turn timed out after {deadline_secs}s").into());
            }
            let event = tokio::select! {
                biased;
                error = self.db.history_failure(&thread_id) => return Err(error.into()),
                event = self.handle.recv() => event.ok_or("agent system closed the thread event stream")?,
            };
            if interactive {
                match &event {
                    AgentEvent::Info { text } => {
                        if let Some(message) = interactive_error(text) {
                            // Resolve errors happen before a round starts and
                            // have no CompletionFinished. Stream failures must
                            // cross Infinity's history commit barrier first.
                            if state.round_started_at.is_none() {
                                return Err(message.into());
                            }
                            failure = Some(message);
                            continue;
                        }
                    }
                    AgentEvent::CompletionFinished { .. } => {
                        if let Some(message) = failure.take() {
                            return Err(message.into());
                        }
                    }
                    _ => {}
                }
            }
            if handle_turn_event(
                event,
                &mut state,
                &self.config.budget,
                self.ui_sink.as_mut(),
            )? {
                break;
            }
        }
        self.db.check_root_history(&thread_id)?;
        Ok(state.stats)
    }

    /// Drive the root turn, then drain late child reports: while open
    /// children of the root exist (DB poll every 100ms, bounded by
    /// `child_timeout_secs`), wait for them to finish, then drive
    /// continuation turn(s) for their reports.
    ///
    /// A child can finish *inside* the parent's turn (spawned and closed
    /// before this function's first post-turn check), in which case the
    /// open-children poll would see nothing even though the child's
    /// report is queued for the parent. Closing the child is not the
    /// observable end state — the report reaching the parent's persisted
    /// history is. Each child first observed by this call is therefore
    /// drained by one continuation turn after it closes, so the report is
    /// consumed before returning (T00b A2; regression:
    /// `spawn_worker_closed_before_parent_turn_end_still_delivers_report`).
    ///
    /// Continuation attempts use a short timeout around `drive_turn`.
    /// That is safe here because `ThreadHandle::recv` is
    /// timeout-cancel-safe: upstream `handle.rs:100-102`
    /// (`infinity-agent-core-0.2.0/src/system/local/handle.rs`) is a
    /// bare `self.events.recv().await` on a tokio mpsc
    /// `UnboundedReceiver` (`handle.rs:82`), and dropping the recv
    /// future before it resolves does not consume an event — the
    /// next recv still returns it. Upstream's own tests rely on this
    /// (`handle.rs:291`: `tokio::time::timeout(..., handle.recv())`
    /// in a loop). If a continuation attempt times out while a
    /// driver is still live (system not idle) or children are still
    /// open, we retry the attempt instead of giving up; only a
    /// timeout with an idle system and no open children means
    /// "quiet". A mid-step abort loses only `drive_turn`'s local
    /// pending-tool counter (reset on the next attempt, whose
    /// `CompletionStarted` handling re-syncs it) — no channel event
    /// is lost. Stats merge across continuations.
    pub async fn drive_until_quiet(&mut self) -> Result<TurnStats, SessionError> {
        // All child IDs (open + closed) before the first drive. A child
        // spawned during the drive can close *and* complete its report
        // round before the parent's turn ends, leaving that round's events
        // buffered on the parent handle when `drive_turn` returns at the
        // ack round. Neither the open-children poll nor `system_is_idle`
        // observes buffered events, so a child first seen by this call is
        // owed exactly one drain turn even when nothing looks live (T00b
        // A2; regression:
        // `spawn_worker_closed_before_parent_turn_end_still_delivers_report`).
        let mut seen: HashSet<String> = self.all_child_ids();
        let mut merged = self.drive_turn().await?;
        if self.interrupted_turn.load(Ordering::SeqCst) {
            return Ok(merged);
        }
        let wait_bound = Duration::from_secs(self.config.budget.child_timeout_secs.max(0) as u64);
        let deadline = Instant::now() + wait_bound;
        'outer: loop {
            // Wait for every open child to close.
            while !self.open_children_of_root().is_empty() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let children_now = self.all_child_ids();
            let fresh: Vec<String> = children_now.difference(&seen).cloned().collect();
            if self.system_is_idle() && self.open_children_of_root().is_empty() {
                if fresh.is_empty() {
                    break;
                }
                // Drain the report round(s) of children first observed by
                // this call. When the round is still buffered this returns
                // immediately; a genuine timeout means nothing is queued.
                match tokio::time::timeout(Duration::from_secs(2), self.drive_turn()).await {
                    Ok(Ok(stats)) => {
                        merged.merge(&stats);
                        seen.extend(fresh);
                        continue;
                    }
                    Ok(Err(e)) => return Err(e),
                    Err(_) => break 'outer,
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            match tokio::time::timeout(Duration::from_secs(2), self.drive_turn()).await {
                Ok(Ok(stats)) => {
                    merged.merge(&stats);
                    seen.extend(children_now);
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    if self.system_is_idle() && self.open_children_of_root().is_empty() {
                        break 'outer;
                    }
                    if Instant::now() >= deadline {
                        break 'outer;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        Ok(merged)
    }

    /// Every child of this session's root, open or closed (tombstoned
    /// children excluded by the store query). Used to detect children
    /// spawned during one `drive_until_quiet` call.
    fn all_child_ids(&self) -> HashSet<String> {
        let mut ids: Vec<String> = self.open_children_of_root();
        if let Ok(closed) = self.db.closed_children_of_root(&self.thread_id()) {
            ids.extend(closed.into_iter().map(|(child, _)| child));
        }
        ids.into_iter().collect()
    }

    pub async fn send_and_drive(&mut self, text: &str) -> Result<TurnStats, SessionError> {
        self.db
            .check_root_history(self.handle.thread_id().as_str())?;
        self.handle.send_user_text(text.to_string()).await?;
        self.drive_until_quiet().await
    }

    /// Reconcile durable jobs for this thread: wait for running workers,
    /// deliver finished results (stable dedup id per job), and drive the
    /// continuation turn(s). Returns stats if a continuation ran.
    pub async fn resume_pending_jobs(&mut self) -> Result<Option<TurnStats>, SessionError> {
        let thread_id = self.thread_id();
        let mut delivered_any = false;
        let mut polls = 0;
        let mut uncertain = None;
        loop {
            let pending = self.db.pending_jobs_for_thread(&thread_id)?;
            if pending.is_empty() {
                return Ok(delivered_any.then(TurnStats::default));
            }
            let mut any_done = false;
            for job in &pending {
                if job.status == "done" || job.status == "failed" {
                    let msg = Db::job_result_message(job);
                    self.handle.send(msg, &job.tool_call_id).await?;
                    // Mark after send; crash redelivery uses the same call
                    // ID so the runtime deduplicates against history.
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
                let stats = self.drive_until_quiet().await?;
                if self.db.pending_jobs_for_thread(&thread_id)?.is_empty() {
                    return Ok(Some(stats));
                }
                continue;
            }
            // Re-read after one poll: a worker can commit and exit between
            // the ledger read and the probe. Never infer a result or replay.
            let missing = pending
                .iter()
                .find(|job| !job.worker_pid.is_some_and(tools::job::pid_alive))
                .map(|job| job.tool_call_id.clone());
            if missing.is_some() && missing == uncertain {
                return Err("pending job outcome uncertain; reconcile before retrying".into());
            }
            uncertain = missing;
            if polls > 3700 {
                return Err("timed out waiting for pending job workers".into());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            polls += 1;
            if polls % 40 == 0 {
                eprintln!("[resume] waiting for {} pending job(s)…", pending.len());
            }
        }
    }

    pub async fn shutdown(self) {
        // Take the system out of the slot (the supervisor sees `None`
        // and exits). `try_lock` retry: a blocking `lock()` here could
        // starve a supervisor tick holding the slot across an await.
        let mut system = None;
        loop {
            match self.system_slot.try_lock() {
                Ok(mut guard) => {
                    system = guard.take();
                    break;
                }
                Err(TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(TryLockError::Poisoned(_)) => break,
            }
        }
        if let Some(system) = system {
            system.shutdown().await;
        }
    }
}
