use async_trait::async_trait;
use infinity_provider_protocol::message::{AssistantContent, Message, UserContent};
use infinity_provider_protocol::{
    CompletionError, CompletionModel, CompletionRequest, FinalResponse, ModelEntry, ModelProvider,
    ModelStream, StreamChunk, ToolCall, Usage,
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
            read_path.clone().map(|path| {
                vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "read",
                        serde_json::json!({"path": path}),
                    ))),
                    final_chunk(),
                ]
            })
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
                write_path.clone().map(|path| {
                    vec![
                        Ok(StreamChunk::ToolCall(ToolCall::new(
                            format!("scripted-call-{call_no}"),
                            "write",
                            serde_json::json!({"path": path, "content": "scripted worker write"}),
                        ))),
                        final_chunk(),
                    ]
                })
            } else if read_path.is_some() {
                read_path.clone().map(|path| {
                    vec![
                        Ok(StreamChunk::ToolCall(ToolCall::new(
                            format!("scripted-call-{call_no}"),
                            "read",
                            serde_json::json!({"path": path}),
                        ))),
                        final_chunk(),
                    ]
                })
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
                    serde_json::json!({"thread_id": own_id.clone().unwrap_or_default(), "report_to_parent": report}),
                ))),
                final_chunk(),
            ])
        } else if !saw_seed
            && !last_result_text.contains(SPAWN_SUCCESS_MARKER)
            && !has_tool_call_named(&history, "remember")
            && parse_remember(&last_user).is_some()
        {
            // Remember trigger (slice 5): `remember <key>=<value>`.
            parse_remember(&last_user).map(|(key, value)| {
                vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "remember",
                        serde_json::json!({"key": key, "value": value}),
                    ))),
                    final_chunk(),
                ]
            })
        } else if !saw_seed
            && !last_result_text.contains(SPAWN_SUCCESS_MARKER)
            && !has_tool_call_named(&history, "load_skill")
            && parse_path_after(&last_user, "load skill").is_some()
        {
            // Load-skill trigger (slice 6): `load skill <name>`.
            parse_path_after(&last_user, "load skill").map(|name| {
                vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "load_skill",
                        serde_json::json!({"name": name}),
                    ))),
                    final_chunk(),
                ]
            })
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
            // `SLOW_ACK` is a T00b A2 test hook: it holds the ack round
            // open long enough for a fast scripted child to close and
            // queue its report *before* the parent's turn finishes. That
            // is the ordering that used to let `drive_until_quiet`
            // observe "no open children" and return the bare ack text
            // while the report sat unread in the input queue.
            if last_user.contains("SLOW_ACK") {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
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
                root_clone.iter().cloned().collect()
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
            if user.contains("edit file ") {
                // F3: diff-producing tool for approval-over-diff captures.
                let path = user[user.find("edit file ").unwrap_or(0) + "edit file ".len()..]
                    .trim()
                    .trim_matches('"')
                    .to_string();
                vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "edit",
                        serde_json::json!({"path": path, "old_string": "fixture content for p4 shots", "new_string": "updated fixture content for p4 shots"}),
                    ))),
                    final_chunk(),
                ]
            } else if user.contains("write file ") {
                let path = user[user.find("write file ").unwrap_or(0) + "write file ".len()..]
                    .trim()
                    .trim_matches('"')
                    .to_string();
                vec![
                    Ok(StreamChunk::ToolCall(ToolCall::new(
                        format!("scripted-call-{call_no}"),
                        "write",
                        serde_json::json!({"path": path, "content": "updated fixture content for p4 shots\n"}),
                    ))),
                    final_chunk(),
                ]
            } else if user.contains("delayed job") || user.contains("async job") {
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
