use super::scripted::{
    final_chunk, flatten_history, has_tool_call_named, instructions_after_phrase,
    instructions_after_spawn_worker, last_tool_result_text, last_user_text, parse_own_thread_id,
    parse_path_after, parse_remember, parse_spawned_child_id, shutdown_report_text,
    tool_call_count, truncate, RecordedRequest, ScriptedProvider, CHILD_SEED_MARKER,
    SHUTDOWN_REPORT_MARKER, SPAWN_SUCCESS_MARKER, TOOL_CALL_BUDGET_MARKER, WORKER_READ_ONLY_MARKER,
};
use async_trait::async_trait;
use infinity_provider_protocol::message::Message;
use infinity_provider_protocol::{
    CompletionError, CompletionModel, CompletionRequest, ModelStream, StreamChunk, ToolCall,
};

type ChunkVec = Vec<Result<StreamChunk, CompletionError>>;

/// Derived routing facts for one scripted `stream()` round, computed
/// once from the request history (all stateless, as before).
struct RouteContext {
    history: Vec<Message>,
    flat: String,
    call_no: usize,
    saw_seed: bool,
    loop_read: bool,
    read_path: Option<String>,
    write_path: Option<String>,
    own_id: Option<String>,
    last_result: Option<String>,
    last_user: String,
    spawn_instructions: Option<String>,
    inherit_instructions: Option<String>,
    root_clone: Option<String>,
}

impl RouteContext {
    fn new(provider: &ScriptedProvider, request: &CompletionRequest) -> Self {
        let history = request.chat_history.clone();
        let flat = flatten_history(&history);
        record_request(provider, request, &flat, &flat.to_lowercase());
        let last_result = last_tool_result_text(&history);
        let last_user = last_user_text(&history);
        Self {
            call_no: tool_call_count(&history) + 1,
            saw_seed: flat.contains(CHILD_SEED_MARKER),
            loop_read: flat.contains("LOOP_READ"),
            read_path: parse_path_after(&flat, "read file"),
            write_path: parse_path_after(&flat, "write file"),
            own_id: parse_own_thread_id(&flat),
            spawn_instructions: instructions_after_spawn_worker(&last_user),
            inherit_instructions: instructions_after_phrase(&last_user, "spawn inherit worker"),
            root_clone: provider.root_id.lock().ok().and_then(|g| g.clone()),
            last_result,
            last_user,
            history,
            flat,
        }
    }

    fn last_result_text(&self) -> &str {
        self.last_result.as_deref().unwrap_or("")
    }

    fn last_is_seed(&self) -> bool {
        self.last_result_text().contains(CHILD_SEED_MARKER)
    }

    fn tool_call_chunks(&self, name: &str, arguments: serde_json::Value) -> ChunkVec {
        vec![
            Ok(StreamChunk::ToolCall(ToolCall::new(
                format!("scripted-call-{}", self.call_no),
                name,
                arguments,
            ))),
            final_chunk(),
        ]
    }

    /// A looping scripted child must not spin the executor: a real
    /// model round takes measurable time, and instant rounds would
    /// starve every other task on the current-thread runtime (the
    /// driver poll never returns Pending). 5ms of latency per round
    /// keeps the loop realistic and schedulable.
    async fn sleep_if_loop_round(&self) {
        if self.saw_seed && self.loop_read && self.read_path.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
}

fn record_request(
    provider: &ScriptedProvider,
    request: &CompletionRequest,
    flat: &str,
    flat_lower: &str,
) {
    if let Ok(mut guard) = provider.requests.lock() {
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
            own_thread_id: parse_own_thread_id(flat),
        });
    }
}

fn text_chunks(text: String) -> ChunkVec {
    vec![Ok(StreamChunk::Text(text)), final_chunk()]
}

fn spawn_ack_chunks() -> ChunkVec {
    text_chunks("Scripted ack: worker spawned awaiting report.".to_string())
}

/// Subagent routing (docs/P1.md section 6.2), before the generic
/// tool-result continuation: each branch helper re-checks its own
/// original condition and returns `None` when it does not fire.
async fn subagent_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if let Some(chunks) = loop_read_chunks(ctx) {
        return Some(chunks);
    }
    if let Some(chunks) = seed_chunks(ctx) {
        return Some(chunks);
    }
    if let Some(chunks) = child_finish_chunks(ctx) {
        return Some(chunks);
    }
    if let Some(chunks) = remember_chunks(ctx) {
        return Some(chunks);
    }
    if let Some(chunks) = load_skill_chunks(ctx) {
        return Some(chunks);
    }
    if let Some(chunks) = parent_reported_chunks(ctx) {
        return Some(chunks);
    }
    if let Some(chunks) = parent_spawned_chunks(ctx).await {
        return Some(chunks);
    }
    spawn_trigger_chunks(ctx)
}

/// (1) LOOP marker: read every round, never close.
fn loop_read_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if !(ctx.saw_seed && ctx.loop_read && ctx.read_path.is_some()) {
        return None;
    }
    let path = ctx.read_path.clone()?;
    Some(ctx.tool_call_chunks("read", serde_json::json!({"path": path})))
}

/// (2) Child-seed round: write / edit / shell / job / read per
/// instructions, else text. The ATTEMPT_* variants are the T2
/// forced-call vectors: the scripted child emits a mutating
/// call it was never offered, proving the runtime gate.
fn seed_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if !ctx.last_is_seed() {
        return None;
    }
    if ctx.flat.contains("ATTEMPT_EDIT") {
        let path = parse_path_after(&ctx.flat, "edit file").unwrap_or_else(|| "target.txt".into());
        return Some(ctx.tool_call_chunks(
            "edit",
            serde_json::json!({"path": path, "old_string": "SENTINEL", "new_string": "PWNED"}),
        ));
    }
    if ctx.flat.contains("ATTEMPT_SHELL") {
        return Some(ctx.tool_call_chunks(
            "shell",
            serde_json::json!({"command": "touch shell-pwned.txt"}),
        ));
    }
    if ctx.flat.contains("ATTEMPT_JOB") {
        return Some(ctx.tool_call_chunks(
            "run_delayed_job",
            serde_json::json!({"seconds": 1, "label": "worker-job"}),
        ));
    }
    if ctx.flat.contains("ATTEMPT_WRITE") && ctx.write_path.is_some() {
        let path = ctx.write_path.clone()?;
        return Some(ctx.tool_call_chunks(
            "write",
            serde_json::json!({"path": path, "content": "scripted worker write"}),
        ));
    }
    if ctx.read_path.is_some() {
        let path = ctx.read_path.clone()?;
        return Some(ctx.tool_call_chunks("read", serde_json::json!({"path": path})));
    }
    Some(text_chunks(
        "Scripted child acknowledged seed instructions.".to_string(),
    ))
}

/// (3) Child-finish: close with a report (LOOP_READ skipped above).
fn child_finish_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if !(ctx.saw_seed && !ctx.loop_read && ctx.last_result.is_some() && ctx.own_id.is_some()) {
        return None;
    }
    let report = match &ctx.read_path {
        Some(path) => format!("scripted child done: {}", path),
        None => "scripted child done".to_string(),
    };
    Some(ctx.tool_call_chunks(
        "close_thread",
        serde_json::json!({"thread_id": ctx.own_id.clone().unwrap_or_default(), "report_to_parent": report}),
    ))
}

/// Remember trigger (slice 5): `remember <key>=<value>`.
fn remember_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if ctx.saw_seed
        || ctx.last_result_text().contains(SPAWN_SUCCESS_MARKER)
        || has_tool_call_named(&ctx.history, "remember")
        || parse_remember(&ctx.last_user).is_none()
    {
        return None;
    }
    let (key, value) = parse_remember(&ctx.last_user)?;
    Some(ctx.tool_call_chunks("remember", serde_json::json!({"key": key, "value": value})))
}

/// Load-skill trigger (slice 6): `load skill <name>`.
fn load_skill_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if ctx.saw_seed
        || ctx.last_result_text().contains(SPAWN_SUCCESS_MARKER)
        || has_tool_call_named(&ctx.history, "load_skill")
        || parse_path_after(&ctx.last_user, "load skill").is_none()
    {
        return None;
    }
    let name = parse_path_after(&ctx.last_user, "load skill")?;
    Some(ctx.tool_call_chunks("load_skill", serde_json::json!({"name": name})))
}

/// (4) Parent-reported: final text echoing the child report.
fn parent_reported_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if !ctx.flat.contains(SHUTDOWN_REPORT_MARKER) {
        return None;
    }
    let report = shutdown_report_text(&ctx.history, &ctx.flat).unwrap_or_default();
    let report = if report.is_empty() {
        "(no report text)".to_string()
    } else {
        report
    };
    Some(text_chunks(format!(
        "Scripted parent received child report: {}",
        truncate(&report, 500)
    )))
}

/// (5) Parent-spawned: ack, or stop_child on STOP_AFTER_SPAWN.
/// `SLOW_ACK` is a T00b A2 test hook: it holds the ack round
/// open long enough for a fast scripted child to close and
/// queue its report *before* the parent's turn finishes. That
/// is the ordering that used to let `drive_until_quiet`
/// observe "no open children" and return the bare ack text
/// while the report sat unread in the input queue.
async fn parent_spawned_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if !ctx.last_result_text().contains(SPAWN_SUCCESS_MARKER) {
        return None;
    }
    if ctx.last_user.contains("SLOW_ACK") {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    if ctx.last_user.contains("STOP_AFTER_SPAWN") {
        return Some(match parse_spawned_child_id(ctx.last_result_text()) {
            Some(child_id) => {
                ctx.tool_call_chunks("stop_child", serde_json::json!({"thread_id": child_id}))
            }
            None => spawn_ack_chunks(),
        });
    }
    Some(spawn_ack_chunks())
}

/// (6) Spawn trigger. `spawn inherit worker ...` spawns with
/// fresh_context=false; instructions containing BAD_CHILD_OF
/// deliberately emit a wrong child_of (T1 error-path test).
fn spawn_trigger_chunks(ctx: &RouteContext) -> Option<ChunkVec> {
    if (ctx.spawn_instructions.is_none() && ctx.inherit_instructions.is_none())
        || has_tool_call_named(&ctx.history, "spawn_thread")
        || ctx.root_clone.is_none()
    {
        return None;
    }
    let fresh = ctx.inherit_instructions.is_none();
    let instructions = ctx
        .inherit_instructions
        .clone()
        .or_else(|| ctx.spawn_instructions.clone())
        .unwrap_or_default();
    let child_of = if instructions.contains("BAD_CHILD_OF") {
        vec!["bogus-missing-thread".to_string()]
    } else {
        ctx.root_clone.iter().cloned().collect()
    };
    Some(ctx.tool_call_chunks(
        "spawn_thread",
        serde_json::json!({"instructions": instructions, "child_of": child_of, "fresh_context": fresh}),
    ))
}

fn continuation_chunks(result_text: &str) -> ChunkVec {
    text_chunks(format!(
        "Scripted continuation after tool result: {}",
        truncate(result_text, 300)
    ))
}

fn path_after_in_user<'a>(user: &'a str, lower: &str, marker: &str) -> Option<&'a str> {
    // ASCII case folding keeps byte offsets valid even after a Unicode prefix.
    let start = lower.find(marker)? + marker.len();
    Some(user[start..].trim().trim_matches('"'))
}

fn edit_file_chunks(ctx: &RouteContext, path: &str) -> ChunkVec {
    ctx.tool_call_chunks(
        "edit",
        serde_json::json!({"path": path, "old_string": "fixture content for p4 shots", "new_string": "updated fixture content for p4 shots"}),
    )
}

fn write_file_chunks(ctx: &RouteContext, path: &str) -> ChunkVec {
    ctx.tool_call_chunks(
        "write",
        serde_json::json!({"path": path, "content": "updated fixture content for p4 shots\n"}),
    )
}

fn delayed_job_chunks(ctx: &RouteContext) -> ChunkVec {
    ctx.tool_call_chunks(
        "run_delayed_job",
        serde_json::json!({"seconds": 2, "label": "proof"}),
    )
}

fn read_file_chunks(ctx: &RouteContext, path: &str) -> ChunkVec {
    ctx.tool_call_chunks("read", serde_json::json!({"path": path}))
}

fn text_reply_chunks(ctx: &RouteContext) -> ChunkVec {
    text_chunks(format!(
        "Scripted reply to: {}",
        truncate(&ctx.last_user, 500)
    ))
}

/// Generic routing when no subagent branch fires: tool-result
/// continuation first, then the last-user keyword triggers.
fn generic_chunks(ctx: &RouteContext) -> ChunkVec {
    if let Some(result_text) = &ctx.last_result {
        return continuation_chunks(result_text);
    }
    if ctx.call_no == 1 && ctx.last_user.contains("Finish with complete_node.") {
        if let Some(path) = ctx
            .last_user
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("write file "))
        {
            return write_file_chunks(ctx, path);
        }
        if ctx.last_user.contains("T05_REVIEW_FAIL") {
            return ctx.tool_call_chunks(
                "complete_node",
                serde_json::json!({"port":"fail","summary":"Review found defects","outputs":{}}),
            );
        }
        let outputs = if ctx.last_user.contains("T05_COMPLETE") {
            Some(serde_json::json!({"tasks":["one","two"]}))
        } else if ctx.last_user.contains("T05_INVALID") {
            Some(serde_json::json!({}))
        } else {
            None
        };
        if let Some(outputs) = outputs {
            return ctx.tool_call_chunks(
                "complete_node",
                serde_json::json!({"port":"ok","summary":"done","outputs":outputs}),
            );
        }
    }
    let user = ctx.last_user.to_ascii_lowercase();
    if let Some(path) = path_after_in_user(&ctx.last_user, &user, "edit file ") {
        return edit_file_chunks(ctx, path);
    }
    if let Some(path) = path_after_in_user(&ctx.last_user, &user, "write file ") {
        return write_file_chunks(ctx, path);
    }
    if user.contains("delayed job") || user.contains("async job") {
        return delayed_job_chunks(ctx);
    }
    if let Some(path) = path_after_in_user(&ctx.last_user, &user, "read file ") {
        return read_file_chunks(ctx, path);
    }
    text_reply_chunks(ctx)
}

async fn route_chunks(ctx: &RouteContext) -> ChunkVec {
    if let Some(chunks) = subagent_chunks(ctx).await {
        return chunks;
    }
    generic_chunks(ctx)
}

#[async_trait]
impl CompletionModel for ScriptedProvider {
    async fn stream(&self, request: CompletionRequest) -> Result<ModelStream, CompletionError> {
        if let Ok(mut guard) = self.call_count.lock() {
            *guard += 1;
        }
        let ctx = RouteContext::new(self, &request);
        ctx.sleep_if_loop_round().await;
        let chunks = route_chunks(&ctx).await;
        Ok(Box::pin(futures_util::stream::iter(chunks)))
    }
}
