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
use std::collections::HashMap;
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
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self {
            order: Vec::new(),
            providers: HashMap::new(),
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

pub struct DynamicModelSource {
    pub registry: Arc<ProviderRegistry>,
    pub selection: Arc<Mutex<ModelSelection>>,
}

#[async_trait(?Send)]
impl ModelSource for DynamicModelSource {
    async fn resolve(
        &self,
        _thread_id: &ThreadId<str>,
    ) -> Result<ResolvedModel, Box<dyn std::error::Error + Send + Sync>> {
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
            provider,
            model_id: entry.model_id,
            context_window: entry.context_window,
            supports_image_input: entry.supports_image_input,
        })
    }
}

/// Deterministic offline model for tests and manual P0 demos (`--fake`).
///
/// Behaviour by last user text:
/// * contains a tool result in history -> acknowledge continuation (this is
///   what a resumed turn sees after a delayed job delivers its result)
/// * contains "delayed job"             -> call `run_delayed_job`
/// * contains "read file <path>"        -> call `read`
/// * otherwise                          -> echo a scripted text reply
#[derive(Clone, Default)]
pub struct ScriptedProvider {
    pub call_count: Arc<Mutex<usize>>,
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

#[async_trait]
impl CompletionModel for ScriptedProvider {
    async fn stream(&self, request: CompletionRequest) -> Result<ModelStream, CompletionError> {
        if let Ok(mut guard) = self.call_count.lock() {
            *guard += 1;
        }
        let history = request.chat_history.clone();
        let chunks: Vec<Result<StreamChunk, CompletionError>> =
            if let Some(result_text) = last_tool_result_text(&history) {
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
    }
}
