use async_trait::async_trait;
use infinity_provider_protocol::message::{AssistantContent, Message, UserContent};
use infinity_provider_protocol::{
    CompletionError, CompletionModel, CompletionRequest, FinalResponse, ModelEntry, ModelProvider,
    ModelStream, StreamChunk, Usage,
};
use std::sync::{Arc, Mutex};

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
/// * contains "edit file <path>"        -> call `edit` (F3: diff-producing
///   approval for the p4-shots S3 capture; old/new are the fixture's
///   known contents, denied in the harness so it normally never lands)
/// * contains "write file <path>"       -> call `write` (F3, same)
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

pub(super) fn last_tool_result_text(history: &[Message]) -> Option<String> {
    for msg in history.iter().rev() {
        if let Message::User { content } = msg {
            for part in content.iter().rev() {
                if matches!(part, UserContent::Text(_)) {
                    return None;
                }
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

pub(super) fn last_user_text(history: &[Message]) -> String {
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

pub(super) fn tool_call_count(history: &[Message]) -> usize {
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

pub(super) fn has_tool_call_named(history: &[Message], name: &str) -> bool {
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
pub(super) fn flatten_history(history: &[Message]) -> String {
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
pub(super) fn parse_own_thread_id(text: &str) -> Option<String> {
    parse_id_after(text, "Your thread ID is")
}

/// Child id from spawned-success wording `... has ID: <id>.`
pub(super) fn parse_spawned_child_id(text: &str) -> Option<String> {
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
pub(super) fn parse_path_after(text: &str, marker: &str) -> Option<String> {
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
pub(super) fn instructions_after_spawn_worker(text: &str) -> Option<String> {
    instructions_after_phrase(text, "spawn worker")
}

/// Text after a literal phrase in the last user text, trimmed.
pub(super) fn instructions_after_phrase(text: &str, phrase: &str) -> Option<String> {
    let pos = find_ascii_case_insensitive(text, phrase)?;
    Some(text[pos + phrase.len()..].trim().to_string())
}

/// Parse `remember <key>=<value>` from user text.
pub(super) fn parse_remember(text: &str) -> Option<(String, String)> {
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
pub(super) fn shutdown_report_text(history: &[Message], flat: &str) -> Option<String> {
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

pub(super) fn final_chunk() -> Result<StreamChunk, CompletionError> {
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

pub(super) fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}
