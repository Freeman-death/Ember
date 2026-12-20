use crate::config::AppConfig;
use crate::picker::{pick, PickerItem};
use crate::provider::openrouter::OpenRouterProvider;
use crate::provider::{
    ModelSelection, ProviderRegistry, ScriptedProvider, FAKE_PROVIDER_ID, OPENROUTER_PROVIDER_ID,
    SCRIPTED_MODEL_ID,
};
use std::sync::Arc;
use std::time::Duration;

use super::Session;

pub fn build_registry(
    config: &AppConfig,
) -> (Arc<ProviderRegistry>, Option<Arc<ScriptedProvider>>) {
    let mut registry = ProviderRegistry::new();
    let api_key = crate::config::resolve_openrouter_key();
    let openrouter = Arc::new(OpenRouterProvider::new(api_key));
    registry.register_usage_sink(OPENROUTER_PROVIDER_ID, openrouter.usage_sink());
    registry.register(OPENROUTER_PROVIDER_ID, "OpenRouter", openrouter);
    let mut scripted = None;
    if config.fake_model {
        let provider = Arc::new(ScriptedProvider::default());
        registry.register(
            FAKE_PROVIDER_ID,
            "Scripted (offline test model)",
            provider.clone(),
        );
        scripted = Some(provider);
    }
    (Arc::new(registry), scripted)
}

/// Resolve provider precedence without looking up a model catalog.
pub fn initial_provider_id<'a>(
    fake_model: bool,
    cli_provider: Option<&'a str>,
    saved_provider: Option<&'a str>,
) -> &'a str {
    cli_provider.or(saved_provider).unwrap_or(if fake_model {
        FAKE_PROVIDER_ID
    } else {
        OPENROUTER_PROVIDER_ID
    })
}

pub async fn initial_selection(
    config: &AppConfig,
    registry: &ProviderRegistry,
    cli_provider: Option<String>,
    cli_model: Option<String>,
) -> ModelSelection {
    select_model(config, registry, cli_provider, cli_model, true).await
}

pub(super) async fn select_model(
    config: &AppConfig,
    registry: &ProviderRegistry,
    cli_provider: Option<String>,
    cli_model: Option<String>,
    resolve_catalog: bool,
) -> ModelSelection {
    let settings = config.current_settings();
    let provider_id = initial_provider_id(
        config.fake_model,
        cli_provider.as_deref(),
        settings.provider_id.as_deref(),
    )
    .to_string();
    let mut model_id = cli_model
        .or_else(|| settings.model_id.clone())
        .or_else(|| std::env::var("EMBER_MODEL").ok().filter(|v| !v.is_empty()));
    if model_id.is_none() && provider_id == FAKE_PROVIDER_ID {
        model_id = Some(SCRIPTED_MODEL_ID.to_string());
    }
    if resolve_catalog && model_id.is_none() {
        if let Some(provider) = registry.get(&provider_id) {
            if let Ok(Ok(models)) =
                tokio::time::timeout(Duration::from_secs(20), provider.list_models()).await
            {
                model_id = models.first().map(|m| m.model_id.clone());
            }
        }
    }
    ModelSelection {
        provider_id,
        model_id,
    }
}

impl Session {
    pub fn current_selection(&self) -> ModelSelection {
        self.selection
            .lock()
            .map(|g| g.clone())
            .unwrap_or(ModelSelection {
                provider_id: OPENROUTER_PROVIDER_ID.into(),
                model_id: None,
            })
    }

    /// `/model` flow: provider picker, then model picker. Persists the
    /// selection; the next completion round uses it.
    pub async fn pick_model_interactive(&self) -> bool {
        let current = self.current_selection();
        let provider_items: Vec<PickerItem> = self
            .registry
            .infos()
            .iter()
            .map(|p| PickerItem {
                title: p.display_name.clone(),
                subtitle: format!("({})", p.id),
                meta: String::new(),
            })
            .collect();
        let provider_initial = self
            .registry
            .infos()
            .iter()
            .position(|p| p.id == current.provider_id)
            .unwrap_or(0);
        let Some(provider_idx) = pick("Select a provider:", &provider_items, provider_initial)
        else {
            eprintln!("Model selection cancelled.");
            return false;
        };
        let provider_id = self.registry.infos()[provider_idx].id.clone();
        let Some(provider) = self.registry.get(&provider_id) else {
            return false;
        };
        let models = match provider.list_models().await {
            Ok(m) => m,
            Err(e) => {
                eprintln!("Could not list models for {provider_id}: {e}");
                return false;
            }
        };
        if models.is_empty() {
            eprintln!("Provider {provider_id} returned no models.");
            return false;
        }
        let model_items: Vec<PickerItem> = models
            .iter()
            .map(|m| PickerItem {
                title: m.model_id.clone(),
                subtitle: format!("— {} · {} ctx", m.display_name, m.context_window),
                meta: format!("{} ctx", crate::tui::format_context_len(m.context_window)),
            })
            .collect();
        let model_initial = models
            .iter()
            .position(|m| Some(m.model_id.as_str()) == current.model_id.as_deref())
            .unwrap_or(0);
        let Some(model_idx) = pick("Select a model:", &model_items, model_initial) else {
            eprintln!("Model selection cancelled.");
            return false;
        };
        let model_id = models[model_idx].model_id.clone();
        {
            let mut guard = match self.selection.lock() {
                Ok(g) => g,
                Err(_) => return false,
            };
            guard.provider_id = provider_id.clone();
            guard.model_id = Some(model_id.clone());
        }
        let provider_for_settings = provider_id.clone();
        let model_for_settings = model_id.clone();
        self.config.update_settings(|s| {
            s.provider_id = Some(provider_for_settings);
            s.model_id = Some(model_for_settings);
        });
        eprintln!("Model set to {provider_id}/{model_id} (applies from the next round).");
        true
    }
}
