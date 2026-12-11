//! Agent session wiring: Infinity system construction, thread
//! attach-or-launch (resume), turn driving, pending-job reconciliation on
//! startup, and the `/model` selection flow.

use crate::approver::Approver;
use crate::config::{AppConfig, BudgetConfig};
use crate::picker::{pick, PickerItem};
use crate::provider::openrouter::OpenRouterProvider;
use crate::provider::{
    DynamicModelSource, ModelSelection, ProviderRegistry, ScriptedProvider, FAKE_PROVIDER_ID,
    OPENROUTER_PROVIDER_ID, SCRIPTED_MODEL_ID,
};
use crate::store::{now_unix, Db, SqliteConversationStore, SqliteStateStore};
use crate::tools;
use crate::tui::events::{UiEvent, UsageExtra};
use crate::tui::plain_sink::PlainSink;
use crate::tui::UiSink;
use infinity_agent_core::message::{
    InputMessage, InputMessageContent, SyntheticKind, TaggedSyntheticKind,
};
use infinity_agent_core::system::local::{ChannelSender, LaunchingSystem, ThreadHandle};
use infinity_agent_core::system::{
    AgentEvent, AgentSystemBuilder, NoRapHttp, ThreadConfig, ThreadConfigSource,
};
use infinity_agent_core::traits::ConversationStore as _;
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use infinity_provider_protocol::Usage;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

pub const SYSTEM_PROMPT: &str = "\
You are Ember, a local-first coding agent running in the user's project workspace. \
Be direct and precise. Use the available tools to inspect and modify code instead of guessing \
about file contents. Read-only tools (read, list, search) are safe to use freely. \
Write, edit, and shell tools may be declined by the user; if a tool result says execution was \
denied, do not retry the same action — explain and ask how to proceed. \
The run_delayed_job tool starts work in a separate worker process and yields until its result \
arrives; use it only for genuinely delayed/asynchronous work the user asked to background. \
Paths are confined to the workspace root. Report completed work with the exact files/commands \
involved, and say plainly when something is unverified. \
For independent tasks, spawn a worker thread with the spawn_thread tool using \
fresh_context true and self-contained instructions (the worker does not see this \
conversation, so spell out every path and goal). Workers are read-only: they can \
inspect the workspace with read/list/search and report back with report_to_parent \
or close_thread, but they cannot modify files or run commands. Use stop_child only \
when a worker is stuck or over budget; otherwise let it finish and report. \
Use remember {key, value} to store a durable scoped-memory fact for this thread tree. \
Skills are explicit-only: the prompt may list discovered skills by name/description, \
but a skill body is active only after you call load_skill with the exact name; \
never assume a skill is active unless you activated it for this thread. \
P2 workflows: use workflow_create/workflow_status to track versioned \
app/service runs. Approval and staging promotion are bound to the exact \
artifact revision (workflow_approve, then workflow_promote for staging or \
workflow_preview for a service private preview); failed test/review \
evidence blocks them, and send/publish/dns each need separate approval. \
You cannot record test or review evidence with a tool — tests run via the \
CLI test command and review must come from a distinct reviewer.";

pub type EmberSystem = LaunchingSystem<SqliteConversationStore, SqliteStateStore, NoRapHttp>;

/// Shared slot holding the running system. `LaunchingSystem` is not
/// `Clone` (it owns the router task handle), so the one system instance
/// lives here after `Session::start` builds it: the budget supervisor,
/// the stop-child control task, and `Session` itself all borrow it
/// from this slot (the `stop_child` *tool* only sends on a channel —
/// T00 Q7). `None` only before start completes and after
/// `Session::shutdown` takes the system out to wind it down.
pub type SystemSlot = Arc<Mutex<Option<EmberSystem>>>;

pub const WORKER_PREAMBLE: &str = "\
You are a worker thread spawned by a parent Ember thread. You are read-only: \
use read/list/search to inspect the workspace, but do not modify files, run \
commands, or spawn further threads. Finish by reporting your findings to your \
parent with close_thread (report_to_parent: ...) or report_to_parent.";

pub struct Session {
    pub system_slot: SystemSlot,
    /// Send half of the stop-child control channel (T00 Q7): the
    /// receiver is driven by a LocalSet task spawned in
    /// `Session::start` that owns interrupt delivery on the
    /// non-`Send` system. Cloned into per-thread `stop_child` tools.
    pub stop_sender: tools::subagent::StopChildSender,
    pub handle: ThreadHandle,
    pub db: Db,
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
    ui_sink: Box<dyn UiSink>,
    /// TUI ctrl+c interrupt (P4 M3, §5): set by the host loop, checked
    /// between events in `drive_turn`. Takes effect only between
    /// events — in-flight tools are not killed and approvals already
    /// granted stand; partial assistant text is kept.
    interrupt: Arc<AtomicBool>,
    /// Set by `drive_turn` when an interrupt ended the turn, so
    /// `drive_until_quiet` does not wait for/drain children after it.
    interrupted_turn: Arc<AtomicBool>,
}

/// Per-thread tools/prompt resolution (upstream `ThreadConfigSource`):
/// root and unknown threads get the full Ember toolset plus
/// `SYSTEM_PROMPT`; threads with a parent in the store get the read-only
/// worker toolset plus a worker preamble. Scope is derived from the
/// persisted `threads` table (`Db::thread_parent`), so it survives
/// restart and re-resolves on every thread load. Built-in tools
/// (`spawn_thread`, `report_to_parent`, `close_thread`, ...) are appended
/// upstream on top of whatever this returns.
pub struct EmberThreadConfigSource {
    pub db: Db,
    pub workspace: Arc<tools::local::Workspace>,
    pub approver: Arc<dyn Approver>,
    pub child_max_tool_calls: u64,
    pub data_dir: PathBuf,
    pub stop_sender: tools::subagent::StopChildSender,
}

/// Byte lengths of the resolve-time prompt sections (P4 §3 `/context`:
/// measured from the actual assembled strings, never re-derived).
#[derive(Clone, Debug, Default)]
pub struct PromptSectionBytes {
    pub system: usize,
    pub catalogue: usize,
    pub activated_skills: usize,
    pub activated_names: Vec<String>,
    pub memory: usize,
    pub memory_rows: usize,
}

/// Fail closed: only a thread row that provably has no parent is a
/// root. A lookup error, or a thread with no row yet (e.g. a
/// harness-spawned compaction child), resolves as a read-only worker —
/// never as a full-toolset root.
pub fn is_worker_thread(db: &Db, thread_id: &str) -> bool {
    match db.thread_parent(thread_id) {
        Ok(Some(_)) => true,
        Ok(None) => !db.thread_exists_row(thread_id).unwrap_or(false),
        Err(_) => true,
    }
}

/// Assemble the resolve-time system prompt (the exact string
/// `EmberThreadConfigSource::resolve` injects), returning it with the
/// byte length of each appended section. Single source of truth for
/// both injection and `/context` measurement.
pub fn assemble_prompt(db: &Db, thread_id: &str, is_worker: bool) -> (String, PromptSectionBytes) {
    let mut sections = PromptSectionBytes::default();
    let mut prompt = if is_worker {
        format!("{SYSTEM_PROMPT}\n\n{WORKER_PREAMBLE}")
    } else {
        SYSTEM_PROMPT.to_string()
    };
    sections.system = prompt.len();
    // Root catalogue: names/descriptions only, never bodies (slice 6).
    if !is_worker {
        if let Ok(skills) = db.list_skills() {
            if !skills.is_empty() {
                let start = prompt.len();
                prompt.push_str(
                    "\n\nAvailable skills (activate explicitly with load_skill; bodies are not included until activated):",
                );
                for s in &skills {
                    prompt.push_str(&format!("\n- {}: {}", s.name, s.description));
                }
                sections.catalogue = prompt.len() - start;
            }
        }
    }
    // Activated skill bodies for THIS thread only, hash-verified at
    // resolve time (slice 6; applies from the next resolve after
    // activation, per the upstream per-Thread config cache).
    if let Ok(activated) = db.activated_skills(thread_id) {
        let start = prompt.len();
        for rec in &activated {
            if let Some((name, body)) =
                crate::skills::verified_skill_body(std::path::Path::new(&rec.path), &rec.body_hash)
            {
                sections.activated_names.push(name.clone());
                prompt.push_str(&format!(
                    "\n\n<activated_skill name=\"{name}\">\n{}\n</activated_skill>",
                    body.trim()
                ));
            }
        }
        sections.activated_skills = prompt.len() - start;
    }
    // Scoped memory recall (slice 5): fresh threads see only their
    // own scope; inherit threads see ancestors up to the spawn
    // cutoff; tombstoned threads recall nothing.
    if let Ok(rows) = db.recall_memory(thread_id) {
        if !rows.is_empty() {
            let start = prompt.len();
            sections.memory_rows = rows.len();
            prompt.push_str("\n\n[scoped memory]");
            for row in &rows {
                prompt.push_str(&format!("\n- {}: {}", row.key, row.value));
            }
            sections.memory = prompt.len() - start;
        }
    }
    (prompt, sections)
}

#[async_trait::async_trait(?Send)]
impl ThreadConfigSource<ChannelSender, NoRapHttp> for EmberThreadConfigSource {
    async fn resolve(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<ThreadConfig<ChannelSender, NoRapHttp>, Box<dyn std::error::Error + Send + Sync>>
    {
        let is_worker = is_worker_thread(&self.db, thread_id.as_str());
        let (prompt, _sections) = assemble_prompt(&self.db, thread_id.as_str(), is_worker);
        if is_worker {
            let tools = tools::worker_tools(
                self.workspace.clone(),
                self.approver.clone(),
                self.db.clone(),
                self.child_max_tool_calls,
            );
            Ok(ThreadConfig {
                tools: tools.into_iter().map(Rc::from).collect(),
                extra_system_prompt: Some(prompt),
                rap_notifier: None,
            })
        } else {
            let tools = tools::all_tools(
                self.workspace.clone(),
                self.approver.clone(),
                self.db.clone(),
                self.data_dir.clone(),
                self.child_max_tool_calls,
                self.stop_sender.clone(),
            );
            Ok(ThreadConfig {
                tools: tools.into_iter().map(Rc::from).collect(),
                extra_system_prompt: Some(prompt),
                rap_notifier: None,
            })
        }
    }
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
    pub fn merge(&mut self, other: TurnStats) {
        self.text.push_str(&other.text);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.rounds = self.rounds.saturating_add(other.rounds);
    }
}

/// Pure supervisor budget check for one child. Returns the stop reason
/// (naming the exceeded field, its limit, and the observed value) when
/// any cap is exceeded, else `None`. A limit of `0` disables that cap.
/// At-limit is OK; strictly over is an exceedance (same convention as
/// `check_budget` for the root turn).
pub fn child_budget_exceeded(
    rounds: u64,
    total_tokens: u64,
    tool_calls: u64,
    elapsed_secs: i64,
    budget: &BudgetConfig,
) -> Option<String> {
    if budget.child_max_rounds > 0 && rounds > budget.child_max_rounds {
        return Some(format!(
            "budget exceeded: child_max_rounds limit {} exceeded (rounds={})",
            budget.child_max_rounds, rounds
        ));
    }
    if budget.child_max_total_tokens > 0 && total_tokens > budget.child_max_total_tokens {
        return Some(format!(
            "budget exceeded: child_max_total_tokens limit {} exceeded (total_tokens={})",
            budget.child_max_total_tokens, total_tokens
        ));
    }
    if budget.child_max_tool_calls > 0 && tool_calls > budget.child_max_tool_calls {
        return Some(format!(
            "budget exceeded: child_max_tool_calls limit {} exceeded (tool_calls={})",
            budget.child_max_tool_calls, tool_calls
        ));
    }
    if budget.child_timeout_secs > 0 && elapsed_secs > budget.child_timeout_secs {
        return Some(format!(
            "budget exceeded: child_timeout_secs limit {} exceeded (elapsed_secs={})",
            budget.child_timeout_secs, elapsed_secs
        ));
    }
    None
}

/// One shared stop path (supervisor budget stops, the `stop_child` model
/// tool, and the REPL `/stop` command all funnel through here).
///
/// Order is deliberate: verify parenthood from the store, best-effort
/// interrupt the child so any in-flight completion flushes, then flip
/// `closed` 0->1 via `close_thread_if_open` — whoever wins that flip owns
/// the synthesized parent report, so a genuine child `close_thread`
/// report can never be duplicated by a stop. Returns `Ok(false)` when
/// the child was already closed (no report synthesized), `Ok(true)`
/// when this call stopped it. In-flight tool side effects are NOT
/// killed (upstream tools receive no cancellation token).
pub async fn stop_child_on_system(
    system: &EmberSystem,
    db: &Db,
    parent_id: &str,
    target_id: &str,
    reason: &str,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    match db.thread_parent(target_id)? {
        Some(actual) if actual == parent_id => {}
        Some(actual) => {
            return Err(format!(
                "stop_child: thread {target_id} has parent {actual}, not {parent_id}"
            )
            .into())
        }
        None => return Err(format!("stop_child: thread {target_id} has no parent").into()),
    }
    let target_tid = ThreadId::from(target_id.to_string());
    // Interrupt first (best effort): plain user text cancels the child's
    // in-flight completion and flushes partial output upstream.
    if let Ok(Some(handle)) = system.thread_handle(&target_tid).await {
        let _ = handle
            .send_user_text("interrupt: stop requested by parent".to_string())
            .await;
    }
    let flipped = db.close_thread_if_open(target_id)?;
    if !flipped {
        return Ok(false);
    }
    let _ = db.record_stop(target_id, reason);
    let text = format!(
        "Child thread with ID {target_id} was stopped by Ember ({reason}). \
         Partial work may exist; in-flight tool side effects were not killed."
    );
    deliver_thread_report(
        system,
        db,
        parent_id,
        target_id,
        &text,
        &format!("stop-{target_id}"),
    )
    .await?;
    Ok(true)
}

/// Deliver a synthesized child report to the parent the way upstream
/// `close_thread` does for normal children (tagged ThreadReport
/// carrying the spawn call id), via `handle.send` with a stable dedup
/// id so a retry after a crash deduplicates in the parent's history
/// instead of duplicating. Falls back to an untagged tool result when
/// the spawn call id is unavailable.
async fn deliver_thread_report(
    system: &EmberSystem,
    db: &Db,
    parent_id: &str,
    target_id: &str,
    text: &str,
    dedup_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let target_tid = ThreadId::from(target_id.to_string());
    let spawn_tool_call_id = SqliteConversationStore::new(db.clone())
        .get_thread_parent_info(&target_tid)
        .await
        .ok()
        .flatten()
        .map(|(_, call_id)| call_id);
    let synthetic = spawn_tool_call_id.map(|tool_call_id| {
        SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
            tool_call_id,
            child_thread_id: target_tid.clone(),
        })
    });
    let msg = InputMessage {
        content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
            id: String::new(),
            call_id: None,
            content: vec![ToolResultContent::Text(Text {
                text: text.to_string(),
            })],
        })),
        group_id: ThreadId::from(parent_id.to_string()),
        metadata: None,
        synthetic,
        display_as: None,
        subscription: false,
    };
    let parent_tid = ThreadId::from(parent_id.to_string());
    if let Ok(Some(parent_handle)) = system.thread_handle(&parent_tid).await {
        parent_handle.send(msg, dedup_id).await?;
    }
    Ok(())
}

/// Startup reconciliation for children left open by a previous process
/// (P1 T6). A restart reattaches only the root; open children keep
/// their persisted rows/scopes but their in-memory queued inputs are
/// gone, so nothing would ever drive them to close or report. For each
/// open child of the root (spawn order, so a parent receives its
/// child's report before the parent itself is reconciled) run the
/// shared hard-stop path with a restart reason — flip-once close plus
/// the synthesized parent report, exactly like a budget stop. Then, for
/// each already-closed child whose report never reached its parent's
/// history (crash between the upstream close flip and the parent
/// processing the in-memory report), synthesize an honest lost-report
/// with a stable dedup id. Repeated restarts stay exactly-once:
/// open children are closed by the flip, closed children are skipped
/// because the delivered report is now in the parent's history.
///
/// The second pass iterates the closed set snapshotted *before* the
/// first pass stopped anything (P1 review @7d7434b): report delivery
/// is enqueue-only, so a child stopped in pass 1 is `closed=1` but
/// its report is not yet in the parent's persisted history when pass
/// 2 re-checks — re-querying would deterministically synthesize a
/// second, bogus lost-report for it. Children stopped in pass 1 are
/// therefore excluded from pass 2 in the same startup (if pass 1's
/// delivery failed, pass 2 of the *next* startup picks them up).
pub async fn reconcile_children_on_startup(
    system: &EmberSystem,
    db: &Db,
    root_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Snapshot already-closed children BEFORE pass 1 flips open ones.
    let closed_before = db.closed_children_of_root(root_id)?;
    let open = db.open_children_of_root(root_id)?;
    for child_id in &open {
        let parent_id = db
            .thread_parent(child_id)?
            .unwrap_or_else(|| root_id.to_string());
        let reason = "restart: child thread was still open when the session restarted; \
                      stopped instead of resuming orphaned work";
        if let Err(e) = stop_child_on_system(system, db, &parent_id, child_id, reason).await {
            eprintln!("[restart] failed to reconcile open child {child_id}: {e}");
        } else {
            eprintln!("[restart] reconciled open child {child_id} (stopped, parent notified)");
        }
    }
    for (child_id, parent_id) in &closed_before {
        if db.parent_report_delivered(parent_id, child_id)? {
            continue;
        }
        let text = format!(
            "Child thread with ID {child_id} has shut down. Report from child thread: \
             (report lost when the previous session ended before it was delivered; \
             the child's result is unavailable)"
        );
        if let Err(e) = deliver_thread_report(
            system,
            db,
            parent_id,
            child_id,
            &text,
            &format!("restart-report-{child_id}"),
        )
        .await
        {
            eprintln!("[restart] failed to redeliver report for child {child_id}: {e}");
        } else {
            eprintln!("[restart] redelivered lost report for child {child_id}");
        }
    }
    Ok(())
}

struct ChildTrack {
    handle: ThreadHandle,
    rounds: u64,
    total_tokens: u64,
    spawned_at: i64,
}

/// Budget supervisor: runs for the process lifetime (spawned as a local
/// task at the end of `Session::start`; exits when the system slot is
/// emptied by `shutdown`). Every 50ms it attaches to each open child of
/// the root, drains available events as a fallback counter, reads the
/// authoritative rounds/tokens/tool-call counters from the DB scope each
/// tick (CountingProvider increments rounds/tokens at invoke time; the
/// tool gate increments tool calls), and stops any child over its budget
/// via [`stop_child_on_system`]. Persisted counters survive restart, so a
/// resumed child continues against the same budget. The replay snapshot
/// at attach is deliberately not counted.
// The slot guard is held across awaits in attach/stop below on purpose:
// the slot is the sole owner of the !Clone system, and all access is
// serialized on the local runtime thread.
#[allow(clippy::await_holding_lock)]
async fn supervisor_loop(system_slot: SystemSlot, db: Db, root_id: String, budget: BudgetConfig) {
    let mut trackers: HashMap<String, ChildTrack> = HashMap::new();
    // Tick by wall clock + yield, NOT by tokio sleep: a child whose rounds
    // return instantly (scripted provider, or a fast local model) can keep
    // the current-thread runtime from ever parking, and tokio's timer only
    // advances on park — a sleep-based supervisor would starve exactly when
    // it is needed most. `yield_now` keeps this task cycling with the child
    // drivers; the 50ms gate below uses `Instant`, immune to timer starvation.
    let mut next_tick = Instant::now();
    loop {
        tokio::task::yield_now().await;
        let now = Instant::now();
        if now < next_tick {
            continue;
        }
        next_tick = now + Duration::from_millis(50);
        // Exit once shutdown has taken the system out of the slot.
        match system_slot.try_lock() {
            Ok(guard) => {
                if guard.is_none() {
                    return;
                }
            }
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Poisoned(_)) => return,
        }
        let open = match db.open_children_of_root(&root_id) {
            Ok(ids) => ids,
            Err(_) => continue,
        };
        trackers.retain(|id, _| open.contains(id));
        for child_id in &open {
            let scope = db.thread_scope(child_id).ok().flatten();
            let spawned_at = scope
                .as_ref()
                .map(|s| s.spawned_at)
                .filter(|t| *t > 0)
                .unwrap_or_else(|| {
                    trackers
                        .get(child_id)
                        .map(|t| t.spawned_at)
                        .unwrap_or_else(now_unix)
                });
            let tool_calls = scope.as_ref().map(|s| s.tool_calls).unwrap_or(0);
            let db_rounds = scope.as_ref().map(|s| s.rounds).unwrap_or(0);
            let db_tokens = scope.as_ref().map(|s| s.total_tokens).unwrap_or(0);
            let parent_id = scope
                .as_ref()
                .and_then(|s| s.parent_thread_id.clone())
                .or_else(|| db.thread_parent(child_id).ok().flatten())
                .unwrap_or_else(|| root_id.clone());
            if !trackers.contains_key(child_id) {
                let attached = {
                    match system_slot.try_lock() {
                        Ok(guard) => match guard.as_ref() {
                            Some(system) => {
                                system
                                    .thread_handle(&ThreadId::from(child_id.clone()))
                                    .await
                            }
                            None => return,
                        },
                        Err(TryLockError::WouldBlock) => continue,
                        Err(TryLockError::Poisoned(_)) => return,
                    }
                };
                let handle = match attached {
                    Ok(Some(h)) => h,
                    _ => continue,
                };
                let seed_rounds = scope.as_ref().map(|s| s.rounds).unwrap_or(0);
                let seed_tokens = scope.as_ref().map(|s| s.total_tokens).unwrap_or(0);
                trackers.insert(
                    child_id.clone(),
                    ChildTrack {
                        handle,
                        rounds: seed_rounds,
                        total_tokens: seed_tokens,
                        spawned_at,
                    },
                );
            }
            // Drain available events (short-timeout recv is cancel-safe:
            // `ThreadHandle::recv` is a tokio mpsc recv, see
            // `drive_until_quiet`). Count only CompletionFinished.
            // The drain is BOUNDED per tick: a fast-looping child produces
            // events continuously, and an unbounded drain would chase them
            // forever without ever reaching the budget check below.
            let mut channel_closed = false;
            if let Some(track) = trackers.get_mut(child_id) {
                let mut drained: u32 = 0;
                loop {
                    if drained >= 128 {
                        break;
                    }
                    drained += 1;
                    match tokio::time::timeout(Duration::from_millis(1), track.handle.recv()).await
                    {
                        Ok(Some(AgentEvent::CompletionFinished { usage })) => {
                            track.rounds = track.rounds.saturating_add(1);
                            if let Some(u) = usage {
                                track.total_tokens =
                                    track.total_tokens.saturating_add(u.total_tokens);
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            channel_closed = true;
                            break;
                        }
                        Err(_) => break,
                    }
                }
            }
            // Rounds and tokens are counted authoritatively by
            // CountingProvider at invoke time and persisted into
            // thread_scopes; event-tracked counts are only fallbacks.
            let (tracked_rounds, tracked_tokens) = trackers
                .get(child_id)
                .map(|track| (track.rounds, track.total_tokens))
                .unwrap_or((0, 0));
            let rounds = db_rounds.max(tracked_rounds);
            let total_tokens = db_tokens.max(tracked_tokens);
            let elapsed_secs = now_unix().saturating_sub(spawned_at);
            if let Some(reason) =
                child_budget_exceeded(rounds, total_tokens, tool_calls, elapsed_secs, &budget)
            {
                match system_slot.try_lock() {
                    Ok(guard) => {
                        if let Some(system) = guard.as_ref() {
                            let _ =
                                stop_child_on_system(system, &db, &parent_id, child_id, &reason)
                                    .await;
                        }
                    }
                    Err(TryLockError::WouldBlock) => {}
                    Err(TryLockError::Poisoned(_)) => return,
                }
                trackers.remove(child_id);
            } else if channel_closed {
                trackers.remove(child_id);
            }
        }
    }
}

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

/// Pure budget check for a turn so far. A limit of `0` means unlimited for
/// that field. At-limit is OK; strictly over the limit is an error naming
/// the cap and its limit.
pub fn check_budget(rounds: usize, total_tokens: u64, budget: &BudgetConfig) -> Result<(), String> {
    if budget.max_rounds_per_turn > 0 && rounds as u64 > budget.max_rounds_per_turn {
        return Err(format!(
            "budget exceeded: max_rounds_per_turn limit {} exceeded (rounds={})",
            budget.max_rounds_per_turn, rounds
        ));
    }
    if budget.max_total_tokens_per_turn > 0 && total_tokens > budget.max_total_tokens_per_turn {
        return Err(format!(
            "budget exceeded: max_total_tokens_per_turn limit {} exceeded (total_tokens={})",
            budget.max_total_tokens_per_turn, total_tokens
        ));
    }
    Ok(())
}

pub fn build_registry(
    config: &AppConfig,
) -> (Arc<ProviderRegistry>, Option<Arc<ScriptedProvider>>) {
    let mut registry = ProviderRegistry::new();
    let api_key = crate::config::resolve_openrouter_key();
    let openrouter = Arc::new(OpenRouterProvider::new(api_key));
    registry.register_usage_sink(OPENROUTER_PROVIDER_ID, openrouter.usage_sink());
    registry.register(OPENROUTER_PROVIDER_ID, "OpenRouter", openrouter);
    let mut scripted = None;
    if config.fake_model {
        let provider = Arc::new(ScriptedProvider::default());
        registry.register(
            FAKE_PROVIDER_ID,
            "Scripted (offline test model)",
            provider.clone(),
        );
        scripted = Some(provider);
    }
    (Arc::new(registry), scripted)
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
    // SystemSlot is an Arc of Mutex over the !Send/!Sync LaunchingSystem:
    // intended — the slot never leaves the local runtime thread.
    #[allow(clippy::arc_with_non_send_sync)]
    #[allow(clippy::await_holding_lock)]
    pub async fn start(
        config: AppConfig,
        approver: Arc<dyn Approver>,
        cli_provider: Option<String>,
        cli_model: Option<String>,
    ) -> Result<Session, Box<dyn std::error::Error + Send + Sync>> {
        let db = Db::open(&config.db_path)?;
        // Slice-6 discovery: refresh the frontmatter-only registry
        // before the first resolve (bodies are never stored).
        {
            let roots = crate::skills::skill_roots(&config.workspace, &config.user_skills_dir);
            let _ = db.refresh_skill_registry(&crate::skills::discover_skills(&roots));
        }
        let (registry, scripted) = build_registry(&config);
        let selection = Arc::new(Mutex::new(
            initial_selection(&config, &registry, cli_provider, cli_model).await,
        ));
        let model_source = DynamicModelSource {
            registry: registry.clone(),
            selection: selection.clone(),
            db: db.clone(),
        };
        let workspace = Arc::new(tools::local::Workspace::new(config.workspace.clone()));
        // The system slot is shared with the budget supervisor and
        // this Session (and the stop-child control task below). It is
        // filled right after `start()` and root attach-or-launch
        // below. Per-thread `stop_child` tools never see the slot:
        // they hold only the send half of this control channel
        // (T00 Q7), whose receiver runs in a LocalSet task.
        let system_slot: SystemSlot = Arc::new(Mutex::new(None));
        let (stop_tx, mut stop_rx) =
            tokio::sync::mpsc::unbounded_channel::<tools::subagent::StopChildRequest>();
        let thread_config_source = EmberThreadConfigSource {
            db: db.clone(),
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

        // Attach-or-launch the root: per-thread tools/prompt/model resolve
        // through the config source above on every thread load, so a thread
        // resumed after restart resolves the same (scoped) configuration.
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
        let root_id = handle.thread_id().as_str().to_string();
        if let Ok(mut guard) = system_slot.lock() {
            *guard = Some(system);
        }
        if config.fake_model {
            if let Some(scripted) = scripted.as_ref() {
                scripted.set_root_id(&root_id);
            }
        }
        // Restart reconciliation (P1 T6): children left open by a previous
        // process are stopped with a synthesized parent report, and
        // closed children whose report was lost in the crash get it
        // redelivered — exactly once across repeated restarts. The slot
        // guard is held across the awaits on purpose (sole owner of the
        // !Clone system; supervisor not spawned yet, so no contention).
        {
            if let Ok(guard) = system_slot.lock() {
                if let Some(system) = guard.as_ref() {
                    if let Err(e) = reconcile_children_on_startup(system, &db, &root_id).await {
                        eprintln!("[restart] child reconciliation failed: {e}");
                    }
                }
            }
        }
        // Budget supervisor for the process lifetime. `spawn_local` (not
        // `spawn`): `LaunchingSystem` is !Send (Rc registry), and the
        // router itself is already a local task, so Session::start
        // already requires a LocalSet context.
        {
            let slot = system_slot.clone();
            let db_clone = db.clone();
            let budget = config.budget.clone();
            let root_clone = root_id.clone();
            tokio::task::spawn_local(async move {
                supervisor_loop(slot, db_clone, root_clone, budget).await;
            });
        }
        // Stop-child control task (T00 Q7): owns interrupt delivery
        // on the !Send system for the process lifetime. The slot
        // guard is held across the interrupt awaits on purpose (sole
        // owner of the system; other slot users use try_lock)
        // — the same discipline the former in-tool spawn_local had.
        {
            let slot = system_slot.clone();
            tokio::task::spawn_local(async move {
                while let Some(req) = stop_rx.recv().await {
                    let present = {
                        let guard = match slot.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        match guard.as_ref() {
                            Some(system) => {
                                let tid = ThreadId::from(req.thread_id.clone());
                                if let Ok(Some(handle)) = system.thread_handle(&tid).await {
                                    let _ = handle
                                        .send_user_text("interrupt: stop requested by parent")
                                        .await;
                                }
                                true
                            }
                            None => false,
                        }
                    };
                    let _ = req.reply.send(present);
                }
            });
        }
        Ok(Session {
            system_slot,
            stop_sender: stop_tx,
            handle,
            db,
            selection,
            registry,
            scripted,
            config,
            ui_sink: Box::new(PlainSink::stdout_stderr()),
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
    pub async fn stop_child(
        &self,
        target_id: &str,
        reason: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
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
    pub fn refresh_skill_registry(
        &self,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        let roots =
            crate::skills::skill_roots(&self.config.workspace, &self.config.user_skills_dir);
        let found = crate::skills::discover_skills(&roots);
        Ok(self.db.refresh_skill_registry(&found)?)
    }

    /// Explicitly activate a discovered skill for this session's root
    /// thread (slice 6; the CLI `/skill` path). Returns true when a new
    /// activation was recorded. Errors on unknown names.
    pub fn activate_skill_for_current_thread(
        &self,
        name: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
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
    pub fn purge_thread_scope(
        &self,
        thread_id: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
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

    pub fn current_selection(&self) -> ModelSelection {
        self.selection
            .lock()
            .map(|g| g.clone())
            .unwrap_or(ModelSelection {
                provider_id: OPENROUTER_PROVIDER_ID.into(),
                model_id: None,
            })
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
    pub async fn drive_turn(
        &mut self,
    ) -> Result<TurnStats, Box<dyn std::error::Error + Send + Sync>> {
        let mut stats = TurnStats::default();
        let mut pending_tool_calls: usize = 0;
        // Names of still-pending tool calls (oldest first), mirroring
        // `pending_tool_calls` so a `ToolResult` event can name its call.
        // `close_thread` is excluded exactly like the counter: it never
        // produces a result.
        let mut pending_tool_names: VecDeque<String> = VecDeque::new();
        // Round timing for `UiEvent::RoundFinished` (P4 §4): round start
        // at `CompletionStarted`, first content at the first text/tool
        // event of the round.
        let mut round_started_at: Option<Instant> = None;
        let mut first_content_at: Option<Instant> = None;
        let deadline_secs = self.config.budget.turn_timeout_secs;
        let started = now_unix();
        self.interrupted_turn.store(false, Ordering::SeqCst);
        loop {
            if self.interrupt.swap(false, Ordering::SeqCst) {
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
                    pending_tool_names.clear();
                    round_started_at = Some(Instant::now());
                    first_content_at = None;
                }
                AgentEvent::TextChunk { text } => {
                    if first_content_at.is_none() {
                        first_content_at = Some(Instant::now());
                    }
                    stats.text.push_str(&text);
                    self.ui_sink.emit(UiEvent::TextDelta(text));
                }
                AgentEvent::ToolCall { name, args, .. } => {
                    if first_content_at.is_none() {
                        first_content_at = Some(Instant::now());
                    }
                    if name != "close_thread" {
                        pending_tool_calls += 1;
                        pending_tool_names.push_back(name.clone());
                    }
                    let summary = truncate(&args.to_string(), 400);
                    self.ui_sink.emit(UiEvent::ToolCall { name, summary });
                }
                AgentEvent::ToolResult { segments } => {
                    pending_tool_calls = pending_tool_calls.saturating_sub(1);
                    let name = pending_tool_names.pop_front().unwrap_or_default();
                    let summary = truncate(&format!("{segments:?}"), 400);
                    let ok = tool_result_ok(&summary);
                    self.ui_sink.emit(UiEvent::ToolResult { name, summary, ok });
                }
                AgentEvent::CompletionFinished { usage } => {
                    stats.rounds += 1;
                    if let Some(u) = usage {
                        stats.input_tokens = stats.input_tokens.saturating_add(u.input_tokens);
                        stats.output_tokens = stats.output_tokens.saturating_add(u.output_tokens);
                        stats.total_tokens = stats.total_tokens.saturating_add(u.total_tokens);
                    }
                    if let Err(e) =
                        check_budget(stats.rounds, stats.total_tokens, &self.config.budget)
                    {
                        return Err(e.into());
                    }
                    // Round metrics for the sink (P4 §4). Emitted after
                    // the budget check, matching the legacy order in
                    // which a budget failure printed nothing for the
                    // round. `PlainSink` renders nothing for this.
                    let finished_at = Instant::now();
                    let (ttft, stream) = match (round_started_at, first_content_at) {
                        (Some(started_at), Some(first_at)) => (
                            first_at.duration_since(started_at),
                            finished_at.duration_since(first_at),
                        ),
                        _ => (Duration::ZERO, Duration::ZERO),
                    };
                    self.ui_sink.emit(UiEvent::RoundFinished {
                        usage: usage.map(UsageExtra::from),
                        ttft,
                        stream,
                    });
                    if pending_tool_calls == 0 {
                        self.ui_sink.emit(UiEvent::TurnFinished);
                        break;
                    }
                    // Async tool still in flight: this step yielded at the
                    // tool call. Keep pulling events; the tool result echo
                    // starts the next step.
                }
                AgentEvent::Info { text } => {
                    let text = truncate(&text, 400);
                    self.ui_sink.emit(UiEvent::Notice(text));
                }
                AgentEvent::SubscriptionEvent { name, text } => {
                    let text = truncate(&text, 400);
                    self.ui_sink
                        .emit(UiEvent::SubscriptionNotice { name, text });
                }
                AgentEvent::UserChoiceRequired { choice } => {
                    self.ui_sink.emit(UiEvent::UserChoiceRequired {
                        prompt: choice.prompt,
                    });
                }
                AgentEvent::OAuthRequired { auth_url } => {
                    self.ui_sink.emit(UiEvent::OAuthRequired { url: auth_url });
                }
                AgentEvent::ThinkingStarted | AgentEvent::ThinkingEnded => {}
                AgentEvent::ThinkingChunk { text } => {
                    self.ui_sink.emit(UiEvent::ThinkingDelta(text));
                }
                AgentEvent::UserInput { .. } => {}
                AgentEvent::CompactionApplied => {
                    self.ui_sink.emit(UiEvent::CompactionApplied);
                }
                AgentEvent::UserChoiceDismissed { .. } => {}
            }
        }
        Ok(stats)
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
    pub async fn drive_until_quiet(
        &mut self,
    ) -> Result<TurnStats, Box<dyn std::error::Error + Send + Sync>> {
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
                        merged.merge(stats);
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
                    merged.merge(stats);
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

    pub async fn send_and_drive(
        &mut self,
        text: &str,
    ) -> Result<TurnStats, Box<dyn std::error::Error + Send + Sync>> {
        self.handle.send_user_text(text.to_string()).await?;
        self.drive_until_quiet().await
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
                // Drive continuation(s) for what we just delivered (incl.
                // any late child reports); more jobs may still be
                // running, loop afterwards.
                let stats = self.drive_until_quiet().await?;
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
                meta: String::new(),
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
                meta: format!("{} ctx", crate::tui::format_context_len(m.context_window)),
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

/// Recorded usage accumulator gets the `Usage` import used even if fields
/// change shape during development.
#[allow(dead_code)]
fn _usage_marker(u: Usage) -> Usage {
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_budget(max_rounds: u64, max_tokens: u64) -> BudgetConfig {
        BudgetConfig {
            max_rounds_per_turn: max_rounds,
            max_total_tokens_per_turn: max_tokens,
            ..BudgetConfig::default()
        }
    }

    #[test]
    fn check_budget_at_limit_is_ok() {
        let budget = make_budget(2, 100);
        assert!(check_budget(0, 0, &budget).is_ok());
        assert!(check_budget(1, 99, &budget).is_ok());
        // Exactly at the limit on both caps is still OK.
        assert!(check_budget(2, 100, &budget).is_ok());
    }

    #[test]
    fn check_budget_over_rounds_limit_errs_naming_cap() {
        let budget = make_budget(2, 100);
        let err = check_budget(3, 0, &budget).unwrap_err();
        assert!(
            err.contains("max_rounds_per_turn"),
            "error should name the cap: {err}"
        );
        assert!(err.contains('2'), "error should name the limit: {err}");
    }

    #[test]
    fn check_budget_over_tokens_limit_errs_naming_cap() {
        let budget = make_budget(2, 100);
        let err = check_budget(0, 101, &budget).unwrap_err();
        assert!(
            err.contains("max_total_tokens_per_turn"),
            "error should name the cap: {err}"
        );
        assert!(err.contains("100"), "error should name the limit: {err}");
    }

    #[test]
    fn check_budget_unlimited_zeros_never_err() {
        let budget = make_budget(0, 0);
        assert!(check_budget(0, 0, &budget).is_ok());
        assert!(check_budget(10_000, 1_000_000, &budget).is_ok());
        assert!(check_budget(usize::MAX, u64::MAX, &budget).is_ok());
        // The default budget (rounds/tokens 0) is also unlimited.
        assert!(check_budget(999, u64::MAX, &BudgetConfig::default()).is_ok());
    }

    #[test]
    fn check_budget_each_field_independently_unlimited() {
        // Rounds unlimited, tokens capped.
        let budget = make_budget(0, 10);
        assert!(check_budget(1_000_000, 10, &budget).is_ok());
        assert!(check_budget(1_000_000, 11, &budget).is_err());
        // Tokens unlimited, rounds capped.
        let budget = make_budget(1, 0);
        assert!(check_budget(1, u64::MAX, &budget).is_ok());
        assert!(check_budget(2, u64::MAX, &budget).is_err());
    }

    #[test]
    fn child_budget_at_limits_is_ok() {
        let budget = BudgetConfig::default();
        // Exactly at every child limit is OK; zero disables a cap.
        assert!(child_budget_exceeded(20, 200_000, 40, 600, &budget).is_none());
        assert!(child_budget_exceeded(0, 0, 0, 0, &budget).is_none());
    }

    #[test]
    fn child_budget_exceeded_names_the_field() {
        let budget = BudgetConfig::default();
        let reason = child_budget_exceeded(21, 0, 0, 0, &budget).expect("rounds over");
        assert!(reason.contains("budget exceeded"), "{reason}");
        assert!(reason.contains("child_max_rounds"), "{reason}");
        assert!(reason.contains("20"), "{reason}");

        let reason = child_budget_exceeded(0, 200_001, 0, 0, &budget).expect("tokens over");
        assert!(reason.contains("child_max_total_tokens"), "{reason}");

        let reason = child_budget_exceeded(0, 0, 41, 0, &budget).expect("tool calls over");
        assert!(reason.contains("child_max_tool_calls"), "{reason}");
        assert!(reason.contains("41"), "{reason}");

        let reason = child_budget_exceeded(0, 0, 0, 601, &budget).expect("timeout over");
        assert!(reason.contains("child_timeout_secs"), "{reason}");
    }

    #[test]
    fn child_budget_zero_limits_disable_caps() {
        let budget = BudgetConfig {
            child_max_rounds: 0,
            child_max_total_tokens: 0,
            child_max_tool_calls: 0,
            child_timeout_secs: 0,
            ..BudgetConfig::default()
        };
        assert!(child_budget_exceeded(u64::MAX, u64::MAX, u64::MAX, i64::MAX, &budget).is_none());
    }

    #[test]
    fn turn_stats_merge_accumulates() {
        let mut merged = TurnStats {
            text: "a".into(),
            input_tokens: 1,
            output_tokens: 2,
            total_tokens: 3,
            rounds: 1,
        };
        merged.merge(TurnStats {
            text: "b".into(),
            input_tokens: 10,
            output_tokens: 20,
            total_tokens: 30,
            rounds: 2,
        });
        assert_eq!(merged.text, "ab");
        assert_eq!(merged.input_tokens, 11);
        assert_eq!(merged.output_tokens, 22);
        assert_eq!(merged.total_tokens, 33);
        assert_eq!(merged.rounds, 3);
    }
}
