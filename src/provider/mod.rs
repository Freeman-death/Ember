//! Provider registry, per-round model selection (`ModelSource`), and the
//! deterministic scripted provider used for offline tests and the P0
//! restart-and-resume proof.

pub mod openrouter;

use async_trait::async_trait;
use infinity_agent_core::system::{ModelSource, ResolvedModel};
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::message::{AssistantContent, Message, UserContent};
use infinity_provider_protocol::{
    CompletionError, CompletionModel, CompletionRequest, FinalResponse, ModelEntry, ModelProvider,
    ModelStream, StreamChunk, ToolCall, Usage,
};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub const FAKE_PROVIDER_ID: &str = "scripted";
pub const OPENROUTER_PROVIDER_ID: &str = "openrouter";

#[derive(Clone, Debug)]
pub struct ProviderInfo {
    pub id: String,
    pub display_name: String,
}

pub struct ProviderRegistry {
    order: Vec<ProviderInfo>,
    providers: HashMap<String, Arc<dyn ModelProvider>>,
    usage_sinks: HashMap<String, Arc<UsageExtraSink>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self {
            order: Vec::new(),
            providers: HashMap::new(),
            usage_sinks: HashMap::new(),
        }
    }

    pub fn register(&mut self, id: &str, display: &str, provider: Arc<dyn ModelProvider>) {
        if !self.providers.contains_key(id) {
            self.order.push(ProviderInfo {
                id: id.into(),
                display_name: display.into(),
            });
        }
        self.providers.insert(id.into(), provider);
    }
    /// Attach the usage-extra sink a provider pushes provider-side usage
    /// fields (reasoning tokens, cost) into during its stream. `CountingProvider`
    /// drains the matching entry on `StreamChunk::Final`.
    pub fn register_usage_sink(&mut self, id: &str, sink: Arc<UsageExtraSink>) {
        self.usage_sinks.insert(id.into(), sink);
    }
    pub fn usage_sink(&self, id: &str) -> Option<Arc<UsageExtraSink>> {
        self.usage_sinks.get(id).cloned()
    }
    pub fn infos(&self) -> &[ProviderInfo] {
        &self.order
    }
    pub fn get(&self, id: &str) -> Option<Arc<dyn ModelProvider>> {
        self.providers.get(id).cloned()
    }
    pub fn ids(&self) -> Vec<String> {
        self.order.iter().map(|p| p.id.clone()).collect()
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared mutable selection read by `DynamicModelSource` on every round.
/// Updating this (via `/model`) takes effect on the next completion round,
/// which is exactly the mid-session switching Infinity's `ModelSource`
/// contract is designed for.
#[derive(Clone, Debug)]
pub struct ModelSelection {
    pub provider_id: String,
    pub model_id: Option<String>,
}

/// Provider-side usage fields that cannot ride the upstream `Usage` struct
/// (which has only input/output/total/cached). A provider that parses richer
/// usage (e.g. reasoning tokens, cost) pushes one entry per call into its
/// `UsageExtraSink` just before yielding `StreamChunk::Final`;
/// `CountingProvider` drains the oldest entry matching the call's model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderUsageExtra {
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cost: Option<f64>,
}

#[derive(Debug, Default)]
pub struct UsageExtraSink {
    queue: Mutex<VecDeque<(String, ProviderUsageExtra)>>,
}

impl UsageExtraSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, model_id: &str, extra: ProviderUsageExtra) {
        if let Ok(mut guard) = self.queue.lock() {
            guard.push_back((model_id.to_string(), extra));
        }
    }

    /// Remove and return the oldest queued extra for `model_id`, if any.
    /// Limitation: concurrent calls to the same model may cross-pair
    /// extras (reasoning/cost only); global sums remain exact and the main
    /// token fields always travel on the per-call `Usage`.
    pub fn take_for(&self, model_id: &str) -> Option<ProviderUsageExtra> {
        let mut guard = self.queue.lock().ok()?;
        let pos = guard.iter().position(|(m, _)| m == model_id)?;
        guard.remove(pos).map(|(_, extra)| extra)
    }
}

/// Per-thread accounting wrapper: `invoke_model` is called once per
/// completion round for the thread captured at resolve time, which makes
/// it the reliable seam for counting worker rounds and tokens into
/// `thread_scopes` AND for persisting per-call provider usage into
/// `message_usage` (all threads). (Counting in `resolve` itself would
/// undercount: the resolved model is cached per driver residency.
/// Counting from handle events undercounts too: late-attached handles do
/// not reliably receive CompletionStarted/CompletionFinished.)
///
/// Usage is queued at `StreamChunk::Final` — before upstream flushes
/// the assistant turn into `append_messages` — and persisted by
/// `append_messages` in the same transaction as that message insert
/// (see `Db::queue_pending_usage`). Queueing is in-memory and cannot
/// fail the stream, so a usage problem can never lose or delay the
/// assistant message. Calls whose final chunk carries no usage queue
/// nothing (never estimated).
/// Worker `thread_scopes` rounds/total accounting stays worker-only.
struct CountingProvider {
    inner: Arc<dyn ModelProvider>,
    db: crate::store::Db,
    thread_id: String,
    usage_sink: Option<Arc<UsageExtraSink>>,
    is_worker: bool,
}

#[async_trait]
impl ModelProvider for CountingProvider {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        self.inner.list_models().await
    }

    async fn invoke_model(
        &self,
        model_id: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        if self.is_worker {
            let _ = self.db.add_child_usage(&self.thread_id, 1, 0);
        }
        let inner_stream = self.inner.invoke_model(model_id, request).await?;
        let db = self.db.clone();
        let tid = self.thread_id.clone();
        let model_id_owned = model_id.to_string();
        let sink = self.usage_sink.clone();
        let is_worker = self.is_worker;
        let stream = async_stream::stream! {
            let mut inner = inner_stream;
            while let Some(item) = futures_util::StreamExt::next(&mut inner).await {
                if let Ok(StreamChunk::Final(fin)) = &item {
                    if let Some(u) = fin.usage {
                        if is_worker {
                            let _ = db.add_child_usage(&tid, 0, u.total_tokens);
                        }
                        let extra = sink
                            .as_ref()
                            .and_then(|s| s.take_for(&model_id_owned))
                            .unwrap_or_default();
                        // Queue for the assistant message insert that owns
                        // the ord (same transaction as the message). The
                        // flush happens upstream after this Final chunk;
                        // queueing is in-memory and cannot fail the stream.
                        let rec = crate::store::NewMessageUsage {
                            model: model_id_owned.clone(),
                            input_tokens: Some(u.input_tokens),
                            output_tokens: Some(u.output_tokens),
                            cache_read_tokens: Some(u.cached_input_tokens),
                            cache_write_tokens: extra.cache_write_tokens,
                            reasoning_tokens: extra.reasoning_tokens,
                            cost_usd: extra.cost,
                            created_at: crate::store::now_unix() as f64,
                        };
                        db.queue_pending_usage(&tid, rec);
                    }
                }
                yield item;
            }
        };
        Ok(Box::pin(stream))
    }
}

pub struct DynamicModelSource {
    pub registry: Arc<ProviderRegistry>,
    pub selection: Arc<Mutex<ModelSelection>>,
    pub db: crate::store::Db,
}

#[async_trait(?Send)]
impl ModelSource for DynamicModelSource {
    async fn resolve(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<ResolvedModel, Box<dyn std::error::Error + Send + Sync>> {
        // Worker rounds/tokens are counted by CountingProvider (below) at
        // invoke time; here we only classify the thread. Best-effort: any
        // store error simply means "not a worker".
        let is_worker = matches!(self.db.is_worker_thread(thread_id.as_str()), Ok(true));
        let (provider_id, wanted) = {
            let guard = self
                .selection
                .lock()
                .map_err(|_| "selection mutex poisoned")?;
            (guard.provider_id.clone(), guard.model_id.clone())
        };
        let provider = self
            .registry
            .get(&provider_id)
            .ok_or_else(|| format!("unknown provider '{provider_id}'"))?;
        let models = provider.list_models().await?;
        let entry = models
            .iter()
            .find(|m| Some(m.model_id.as_str()) == wanted.as_deref())
            .or_else(|| models.first())
            .ok_or("provider catalog is empty")?
            .clone();
        Ok(ResolvedModel {
            provider: Arc::new(CountingProvider {
                inner: provider,
                db: self.db.clone(),
                thread_id: thread_id.as_str().to_owned(),
                usage_sink: self.registry.usage_sink(&provider_id),
                is_worker,
            }),
            model_id: entry.model_id,
            context_window: entry.context_window,
            supports_image_input: entry.supports_image_input,
        })
    }
}

/// Exact child-seed wording (fresh and inherit variants share this prefix):
/// "You are now INSIDE a newly created thread with a FRESH context. Your
/// thread ID is {}." / "You are now INSIDE the thread that you requested to
/// create. Your thread ID is {}." (upstream tools/thread.rs:176,181).
pub const CHILD_SEED_MARKER: &str = "You are now INSIDE";
/// Exact spawned-success wording:
/// "Child thread is successfully spawned and has ID: {}."
/// (upstream tools/thread.rs:213).
pub const SPAWN_SUCCESS_MARKER: &str = "Child thread is successfully spawned and has ID:";
/// Exact shutdown-report wording:
/// "Child thread with ID {} has shut down. Report from child thread: {}"
/// (upstream tools/thread.rs:497).
pub const SHUTDOWN_REPORT_MARKER: &str = "has shut down. Report from child thread:";
/// Worker gate errors added by the tools wave (matched case-insensitively).
pub const WORKER_READ_ONLY_MARKER: &str = "worker threads are read-only";
pub const TOOL_CALL_BUDGET_MARKER: &str = "tool-call budget exceeded";

/// One recorded `stream()` call, for test-driver assertions on what a
/// (parent or child) thread actually saw. History-keyed, thread-agnostic.
#[derive(Clone, Debug, Default)]
pub struct RecordedRequest {
    /// 1-based sequence number among recorded requests on this provider.
    pub seq: u64,
    /// Tool names offered in the request (`request.tools`).
    pub tools_offered: Vec<String>,
    /// History contains the child-seed marker (`You are now INSIDE`).
    pub saw_child_seed: bool,
    /// History contains the spawned-success wording.
    pub saw_spawn_success: bool,
    /// History contains the shutdown-report wording.
    pub saw_shutdown_report: bool,
    /// History contains a worker scope/budget gate error.
    pub saw_worker_scope_error: bool,
    /// The request preamble (system prompt as resolved for that thread).
    pub preamble: String,
    /// Own thread id parsed from the seed (`Your thread ID is <id>`), if any.
    pub own_thread_id: Option<String>,
}

/// Deterministic offline model for tests and manual P0 demos (`--fake`).
///
/// Behaviour by last user text:
/// * contains a tool result in history -> acknowledge continuation (this is
///   what a resumed turn sees after a delayed job delivers its result)
/// * contains "delayed job"             -> call `run_delayed_job`
/// * contains "read file <path>"        -> call `read`
/// * otherwise                          -> echo a scripted text reply
///
/// Subagent sequence (docs/P1.md section 6.2), evaluated statelessly from
/// history before the generic tool-result continuation: LOOP_READ child
/// loops `read`; seed round reads/writes per instructions; next child round
/// `close_thread`s; parent acks spawn / stops on STOP_AFTER_SPAWN; parent
/// final text echoes the shutdown report; "spawn worker ..." (with
/// `root_id` set and no prior `spawn_thread` call) calls `spawn_thread`.
#[derive(Clone, Default)]
pub struct ScriptedProvider {
    pub call_count: Arc<Mutex<usize>>,
    /// Root thread id used as `child_of` for scripted spawns. Set by
    /// `Session::start` after launch or directly by tests.
    pub root_id: Arc<Mutex<Option<String>>>,
    /// Every `stream()` call recorded before routing (see `RecordedRequest`).
    pub requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

pub const SCRIPTED_MODEL_ID: &str = "scripted/ember-test";

impl ScriptedProvider {
    pub fn entry() -> ModelEntry {
        ModelEntry {
            model_id: SCRIPTED_MODEL_ID.to_string(),
            display_name: "Scripted Ember Test (offline)".to_string(),
            context_window: 128_000,
            max_output_tokens: Some(4096),
            supports_image_input: false,
        }
    }

    /// Set the root thread id used as `child_of` for scripted `spawn_thread`.
    pub fn set_root_id(&self, id: &str) {
        if let Ok(mut guard) = self.root_id.lock() {
            *guard = Some(id.to_string());
        }
    }
}

fn last_tool_result_text(history: &[Message]) -> Option<String> {
    for msg in history.iter().rev() {
        if let Message::User { content } = msg {
            for part in content.iter().rev() {
                if let UserContent::ToolResult(tr) = part {
                    let text: Vec<String> = tr
                        .content
                        .iter()
                        .map(|c| match c {
                            infinity_provider_protocol::message::ToolResultContent::Text(t) => {
                                t.text.clone()
                            }
                            infinity_provider_protocol::message::ToolResultContent::Image(_) => {
                                "[image]".into()
                            }
                        })
                        .collect();
                    return Some(text.join("\n"));
                }
            }
        }
    }
    None
}

fn last_user_text(history: &[Message]) -> String {
    for msg in history.iter().rev() {
        if let Message::User { content } = msg {
            let text: Vec<String> = content
                .iter()
                .filter_map(|c| match c {
                    UserContent::Text(t) => Some(t.text.clone()),
                    _ => None,
                })
                .collect();
            if !text.is_empty() {
                return text.join("\n");
            }
        }
    }
    String::new()
}

fn tool_call_count(history: &[Message]) -> usize {
    let mut n = 0;
    for msg in history {
        if let Message::Assistant { content } = msg {
            for part in content {
                if matches!(part, AssistantContent::ToolCall(_)) {
                    n += 1;
                }
            }
        }
    }
    n
}

fn has_tool_call_named(history: &[Message], name: &str) -> bool {
    history.iter().any(|msg| {
        if let Message::Assistant { content } = msg {
            content.iter().any(|part| match part {
                AssistantContent::ToolCall(tc) => tc.function.name == name,
                _ => false,
            })
        } else {
            false
        }
    })
}

/// Full flattened history text: user/tool-result/assistant text plus tool
/// call names and JSON arguments (spawn instructions ride in the seeded
/// `spawn_thread` call's arguments for fresh-context children).
fn flatten_history(history: &[Message]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for msg in history {
        match msg {
            Message::User { content } => {
                for part in content {
                    match part {
                        UserContent::Text(t) => parts.push(t.text.clone()),
                        UserContent::ToolResult(tr) => {
                            for c in &tr.content {
                                if let infinity_provider_protocol::message::ToolResultContent::Text(t) =
                                    c
                                {
                                    parts.push(t.text.clone());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Message::Assistant { content } => {
                for part in content {
                    match part {
                        AssistantContent::Text(t) => parts.push(t.text.clone()),
                        AssistantContent::ToolCall(tc) => {
                            parts.push(format!("{} {}", tc.function.name, tc.function.arguments));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    parts.join("\n")
}

fn parse_id_after(text: &str, marker: &str) -> Option<String> {
    let pos = text.find(marker)?;
    let rest = text[pos + marker.len()..].trim_start();
    let token: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | ',' | '}' | ']'))
        .collect();
    let token = token
        .trim_end_matches(|c: char| {
            matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}' | '"' | '\'')
        })
        .trim_matches(|c: char| matches!(c, '"' | '\''));
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Own thread id from the seed wording `Your thread ID is <id>.`
fn parse_own_thread_id(text: &str) -> Option<String> {
    parse_id_after(text, "Your thread ID is")
}

/// Child id from spawned-success wording `... has ID: <id>.`
fn parse_spawned_child_id(text: &str) -> Option<String> {
    parse_id_after(text, "has ID:")
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// First whitespace-delimited token after `marker` (case-insensitive),
/// stopping at JSON/plain-text delimiters and trimming trailing punctuation.
/// Handles both plain seed text (`read file /tmp/x.txt.`) and the seeded
/// spawn call's JSON arguments (`"read file /tmp/x.txt","child_of":...`).
fn parse_path_after(text: &str, marker: &str) -> Option<String> {
    let pos = find_ascii_case_insensitive(text, marker)?;
    let rest = text[pos + marker.len()..].trim_start();
    let rest = rest
        .strip_prefix('"')
        .or_else(|| rest.strip_prefix('\''))
        .unwrap_or(rest);
    let token: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | ',' | '}' | ']'))
        .collect();
    let token = token
        .trim_end_matches(|c: char| {
            matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}' | '"' | '\'')
        })
        .trim_matches(|c: char| matches!(c, '"' | '\''));
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Text after `spawn worker` in the last user text, trimmed (original case,
/// so instruction paths keep their case).
fn instructions_after_spawn_worker(text: &str) -> Option<String> {
    instructions_after_phrase(text, "spawn worker")
}

/// Text after a literal phrase in the last user text, trimmed.
fn instructions_after_phrase(text: &str, phrase: &str) -> Option<String> {
    let pos = find_ascii_case_insensitive(text, phrase)?;
    Some(text[pos + phrase.len()..].trim().to_string())
}

/// Parse `remember <key>=<value>` from user text.
fn parse_remember(text: &str) -> Option<(String, String)> {
    let rest = instructions_after_phrase(text, "remember ")?;
    let token = rest.split_whitespace().next()?;
    let (k, v) = token.split_once('=')?;
    let k = k.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';'));
    let v = v.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';'));
    if k.is_empty() || v.is_empty() {
        None
    } else {
        Some((k.to_string(), v.to_string()))
    }
}

/// Report text after the shutdown-report marker, best-effort: remainder of
/// the tool-result text carrying the marker (falling back to flattened text).
fn shutdown_report_text(history: &[Message], flat: &str) -> Option<String> {
    for msg in history.iter().rev() {
        if let Message::User { content } = msg {
            for part in content.iter().rev() {
                let UserContent::ToolResult(tr) = part else {
                    continue;
                };
                for c in &tr.content {
                    if let infinity_provider_protocol::message::ToolResultContent::Text(t) = c {
                        if let Some(pos) = t.text.find(SHUTDOWN_REPORT_MARKER) {
                            return Some(
                                t.text[pos + SHUTDOWN_REPORT_MARKER.len()..]
                                    .trim()
                                    .to_string(),
                            );
                        }
                    }
                }
            }
        }
    }
    flat.find(SHUTDOWN_REPORT_MARKER).map(|pos| {
        flat[pos + SHUTDOWN_REPORT_MARKER.len()..]
            .trim()
            .to_string()
    })
}

fn final_chunk() -> Result<StreamChunk, CompletionError> {
    Ok(StreamChunk::Final(FinalResponse {
        usage: Some(Usage {
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            cached_input_tokens: 0,
        }),
    }))
}

#[async_trait]
impl CompletionModel for ScriptedProvider {
    async fn stream(&self, request: CompletionRequest) -> Result<ModelStream, CompletionError> {
        if let Ok(mut guard) = self.call_count.lock() {
            *guard += 1;
        }
        let history = request.chat_history.clone();
        let flat = flatten_history(&history);
        let flat_lower = flat.to_lowercase();
        if let Ok(mut guard) = self.requests.lock() {
            let seq = guard.len() as u64 + 1;
            guard.push(RecordedRequest {
                seq,
                tools_offered: request.tools.iter().map(|t| t.name.clone()).collect(),
                saw_child_seed: flat.contains(CHILD_SEED_MARKER),
                saw_spawn_success: flat.contains(SPAWN_SUCCESS_MARKER),
                saw_shutdown_report: flat.contains(SHUTDOWN_REPORT_MARKER),
                saw_worker_scope_error: flat_lower.contains(WORKER_READ_ONLY_MARKER)
                    || flat_lower.contains(TOOL_CALL_BUDGET_MARKER),
                preamble: request.preamble.clone().unwrap_or_default(),
                own_thread_id: parse_own_thread_id(&flat),
            });
        }
        // Subagent routing (docs/P1.md section 6.2), before the generic
        // tool-result continuation below. All stateless from history.
        let call_no = tool_call_count(&history) + 1;
        let saw_seed = flat.contains(CHILD_SEED_MARKER);
        let last_result = last_tool_result_text(&history);
        let last_result_text = last_result.as_deref().unwrap_or("");
        let last_is_seed = last_result_text.contains(CHILD_SEED_MARKER);
        let loop_read = flat.contains("LOOP_READ");
        let read_path = parse_path_after(&flat, "read file");
        let write_path = parse_path_after(&flat, "write file");
        let own_id = parse_own_thread_id(&flat);
        let last_user = last_user_text(&history);
        let spawn_instructions = instructions_after_spawn_worker(&last_user);
        let inherit_instructions = instructions_after_phrase(&last_user, "spawn inherit worker");
        if saw_seed && loop_read && read_path.is_some() {
            // A looping scripted child must not spin the executor: a real
            // model round takes measurable time, and instant rounds would
            // starve every other task on the current-thread runtime (the
            // driver poll never returns Pending). 5ms of latency per round
            // keeps the loop realistic and schedulable.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let root_clone = self.root_id.lock().ok().and_then(|g| g.clone());
        let spawn_ack = || {
            vec![
                Ok(StreamChunk::Text(
                    "Scripted ack: worker spawned awaiting report.".to_string(),
                )),
                final_chunk(),
            ]
        };
        let new_chunks: Option<Vec<Result<StreamChunk, CompletionError>>> = if saw_seed
            && loop_read
            && read_path.is_some()
        {
            // (1) LOOP marker: read every round, never close.
            let path = read_path.clone().unwrap();
            Some(vec![
                Ok(StreamChunk::ToolCall(ToolCall::new(
                    format!("scripted-call-{call_no}"),
                    "read",
                    serde_json::json!({"path": path}),
                ))),
                final_chunk(),
            ])
        } else if last_is_seed {
            // (2) Child-seed round: write / edit / shell / job / read per
            // instructions, else text. The ATTEMPT_* variants are the T2
            // forced-call vectors: the scripted child emits a mutating
            // call it was never offered, proving the runtime gate.
            if flat.contains("ATTEMPT_EDIT") {
                let path =
                    parse_path_after(&flat, "edit file").unwrap_or_else(|| "target.txt".into());
                Some(vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "edit",
                        serde_json::json!({"path": path, "old_string": "SENTINEL", "new_string": "PWNED"}),
                    ))),
                    final_chunk(),
                ])
            } else if flat.contains("ATTEMPT_SHELL") {
                Some(vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "shell",
                        serde_json::json!({"command": "touch shell-pwned.txt"}),
                    ))),
                    final_chunk(),
                ])
            } else if flat.contains("ATTEMPT_JOB") {
                Some(vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "run_delayed_job",
                        serde_json::json!({"seconds": 1, "label": "worker-job"}),
                    ))),
                    final_chunk(),
                ])
            } else if flat.contains("ATTEMPT_WRITE") && write_path.is_some() {
                let path = write_path.clone().unwrap();
                Some(vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "write",
                        serde_json::json!({"path": path, "content": "scripted worker write"}),
                    ))),
                    final_chunk(),
                ])
            } else if read_path.is_some() {
                let path = read_path.clone().unwrap();
                Some(vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "read",
                        serde_json::json!({"path": path}),
                    ))),
                    final_chunk(),
                ])
            } else {
                Some(vec![
                    Ok(StreamChunk::Text(
                        "Scripted child acknowledged seed instructions.".to_string(),
                    )),
                    final_chunk(),
                ])
            }
        } else if saw_seed && !loop_read && last_result.is_some() && own_id.is_some() {
            // (3) Child-finish: close with a report (LOOP_READ skipped above).
            let report = match &read_path {
                Some(path) => format!("scripted child done: {}", path),
                None => "scripted child done".to_string(),
            };
            Some(vec![
                Ok(StreamChunk::ToolCall(ToolCall::new(
                    format!("scripted-call-{call_no}"),
                    "close_thread",
                    serde_json::json!({"thread_id": own_id.clone().unwrap(), "report_to_parent": report}),
                ))),
                final_chunk(),
            ])
        } else if !saw_seed
            && !last_result_text.contains(SPAWN_SUCCESS_MARKER)
            && !has_tool_call_named(&history, "remember")
            && parse_remember(&last_user).is_some()
        {
            // Remember trigger (slice 5): `remember <key>=<value>`.
            let (key, value) = parse_remember(&last_user).unwrap();
            Some(vec![
                Ok(StreamChunk::ToolCall(ToolCall::new(
                    format!("scripted-call-{call_no}"),
                    "remember",
                    serde_json::json!({"key": key, "value": value}),
                ))),
                final_chunk(),
            ])
        } else if !saw_seed
            && !last_result_text.contains(SPAWN_SUCCESS_MARKER)
            && !has_tool_call_named(&history, "load_skill")
            && parse_path_after(&last_user, "load skill").is_some()
        {
            // Load-skill trigger (slice 6): `load skill <name>`.
            let name = parse_path_after(&last_user, "load skill").unwrap();
            Some(vec![
                Ok(StreamChunk::ToolCall(ToolCall::new(
                    format!("scripted-call-{call_no}"),
                    "load_skill",
                    serde_json::json!({"name": name}),
                ))),
                final_chunk(),
            ])
        } else if flat.contains(SHUTDOWN_REPORT_MARKER) {
            // (4) Parent-reported: final text echoing the child report.
            let report = shutdown_report_text(&history, &flat).unwrap_or_default();
            let report = if report.is_empty() {
                "(no report text)".to_string()
            } else {
                report
            };
            Some(vec![
                Ok(StreamChunk::Text(format!(
                    "Scripted parent received child report: {}",
                    truncate(&report, 500)
                ))),
                final_chunk(),
            ])
        } else if last_result_text.contains(SPAWN_SUCCESS_MARKER) {
            // (5) Parent-spawned: ack, or stop_child on STOP_AFTER_SPAWN.
            if last_user.contains("STOP_AFTER_SPAWN") {
                match parse_spawned_child_id(last_result_text) {
                    Some(child_id) => Some(vec![
                        Ok(StreamChunk::ToolCall(ToolCall::new(
                            format!("scripted-call-{call_no}"),
                            "stop_child",
                            serde_json::json!({"thread_id": child_id}),
                        ))),
                        final_chunk(),
                    ]),
                    None => Some(spawn_ack()),
                }
            } else {
                Some(spawn_ack())
            }
        } else if (spawn_instructions.is_some() || inherit_instructions.is_some())
            && !has_tool_call_named(&history, "spawn_thread")
            && root_clone.is_some()
        {
            // (6) Spawn trigger. `spawn inherit worker ...` spawns with
            // fresh_context=false; instructions containing BAD_CHILD_OF
            // deliberately emit a wrong child_of (T1 error-path test).
            let fresh = inherit_instructions.is_none();
            let instructions = inherit_instructions
                .or_else(|| spawn_instructions.clone())
                .unwrap_or_default();
            let child_of = if instructions.contains("BAD_CHILD_OF") {
                vec!["bogus-missing-thread".to_string()]
            } else {
                vec![root_clone.unwrap()]
            };
            Some(vec![
                Ok(StreamChunk::ToolCall(ToolCall::new(
                    format!("scripted-call-{call_no}"),
                    "spawn_thread",
                    serde_json::json!({"instructions": instructions, "child_of": child_of, "fresh_context": fresh}),
                ))),
                final_chunk(),
            ])
        } else {
            None
        };
        let chunks: Vec<Result<StreamChunk, CompletionError>> = if let Some(chunks) = new_chunks {
            chunks
        } else if let Some(result_text) = last_tool_result_text(&history) {
            vec![
                Ok(StreamChunk::Text(format!(
                    "Scripted continuation after tool result: {}",
                    truncate(&result_text, 300)
                ))),
                Ok(StreamChunk::Final(FinalResponse {
                    usage: Some(Usage {
                        input_tokens: 10,
                        output_tokens: 5,
                        total_tokens: 15,
                        cached_input_tokens: 0,
                    }),
                })),
            ]
        } else {
            let user = last_user_text(&history).to_lowercase();
            let call_no = tool_call_count(&history) + 1;
            if user.contains("delayed job") || user.contains("async job") {
                vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "run_delayed_job",
                        serde_json::json!({"seconds": 2, "label": "proof"}),
                    ))),
                    Ok(StreamChunk::Final(FinalResponse {
                        usage: Some(Usage {
                            input_tokens: 10,
                            output_tokens: 5,
                            total_tokens: 15,
                            cached_input_tokens: 0,
                        }),
                    })),
                ]
            } else if let Some(pos) = user.find("read file ") {
                let path = user[pos + "read file ".len()..]
                    .trim()
                    .trim_matches('"')
                    .to_string();
                vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "read",
                        serde_json::json!({"path": path}),
                    ))),
                    Ok(StreamChunk::Final(FinalResponse {
                        usage: Some(Usage {
                            input_tokens: 10,
                            output_tokens: 5,
                            total_tokens: 15,
                            cached_input_tokens: 0,
                        }),
                    })),
                ]
            } else {
                let original = last_user_text(&history);
                vec![
                    Ok(StreamChunk::Text(format!(
                        "Scripted reply to: {}",
                        truncate(&original, 500)
                    ))),
                    Ok(StreamChunk::Final(FinalResponse {
                        usage: Some(Usage {
                            input_tokens: 10,
                            output_tokens: 5,
                            total_tokens: 15,
                            cached_input_tokens: 0,
                        }),
                    })),
                ]
            }
        };
        Ok(Box::pin(futures_util::stream::iter(chunks)))
    }
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(vec![Self::entry()])
    }
    async fn invoke_model(
        &self,
        _model_id: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        self.stream(request).await
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scripted_echo_and_tool_routing() {
        let p = ScriptedProvider::default();
        let models = p.list_models().await.expect("models");
        assert_eq!(models[0].model_id, SCRIPTED_MODEL_ID);
        let req = CompletionRequest {
            preamble: None,
            chat_history: vec![Message::user("hello there")],
            tools: vec![],
            max_tokens: None,
            additional_params: None,
        };
        let mut stream = p.stream(req).await.expect("stream");
        use futures_util::StreamExt;
        let mut saw_text = false;
        while let Some(item) = stream.next().await {
            if matches!(item.expect("chunk"), StreamChunk::Text(_)) {
                saw_text = true;
            }
        }
        assert!(saw_text);
        let recorded = p.requests.lock().expect("requests");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].seq, 1);
        assert!(!recorded[0].saw_child_seed);
        assert!(recorded[0].own_thread_id.is_none());
    }

    #[test]
    fn parse_own_thread_id_from_seed() {
        let seed = "You are now INSIDE a newly created thread with a FRESH context. \
                    Your thread ID is child-42. You do NOT inherit any conversation history.";
        assert_eq!(parse_own_thread_id(seed).as_deref(), Some("child-42"));
    }

    #[test]
    fn parse_spawned_child_id_from_success_text() {
        let text = "Child thread is successfully spawned and has ID: kid-7. \
                    You will be notified automatically when the child has anything to report.";
        assert_eq!(parse_spawned_child_id(text).as_deref(), Some("kid-7"));
    }

    #[test]
    fn parse_path_after_read_and_write() {
        assert_eq!(
            parse_path_after("please read file /tmp/a/b.txt now", "read file").as_deref(),
            Some("/tmp/a/b.txt")
        );
        assert_eq!(
            parse_path_after("ATTEMPT_WRITE write file /tmp/out.txt.", "write file").as_deref(),
            Some("/tmp/out.txt")
        );
        // Path riding inside seeded spawn-call JSON arguments.
        let json_args = r#"spawn_thread {"instructions":"read file /tmp/x.txt","child_of":["root"],"fresh_context":true}"#;
        assert_eq!(
            parse_path_after(json_args, "read file").as_deref(),
            Some("/tmp/x.txt")
        );
        assert_eq!(parse_path_after("no path here", "read file"), None);
    }

    struct UsageFakeProvider {
        usage: Option<Usage>,
        extra: Option<ProviderUsageExtra>,
        sink: Option<Arc<UsageExtraSink>>,
    }

    #[async_trait]
    impl ModelProvider for UsageFakeProvider {
        async fn list_models(
            &self,
        ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(vec![ModelEntry {
                model_id: "model-x".into(),
                display_name: "Model X".into(),
                context_window: 1000,
                max_output_tokens: None,
                supports_image_input: false,
            }])
        }

        async fn invoke_model(
            &self,
            _model_id: &str,
            _request: CompletionRequest,
        ) -> Result<ModelStream, CompletionError> {
            let usage = self.usage;
            let extra = self.extra.clone();
            let sink = self.sink.clone();
            let stream = async_stream::stream! {
                yield Ok(StreamChunk::Text("hello".into()));
                if usage.is_some() {
                    if let (Some(sink), Some(extra)) = (&sink, &extra) {
                        sink.push("model-x", extra.clone());
                    }
                }
                yield Ok(StreamChunk::Final(FinalResponse { usage }));
            };
            Ok(Box::pin(stream))
        }
    }

    fn counting(fake: UsageFakeProvider, db: crate::store::Db) -> CountingProvider {
        let sink = fake.sink.clone();
        CountingProvider {
            inner: Arc::new(fake),
            db,
            thread_id: "thread-u".into(),
            usage_sink: sink,
            is_worker: false,
        }
    }

    /// Simulate upstream flushing the completed turn: appends the assistant
    /// message, which persists any queued usage in the same transaction.
    async fn flush_assistant(db: &crate::store::Db) {
        use infinity_agent_core::message::InfinityMessage;
        use infinity_agent_core::traits::ConversationStore;
        use infinity_provider_protocol::message::{AssistantContent, Text};
        let conv = crate::store::SqliteConversationStore::new(db.clone());
        let tid = infinity_agent_core::ThreadId::from("thread-u".to_string());
        let _ = conv.ensure_root_thread(&tid).await;
        let assistant = InfinityMessage::Assistant {
            content: AssistantContent::Text(Text {
                text: "hello".into(),
            }),
        };
        conv.append_messages(&tid, vec![(assistant, "d-flush".into())])
            .await
            .expect("flush append");
    }

    fn empty_request() -> CompletionRequest {
        CompletionRequest {
            preamble: None,
            chat_history: vec![Message::user("hi")],
            tools: vec![],
            max_tokens: None,
            additional_params: None,
        }
    }

    #[tokio::test]
    async fn counting_provider_persists_final_usage_exactly() {
        use futures_util::StreamExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let db = crate::store::Db::open(&dir.path().join("t.db")).expect("open");
        let sink = Arc::new(UsageExtraSink::new());
        let fake = UsageFakeProvider {
            usage: Some(Usage {
                input_tokens: 120,
                output_tokens: 45,
                total_tokens: 165,
                cached_input_tokens: 30,
            }),
            extra: Some(ProviderUsageExtra {
                cache_write_tokens: Some(11),
                reasoning_tokens: Some(9),
                cost: Some(0.0123),
            }),
            sink: Some(sink),
        };
        let provider = counting(fake, db.clone());
        let mut stream = provider
            .invoke_model("model-x", empty_request())
            .await
            .expect("invoke");
        while stream.next().await.is_some() {}
        flush_assistant(&db).await;

        let totals = db.usage_totals().expect("totals");
        assert_eq!(totals.api_calls, 1);
        assert_eq!(totals.input_tokens, 120);
        assert_eq!(totals.output_tokens, 45);
        assert_eq!(totals.cache_read_tokens, 30);
        assert_eq!(totals.cache_write_tokens, 11);
        assert_eq!(totals.reasoning_tokens, 9);
        assert_eq!(totals.cost_usd, Some(0.0123));

        let by_model = db.usage_by_model().expect("by model");
        assert_eq!(by_model.len(), 1);
        assert_eq!(by_model[0].model, "model-x");
        assert_eq!(by_model[0].sessions, 1);
        assert_eq!(
            db.usage_for_thread("thread-u").expect("thread").api_calls,
            1
        );
    }

    #[tokio::test]
    async fn counting_provider_without_usage_records_nothing() {
        use futures_util::StreamExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let db = crate::store::Db::open(&dir.path().join("t.db")).expect("open");
        let fake = UsageFakeProvider {
            usage: None,
            extra: None,
            sink: None,
        };
        let provider = counting(fake, db.clone());
        let mut stream = provider
            .invoke_model("model-x", empty_request())
            .await
            .expect("invoke");
        let mut saw_text = false;
        while let Some(item) = stream.next().await {
            if matches!(item.expect("chunk"), StreamChunk::Text(_)) {
                saw_text = true;
            }
        }
        assert!(saw_text, "message stream unaffected");
        flush_assistant(&db).await;
        let totals = db.usage_totals().expect("totals");
        assert_eq!(totals.api_calls, 0);
        assert_eq!(totals.input_tokens, 0);
        assert_eq!(totals.cost_usd, None);
    }
}
