use infinity_provider_protocol::{CompletionError, StreamChunk, Usage};
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct ToolAccumulator {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

/// Provider-reported usage parsed from one streamed chunk's `usage` object.
/// Every field is `Option`: a field the provider did not report stays
/// `None` (stored as SQL NULL downstream) — never estimated. Returns
/// `None` when the chunk carries no (non-null) `usage` object.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cost: Option<f64>,
}

pub fn parse_usage_chunk(value: &serde_json::Value) -> Option<ParsedUsage> {
    let u = value.get("usage")?;
    if u.is_null() {
        return None;
    }
    let num = |v: &serde_json::Value| v.as_u64();
    let details = u.get("prompt_tokens_details");
    let cache_write = details
        .and_then(|d| d.get("cache_write_tokens"))
        .or_else(|| details.and_then(|d| d.get("cache_creation_tokens")));
    Some(ParsedUsage {
        input_tokens: u.get("prompt_tokens").and_then(num),
        output_tokens: u.get("completion_tokens").and_then(num),
        total_tokens: u.get("total_tokens").and_then(num),
        cache_read_tokens: details.and_then(|d| d.get("cached_tokens")).and_then(num),
        cache_write_tokens: cache_write.and_then(num),
        reasoning_tokens: u
            .get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(num),
        cost: u
            .get("cost")
            .or_else(|| u.get("total_cost"))
            .and_then(|v| v.as_f64()),
    })
}

/// Accumulates one streamed completion: the latest provider usage
/// (upstream `Usage` plus the Option-fidelity `ParsedUsage`) and the
/// in-flight tool calls keyed by their delta `index`.
#[derive(Default)]
pub(crate) struct StreamAccumulator {
    pub(crate) tools: BTreeMap<usize, ToolAccumulator>,
    pub(crate) usage: Option<Usage>,
    pub(crate) parsed_usage: Option<ParsedUsage>,
}

impl StreamAccumulator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Fold one parsed SSE payload in; returns the chunks to yield
    /// for it now (text/reasoning deltas, in wire order).
    pub(crate) fn apply(
        &mut self,
        value: &serde_json::Value,
    ) -> Vec<Result<StreamChunk, CompletionError>> {
        self.apply_usage(value);
        let mut chunks = Vec::new();
        let Some(choices) = value.get("choices").and_then(|c| c.as_array()) else {
            return chunks;
        };
        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                chunks.extend(self.apply_delta(delta));
            }
        }
        chunks
    }

    fn apply_usage(&mut self, value: &serde_json::Value) {
        if let Some(p) = parse_usage_chunk(value) {
            // Upstream Usage is non-optional u64s, so missing
            // fields default to 0 HERE — but the authoritative
            // Option-fidelity record is `parsed_usage`, pushed
            // to the sink during final assembly. CountingProvider
            // prefers the sink entry, so unreported fields persist
            // as NULL, never as these placeholder zeros.
            self.usage = Some(Usage {
                input_tokens: p.input_tokens.unwrap_or(0),
                output_tokens: p.output_tokens.unwrap_or(0),
                total_tokens: p.total_tokens.unwrap_or(0),
                cached_input_tokens: p.cache_read_tokens.unwrap_or(0),
            });
            self.parsed_usage = Some(p);
        }
    }

    fn apply_delta(
        &mut self,
        delta: &serde_json::Value,
    ) -> Vec<Result<StreamChunk, CompletionError>> {
        let mut chunks = Vec::new();
        if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
            if !text.is_empty() {
                chunks.push(Ok(StreamChunk::Text(text.to_string())));
            }
        }
        if let Some(reasoning) = delta
            .get("reasoning")
            .and_then(|r| r.as_str())
            .filter(|s| !s.is_empty())
        {
            chunks.push(Ok(StreamChunk::ReasoningDelta {
                id: None,
                text: reasoning.to_string(),
            }));
        }
        self.absorb_tool_calls(delta);
        chunks
    }

    fn absorb_tool_calls(&mut self, delta: &serde_json::Value) {
        if let Some(calls) = delta.get("tool_calls").and_then(|c| c.as_array()) {
            for call in calls {
                self.absorb_tool_call(call);
            }
        }
    }

    fn absorb_tool_call(&mut self, call: &serde_json::Value) {
        let idx = call.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let acc = self.tools.entry(idx).or_default();
        if let Some(id) = call.get("id").and_then(|v| v.as_str()) {
            if !id.is_empty() {
                acc.id = id.to_string();
            }
        }
        if let Some(func) = call.get("function") {
            if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                if !name.is_empty() {
                    acc.name = name.to_string();
                }
            }
            if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                acc.arguments.push_str(args);
            }
        }
    }
}
