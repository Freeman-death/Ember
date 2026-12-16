use async_trait::async_trait;
use infinity_agent_core::system::{ModelSource, ResolvedModel};
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::{
    CompletionError, CompletionRequest, ErrorClass, ModelEntry, ModelProvider, ModelStream,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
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
    pub role_model: Option<String>,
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
        let selected = models
            .iter()
            .find(|m| Some(m.model_id.as_str()) == wanted.as_deref());
        let entry = if self.role_model.is_some() && wanted == self.role_model {
            selected.ok_or("unknown main role model")?
        } else {
            selected
                .or_else(|| models.first())
                .ok_or("provider catalog is empty")?
        }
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

/// One immutable model selection per workflow attempt. Resolve the catalog
/// once before launch. A role typo must never silently select another model.
pub(crate) struct WorkflowModel {
    limits: Arc<RoleLimits>,
    provider: Arc<dyn ModelProvider>,
    entry: infinity_provider_protocol::ModelEntry,
    sink: Option<Arc<UsageExtraSink>>,
    db: crate::store::Db,
}

impl WorkflowModel {
    pub(crate) async fn pin(
        registry: &ProviderRegistry,
        selection: ModelSelection,
        db: crate::store::Db,
        budgets: &str,
    ) -> Result<Self, &'static str> {
        let limits: RoleLimits =
            serde_json::from_str(budgets).map_err(|_| "invalid role limits")?;
        if limits.cost < 0.0 {
            return Err("invalid role cost limit");
        }
        let provider = registry
            .get(&selection.provider_id)
            .ok_or("unknown workflow provider")?;
        let models = provider
            .list_models()
            .await
            .map_err(|_| "workflow model catalog unavailable")?;
        let entry = models
            .into_iter()
            .find(|model| {
                selection
                    .model_id
                    .as_ref()
                    .is_none_or(|id| id == &model.model_id)
            })
            .ok_or("unknown workflow model")?;
        Ok(Self {
            limits: Arc::new(limits),
            provider,
            entry,
            sink: registry.usage_sink(&selection.provider_id),
            db,
        })
    }
}

#[async_trait(?Send)]
impl ModelSource for WorkflowModel {
    async fn resolve(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<ResolvedModel, Box<dyn std::error::Error + Send + Sync>> {
        let id = thread_id.as_str();
        if self.db.is_workflow_thread(id)? && !self.db.agent_active(id) {
            return Err("inactive workflow attempt".into());
        }
        let calls = self.limits.calls.load(Ordering::Relaxed);
        if calls > 0 && (self.limits.tokens > 0 || self.limits.cost > 0.0) {
            self.limits.check_usage(&self.db, id, calls)?;
        }
        if self.limits.exhausted(calls) {
            return Err("workflow model budget exhausted".into());
        }
        Ok(ResolvedModel {
            provider: Arc::new(WorkflowProvider {
                limits: self.limits.clone(),
                inner: CountingProvider {
                    inner: self.provider.clone(),
                    db: self.db.clone(),
                    thread_id: id.to_owned(),
                    usage_sink: self.sink.clone(),
                    is_worker: false,
                },
            }),
            model_id: self.entry.model_id.clone(),
            context_window: self.entry.context_window,
            supports_image_input: self.entry.supports_image_input,
        })
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct RoleLimits {
    #[serde(skip)]
    calls: AtomicU64,
    rounds: u64,
    tokens: u64,
    cost: f64,
}

impl RoleLimits {
    fn exhausted(&self, calls: u64) -> bool {
        self.rounds > 0 && calls >= self.rounds
    }

    fn check_usage(
        &self,
        db: &crate::store::Db,
        id: &str,
        rounds: u64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // An unreported round cannot be treated as a zero-cost call.
        let (token_rows, tokens, cost_rows, cost): (i64, i64, i64, f64) = db.lock()?.query_row(
            "SELECT COUNT(input_tokens+output_tokens), COALESCE(SUM(input_tokens+output_tokens),0),
                    COUNT(cost_usd), COALESCE(SUM(cost_usd),0)
             FROM message_usage WHERE thread_id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        if self.tokens > 0
            && (u64::try_from(token_rows)? < rounds || u64::try_from(tokens)? >= self.tokens)
        {
            return Err("workflow tokens unavailable or exhausted".into());
        }
        if self.cost > 0.0 && (u64::try_from(cost_rows)? < rounds || cost >= self.cost) {
            return Err("workflow cost unavailable or exhausted".into());
        }
        Ok(())
    }
}

// Infinity can invoke the same resolved provider multiple times for
// synchronous tool calls. Charge the shared attempt at each actual call.
struct WorkflowProvider {
    inner: CountingProvider,
    limits: Arc<RoleLimits>,
}

#[async_trait]
impl ModelProvider for WorkflowProvider {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        self.inner.list_models().await
    }
    async fn invoke_model(
        &self,
        model_id: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        let db = &self.inner.db;
        let id = &self.inner.thread_id;
        if db
            .is_workflow_thread(id)
            .map_or(true, |bound| bound && !db.agent_active(id))
        {
            return Err(CompletionError::provider(
                ErrorClass::Fatal,
                "inactive workflow attempt",
            ));
        }
        let rounds = self.limits.calls.fetch_add(1, Ordering::Relaxed);
        if self.limits.exhausted(rounds)
            || (rounds > 0
                && (self.limits.tokens > 0 || self.limits.cost > 0.0)
                && self.limits.check_usage(db, id, rounds).is_err())
        {
            return Err(CompletionError::provider(
                ErrorClass::Fatal,
                "workflow model budget exhausted or unavailable",
            ));
        }
        self.inner.invoke_model(model_id, request).await
    }
}
