use super::scripted::{
    final_chunk, flatten_history, has_tool_call_named, instructions_after_phrase,
    instructions_after_spawn_worker, last_tool_result_text, last_user_text, parse_own_thread_id,
    parse_path_after, parse_remember, parse_spawned_child_id, shutdown_report_text,
    tool_call_count, truncate, RecordedRequest, ScriptedProvider, CHILD_SEED_MARKER,
    SHUTDOWN_REPORT_MARKER, SPAWN_SUCCESS_MARKER, TOOL_CALL_BUDGET_MARKER, WORKER_READ_ONLY_MARKER,
};
use async_trait::async_trait;
use infinity_provider_protocol::{
    CompletionError, CompletionModel, CompletionRequest, FinalResponse, ModelStream, StreamChunk,
    ToolCall, Usage,
};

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
