use ember::config::{resolve_openrouter_key, AppConfig};
use ember::provider::openrouter::OpenRouterProvider;
use ember::provider::{ProviderRegistry, FAKE_PROVIDER_ID, OPENROUTER_PROVIDER_ID};
use std::sync::Arc;

pub(crate) async fn run_list_models(
    config: &AppConfig,
    limit: usize,
    cli_provider: Option<String>,
) -> i32 {
    let mut registry = ProviderRegistry::new();
    if config.fake_model {
        registry.register(
            FAKE_PROVIDER_ID,
            "Scripted",
            Arc::new(ember::provider::ScriptedProvider::default()),
        );
    } else {
        let openrouter = Arc::new(OpenRouterProvider::new(resolve_openrouter_key()));
        registry.register_usage_sink(OPENROUTER_PROVIDER_ID, openrouter.usage_sink());
        registry.register(OPENROUTER_PROVIDER_ID, "OpenRouter", openrouter);
    }
    let provider_id = cli_provider
        .or_else(|| config.current_settings().provider_id)
        .unwrap_or_else(|| {
            if config.fake_model {
                FAKE_PROVIDER_ID.into()
            } else {
                OPENROUTER_PROVIDER_ID.into()
            }
        });
    let Some(provider) = registry.get(&provider_id) else {
        eprintln!("unknown provider '{provider_id}'");
        return 2;
    };
    match provider.list_models().await {
        Ok(models) => {
            println!(
                "{provider_id}: {} tool-capable models (showing {})",
                models.len(),
                limit.min(models.len())
            );
            for m in models.iter().take(limit) {
                println!(
                    "  {}  ({} ctx)  {}",
                    m.model_id, m.context_window, m.display_name
                );
            }
            0
        }
        Err(e) => {
            eprintln!("failed to list models: {e}");
            1
        }
    }
}
