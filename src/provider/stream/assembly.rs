use super::accumulator::{StreamAccumulator, ToolAccumulator};
use super::sse::SseParser;
use crate::provider::{ProviderUsageExtra, UsageExtraSink};
use infinity_provider_protocol::{
    CompletionError, ErrorClass, FinalResponse, ModelStream, StreamChunk, ToolCall,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

pub(crate) fn classify_status(status: reqwest::StatusCode, body: &str) -> CompletionError {
    let msg = format!("OpenRouter HTTP {status}: {}", truncate(body, 400));
    let lower = body.to_lowercase();
    if status.as_u16() == 429 {
        CompletionError::provider(ErrorClass::Throttled, msg)
    } else if status.as_u16() >= 500 {
        CompletionError::provider(ErrorClass::Transient, msg)
    } else if status.as_u16() == 400
        && (lower.contains("context") || lower.contains("too long") || lower.contains("max tokens"))
    {
        CompletionError::provider(ErrorClass::ContextOverflow, msg)
    } else {
        CompletionError::provider(ErrorClass::Fatal, msg)
    }
}

fn tool_call_arguments(acc: &ToolAccumulator) -> serde_json::Value {
    if acc.arguments.trim().is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(&acc.arguments).unwrap_or(serde_json::json!({}))
    }
}

fn tool_call_chunks(
    tools: BTreeMap<usize, ToolAccumulator>,
) -> Vec<Result<StreamChunk, CompletionError>> {
    let mut chunks = Vec::new();
    for (_idx, acc) in tools {
        if acc.name.is_empty() {
            continue;
        }
        let arguments = tool_call_arguments(&acc);
        chunks.push(Ok(StreamChunk::ToolCall(ToolCall::new(
            if acc.id.is_empty() {
                format!("call_{}", uuid::Uuid::new_v4().simple())
            } else {
                acc.id
            },
            acc.name,
            arguments,
        ))));
    }
    chunks
}

fn push_usage_extra(
    usage_sink: &Arc<UsageExtraSink>,
    model_id: &str,
    parsed_usage: &Option<super::accumulator::ParsedUsage>,
) {
    if let Some(p) = parsed_usage {
        usage_sink.push(
            model_id,
            ProviderUsageExtra {
                input_tokens: p.input_tokens,
                output_tokens: p.output_tokens,
                total_tokens: p.total_tokens,
                cache_read_tokens: p.cache_read_tokens,
                cache_write_tokens: p.cache_write_tokens,
                reasoning_tokens: p.reasoning_tokens,
                cost: p.cost,
            },
        );
    }
}

/// Final assembly, in the original yield order: accumulated tool
/// calls, then the usage-extra sink push, then `Final`.
pub(crate) fn assemble_final(
    acc: StreamAccumulator,
    usage_sink: &Arc<UsageExtraSink>,
    model_id: &str,
) -> Vec<Result<StreamChunk, CompletionError>> {
    let StreamAccumulator {
        tools,
        usage,
        parsed_usage,
    } = acc;
    let mut chunks = tool_call_chunks(tools);
    push_usage_extra(usage_sink, model_id, &parsed_usage);
    chunks.push(Ok(StreamChunk::Final(FinalResponse { usage })));
    chunks
}

/// Drive one successful chat-completions response to completion:
/// SSE-parse each HTTP chunk, accumulate it, yield delta chunks as
/// they arrive, and finish with `assemble_final`.
pub(crate) fn drive_sse_stream(
    mut resp: reqwest::Response,
    usage_sink: Arc<UsageExtraSink>,
    model_id: String,
) -> ModelStream {
    let stream = async_stream::stream! {
        let mut parser = SseParser::new();
        let mut acc = StreamAccumulator::new();
        loop {
            let chunk = match resp.chunk().await {
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(e) => {
                    yield Err(CompletionError::provider(
                        ErrorClass::Transient,
                        format!("OpenRouter stream read failed: {e}"),
                    ));
                    return;
                }
            };
            let values = match parser.push(&chunk) {
                Ok(values) => values,
                Err(error) => { yield Err(error); return; }
            };
            for value in values {
                for item in acc.apply(&value) {
                    yield item;
                }
            }
        }
        if let Err(error) = parser.finish() {
            yield Err(error);
            return;
        }
        for item in assemble_final(acc, &usage_sink, &model_id) {
            yield item;
        }
    };
    Box::pin(stream)
}
