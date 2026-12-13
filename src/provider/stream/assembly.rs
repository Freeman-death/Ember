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

fn tool_call_chunks(
    tools: BTreeMap<usize, ToolAccumulator>,
) -> Vec<Result<StreamChunk, CompletionError>> {
    let mut chunks = Vec::new();
    for (_idx, acc) in tools {
        // Validate every buffered argument string, including entries that
        // cannot become calls because their function name is absent.
        let arguments = if acc.arguments.is_empty() {
            serde_json::json!({})
        } else {
            match serde_json::from_str(&acc.arguments) {
                Ok(value) => value,
                Err(_) => {
                    return vec![Err(CompletionError::provider(
                        ErrorClass::Fatal,
                        "OpenRouter returned malformed tool arguments",
                    ))]
                }
            }
        };
        if acc.name.is_empty() {
            continue;
        }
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
    if chunks.iter().any(Result::is_err) {
        return chunks;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn finish(parts: &[(usize, &str)]) -> Vec<Result<StreamChunk, CompletionError>> {
        let mut acc = StreamAccumulator::new();
        for &(index, arguments) in parts {
            acc.apply(&json!({"choices":[{"delta":{"tool_calls":[{
                "index":index,"id":format!("id{index}"),
                "function":{"name":"read","arguments":arguments}
            }]}}]}));
        }
        assemble_final(acc, &Arc::new(UsageExtraSink::new()), "fixture")
    }

    #[test]
    fn truncated_arguments_at_eof_reject_entire_batch_without_disclosure(
    ) -> Result<(), &'static str> {
        for bad in [r#"{"path":"secret"#, "secret", " "] {
            let chunks = finish(&[(0, "{}"), (1, bad)]);
            let [Err(error)] = chunks.as_slice() else {
                return Err("expected only a provider error");
            };
            assert!(!error.to_string().contains("secret"));
        }
        Ok(())
    }

    #[test]
    fn malformed_unnamed_call_rejects_mixed_batch() -> Result<(), &'static str> {
        let mut acc = StreamAccumulator::new();
        acc.apply(&json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"id":"valid","function":{"name":"read","arguments":"{}"}},
            {"index":1,"id":"unnamed","function":{"arguments":"{\"path\":"}}
        ]}}]}));
        let chunks = assemble_final(acc, &Arc::new(UsageExtraSink::new()), "fixture");
        let [Err(error)] = chunks.as_slice() else {
            return Err("expected only a sanitized provider error");
        };
        assert!(error.to_string().contains("malformed tool arguments"));
        assert!(!error.to_string().contains("path"));
        Ok(())
    }

    #[test]
    fn split_and_empty_arguments_preserve_call_order() -> Result<(), &'static str> {
        let chunks = finish(&[(2, "{}"), (0, r#"{"path":"#), (1, ""), (0, r#""abc"}"#)]);
        let [Ok(StreamChunk::ToolCall(a)), Ok(StreamChunk::ToolCall(b)), Ok(StreamChunk::ToolCall(c)), Ok(StreamChunk::Final(_))] =
            chunks.as_slice()
        else {
            return Err("expected three calls and final");
        };
        assert_eq!(a.id, "id0");
        assert_eq!(a.function.arguments, json!({"path":"abc"}));
        assert_eq!(b.function.arguments, json!({}));
        assert_eq!(c.function.arguments, json!({}));

        Ok(())
    }
}
