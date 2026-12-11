use async_trait::async_trait;
use infinity_agent_core::system::{ModelSource, ResolvedModel};
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::ModelProvider;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::usage::{CountingProvider, UsageExtraSink};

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
