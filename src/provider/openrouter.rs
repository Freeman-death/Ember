//! OpenRouter provider: implements Infinity's `ModelProvider` trait directly
//! against the OpenRouter Chat Completions API (SSE streaming, tool calls,
//! usage reporting). This is Ember's provider seam — a future provider
//! implements the same trait and registers alongside this one.

use super::{ProviderUsageExtra, UsageExtraSink};
use async_trait::async_trait;
use infinity_provider_protocol::message::{AssistantContent, Message, UserContent};
use infinity_provider_protocol::{
    CompletionError, CompletionRequest, ErrorClass, FinalResponse, ModelEntry, ModelProvider,
    ModelStream, StreamChunk, ToolCall, Usage,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const API_BASE: &str = "https://openrouter.ai/api/v1";

pub struct OpenRouterProvider {
    api_key: Option<String>,
    client: reqwest::Client,
    catalog_cache: Mutex<Option<Vec<ModelEntry>>>,
    usage_sink: Arc<UsageExtraSink>,
}

impl OpenRouterProvider {
    pub fn new(api_key: Option<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .unwrap_or_default();
        Self {
            api_key,
            client,
            catalog_cache: Mutex::new(None),
            usage_sink: Arc::new(UsageExtraSink::new()),
        }
    }

    /// Sink receiving per-call usage extras (cache-write/reasoning/cost)
    /// parsed from streaming usage chunks. Register it with the
    /// `ProviderRegistry` (`register_usage_sink`) so `CountingProvider`
    /// can pair extras with the calls that produced them.
    pub fn usage_sink(&self) -> Arc<UsageExtraSink> {
        self.usage_sink.clone()
    }

    pub fn has_key(&self) -> bool {
        self.api_key
            .as_deref()
            .map(|k| !k.is_empty())
            .unwrap_or(false)
    }

    fn headers(&self) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        if let Some(k) = &self.api_key {
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&format!("Bearer {k}")) {
                h.insert(reqwest::header::AUTHORIZATION, v);
            }
        }
        h.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        h.insert(
            "X-Title",
            reqwest::header::HeaderValue::from_static("Ember"),
        );
        h
    }

    async fn fetch_catalog(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        let resp = self
            .client
            .get(format!("{API_BASE}/models"))
            .headers(self.headers())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "OpenRouter models list failed ({status}): {}",
                truncate(&body, 300)
            )
            .into());
        }
        let value: serde_json::Value = resp.json().await?;
        let entries = parse_catalog(&value);
        if let Ok(mut guard) = self.catalog_cache.lock() {
            *guard = Some(entries.clone());
        }
        Ok(entries)
    }

    pub async fn catalog_cached(&self) -> Option<Vec<ModelEntry>> {
        if let Ok(guard) = self.catalog_cache.lock() {
            if let Some(v) = guard.clone() {
                return Some(v);
            }
        }
        self.fetch_catalog().await.ok()
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

/// Parse OpenRouter `/models` JSON into Infinity `ModelEntry`s, keeping only
/// tool-capable models (Ember is a coding agent; non-tool models are noise
/// in the picker). Falls back to all models if the filter yields nothing.
pub fn parse_catalog(value: &serde_json::Value) -> Vec<ModelEntry> {
    let mut all = Vec::new();
    let mut tool_capable = Vec::new();
    let Some(data) = value.get("data").and_then(|d| d.as_array()) else {
        return all;
    };
    for m in data {
        let Some(id) = m.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let name = m
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(id)
            .to_string();
        let context_window = m
            .get("context_length")
            .and_then(|v| v.as_u64())
            .unwrap_or(128_000) as usize;
        let max_output = m
            .get("top_provider")
            .and_then(|t| t.get("max_completion_tokens"))
            .and_then(|v| v.as_u64());
        let supports_image = m
            .get("architecture")
            .and_then(|a| a.get("input_modalities"))
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().any(|x| x.as_str() == Some("image")))
            .unwrap_or(false);
        let entry = ModelEntry {
            model_id: id.to_string(),
            display_name: format!("{name} ({id})"),
            context_window,
            max_output_tokens: max_output,
            supports_image_input: supports_image,
        };
        let is_tools = m
            .get("supported_parameters")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().any(|x| x.as_str() == Some("tools")))
            .unwrap_or(false);
        all.push(entry.clone());
        if is_tools {
            tool_capable.push(entry);
        }
    }
    if tool_capable.is_empty() {
        all
    } else {
        tool_capable
    }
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

fn classify_status(status: reqwest::StatusCode, body: &str) -> CompletionError {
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

/// Convert one Infinity message into one or more OpenAI-style messages.
fn message_to_openai(msg: &Message) -> Vec<serde_json::Value> {
    match msg {
        Message::User { content } => {
            let mut out = Vec::new();
            let mut text_parts: Vec<String> = Vec::new();
            for part in content {
                match part {
                    UserContent::Text(t) => text_parts.push(t.text.clone()),
                    UserContent::ToolResult(tr) => {
                        if !text_parts.is_empty() {
                            out.push(serde_json::json!({
                                "role": "user",
                                "content": text_parts.join("\n"),
                            }));
                            text_parts.clear();
                        }
                        let text: Vec<String> = tr
                            .content
                            .iter()
                            .map(|c| match c {
                                infinity_provider_protocol::message::ToolResultContent::Text(t) => {
                                    t.text.clone()
                                }
                                infinity_provider_protocol::message::ToolResultContent::Image(
                                    _,
                                ) => "[image tool result]".into(),
                            })
                            .collect();
                        out.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": tr.id,
                            "content": text.join("\n"),
                        }));
                    }
                    UserContent::Image(_) => text_parts.push("[image omitted by Ember v1]".into()),
                }
            }
            if !text_parts.is_empty() {
                out.push(serde_json::json!({
                    "role": "user",
                    "content": text_parts.join("\n"),
                }));
            }
            if out.is_empty() {
                out.push(serde_json::json!({"role": "user", "content": ""}));
            }
            out
        }
        Message::Assistant { content } => {
            let mut text = String::new();
            let mut tool_calls = Vec::new();
            for part in content {
                match part {
                    AssistantContent::Text(t) => text.push_str(&t.text),
                    AssistantContent::ToolCall(tc) => {
                        tool_calls.push(serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.function.name,
                                "arguments": serde_json::to_string(&tc.function.arguments).unwrap_or_else(|_| "{}".into()),
                            },
                        }));
                    }
                    AssistantContent::Reasoning(_) => {
                        // Reasoning blocks are not replayed to OpenRouter in v1.
                    }
                }
            }
            let mut value = serde_json::json!({
                "role": "assistant",
                "content": if text.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(text) },
            });
            if !tool_calls.is_empty() {
                value["tool_calls"] = serde_json::Value::Array(tool_calls);
            }
            vec![value]
        }
    }
}

pub fn request_to_openai_body(model_id: &str, request: &CompletionRequest) -> serde_json::Value {
    let mut messages = Vec::new();
    if let Some(preamble) = &request.preamble {
        if !preamble.is_empty() {
            messages.push(serde_json::json!({"role": "system", "content": preamble}));
        }
    }
    for msg in &request.chat_history {
        messages.extend(message_to_openai(msg));
    }
    let tools: Vec<serde_json::Value> = request
        .tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                },
            })
        })
        .collect();
    let mut body = serde_json::json!({
        "model": model_id,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if !tools.is_empty() {
        body["tools"] = serde_json::Value::Array(tools);
    }
    if let Some(max_tokens) = request.max_tokens {
        body["max_tokens"] = serde_json::json!(max_tokens);
    }
    if let Some(extra) = &request.additional_params {
        if let (Some(obj), Some(extra_obj)) = (body.as_object_mut(), extra.as_object()) {
            for (k, v) in extra_obj {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    body
}

#[derive(Default)]
struct ToolAccumulator {
    id: String,
    name: String,
    arguments: String,
}

#[async_trait]
impl ModelProvider for OpenRouterProvider {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        if let Ok(guard) = self.catalog_cache.lock() {
            if let Some(cached) = guard.clone() {
                return Ok(cached);
            }
        }
        self.fetch_catalog().await
    }

    async fn invoke_model(
        &self,
        model_id: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        // Cloned client/headers/model move into the stream; the stream itself
        // performs the HTTP request so errors surface as stream items.
        let client = self.client.clone();
        let headers = self.headers();
        let model_id = model_id.to_string();
        let usage_sink = self.usage_sink.clone();
        let body = request_to_openai_body(&model_id, &request);
        let stream = async_stream::stream! {
            let resp_result = client
                .post(format!("{API_BASE}/chat/completions"))
                .headers(headers)
                .json(&body)
                .send()
                .await;
            let mut resp = match resp_result {
                Ok(r) => r,
                Err(e) => {
                    let class = if e.is_timeout() || e.is_connect() {
                        ErrorClass::Transient
                    } else {
                        ErrorClass::Fatal
                    };
                    yield Err(CompletionError::provider(class, format!("OpenRouter request failed: {e}")));
                    return;
                }
            };
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                yield Err(classify_status(status, &text));
                return;
            }
            let mut tools: BTreeMap<usize, ToolAccumulator> = BTreeMap::new();
            let mut usage: Option<Usage> = None;
            let mut parsed_usage: Option<ParsedUsage> = None;
            let mut buffer = String::new();
            loop {
                let chunk = match resp.chunk().await {
                    Ok(Some(c)) => c,
                    Ok(None) => break,
                    Err(e) => {
                        yield Err(CompletionError::provider(ErrorClass::Transient, format!("OpenRouter stream read failed: {e}")));
                        return;
                    }
                };
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(idx) = buffer.find('\n') {
                    let line: String = buffer.drain(..=idx).collect::<String>().trim().to_string();
                    if line.is_empty() || line.starts_with(':') {
                        continue;
                    }
                    let Some(data) = line.strip_prefix("data:") else { continue };
                    let data = data.trim();
                    if data == "[DONE]" {
                        continue;
                    }
                    let value: serde_json::Value = match serde_json::from_str(data) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if let Some(p) = parse_usage_chunk(&value) {
                        usage = Some(Usage {
                            input_tokens: p.input_tokens.unwrap_or(0),
                            output_tokens: p.output_tokens.unwrap_or(0),
                            total_tokens: p.total_tokens.unwrap_or(0),
                            cached_input_tokens: p.cache_read_tokens.unwrap_or(0),
                        });
                        parsed_usage = Some(p);
                    }
                    let Some(choices) = value.get("choices").and_then(|c| c.as_array()) else { continue };
                    for choice in choices {
                        let Some(delta) = choice.get("delta") else { continue };
                        if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
                            if !text.is_empty() {
                                yield Ok(StreamChunk::Text(text.to_string()));
                            }
                        }
                        if let Some(reasoning) = delta
                            .get("reasoning")
                            .and_then(|r| r.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            yield Ok(StreamChunk::ReasoningDelta { id: None, text: reasoning.to_string() });
                        }
                        if let Some(calls) = delta.get("tool_calls").and_then(|c| c.as_array()) {
                            for call in calls {
                                let idx = call.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                                let acc = tools.entry(idx).or_default();
                                if let Some(id) = call.get("id").and_then(|v| v.as_str()) {
                                    if !id.is_empty() { acc.id = id.to_string(); }
                                }
                                if let Some(func) = call.get("function") {
                                    if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                                        if !name.is_empty() { acc.name = name.to_string(); }
                                    }
                                    if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                                        acc.arguments.push_str(args);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            for (_idx, acc) in tools.into_iter() {
                if acc.name.is_empty() { continue; }
                let arguments: serde_json::Value = if acc.arguments.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    serde_json::from_str(&acc.arguments).unwrap_or(serde_json::json!({}))
                };
                yield Ok(StreamChunk::ToolCall(ToolCall::new(
                    if acc.id.is_empty() { format!("call_{}", uuid::Uuid::new_v4().simple()) } else { acc.id },
                    acc.name,
                    arguments,
                )));
            }
            if let Some(p) = &parsed_usage {
                usage_sink.push(
                    &model_id,
                    ProviderUsageExtra {
                        cache_write_tokens: p.cache_write_tokens,
                        reasoning_tokens: p.reasoning_tokens,
                        cost: p.cost,
                    },
                );
            }
            yield Ok(StreamChunk::Final(FinalResponse { usage }));
        };
        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinity_provider_protocol::message::{AssistantContent, ToolCall as TC, UserContent};

    #[test]
    fn catalog_filters_tool_capable() {
        let v = serde_json::json!({"data": [
            {"id":"a/no-tools","name":"No Tools","context_length":8000,"supported_parameters":[]},
            {"id":"b/tools","name":"Tools","context_length":200000,"supported_parameters":["tools","tool_choice"]},
        ]});
        let cat = parse_catalog(&v);
        assert_eq!(cat.len(), 1);
        assert_eq!(cat[0].model_id, "b/tools");
        assert_eq!(cat[0].context_window, 200_000);
    }

    #[test]
    fn body_conversion_includes_tool_result_and_calls() {
        let req = CompletionRequest {
            preamble: Some("sys".into()),
            chat_history: vec![
                Message::User {
                    content: vec![UserContent::text("hi")],
                },
                Message::Assistant {
                    content: vec![AssistantContent::ToolCall(TC::new(
                        "c1",
                        "read",
                        serde_json::json!({"path":"x"}),
                    ))],
                },
                Message::User {
                    content: vec![UserContent::ToolResult(
                        infinity_provider_protocol::message::ToolResult {
                            id: "c1".into(),
                            call_id: None,
                            content: vec![
                                infinity_provider_protocol::message::ToolResultContent::text(
                                    "file body",
                                ),
                            ],
                        },
                    )],
                },
            ],
            tools: vec![],
            max_tokens: None,
            additional_params: None,
        };
        let body = request_to_openai_body("some/model", &req);
        let msgs = body["messages"].as_array().expect("messages");
        assert_eq!(msgs.len(), 4); // system, user, assistant(toolcall), tool
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "c1");
        assert_eq!(msgs[2]["tool_calls"][0]["function"]["name"], "read");
    }

    #[test]
    fn parse_usage_chunk_full_fixture() {
        let v = serde_json::json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 120,
                "completion_tokens": 45,
                "total_tokens": 165,
                "prompt_tokens_details": {"cached_tokens": 30, "cache_write_tokens": 11},
                "completion_tokens_details": {"reasoning_tokens": 9},
                "cost": 0.0123
            }
        });
        let p = parse_usage_chunk(&v).expect("parsed");
        assert_eq!(p.input_tokens, Some(120));
        assert_eq!(p.output_tokens, Some(45));
        assert_eq!(p.total_tokens, Some(165));
        assert_eq!(p.cache_read_tokens, Some(30));
        assert_eq!(p.cache_write_tokens, Some(11));
        assert_eq!(p.reasoning_tokens, Some(9));
        assert_eq!(p.cost, Some(0.0123));
    }

    #[test]
    fn parse_usage_chunk_absent_and_null() {
        let no_usage = serde_json::json!({"choices": [{"delta": {"content": "x"}}]});
        assert_eq!(parse_usage_chunk(&no_usage), None);
        let null_usage = serde_json::json!({"choices": [], "usage": null});
        assert_eq!(parse_usage_chunk(&null_usage), None);
    }

    #[test]
    fn parse_usage_chunk_partial_fields_stay_absent() {
        let v = serde_json::json!({
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        });
        let p = parse_usage_chunk(&v).expect("parsed");
        assert_eq!(p.input_tokens, Some(10));
        assert_eq!(p.cache_read_tokens, None);
        assert_eq!(p.cache_write_tokens, None);
        assert_eq!(p.reasoning_tokens, None);
        assert_eq!(p.cost, None);
    }
}
