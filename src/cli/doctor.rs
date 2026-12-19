use ember::config::{home_dir, resolve_openrouter_key, AppConfig};
use ember::provider::openrouter::OpenRouterProvider;
use ember::provider::{ProviderRegistry, FAKE_PROVIDER_ID, OPENROUTER_PROVIDER_ID};
use std::sync::Arc;

use super::VERSION;

fn print_doctor_budgets(config: &AppConfig) {
    let b = &config.budget;
    println!(
        "  budget_max_rounds_per_turn: {} (0 = unlimited)",
        b.max_rounds_per_turn
    );
    println!(
        "  budget_max_total_tokens_per_turn: {} (0 = unlimited)",
        b.max_total_tokens_per_turn
    );
    println!("  budget_turn_timeout_secs: {}", b.turn_timeout_secs);
    println!("  budget_max_subagent_depth: {}", b.max_subagent_depth);
    println!(
        "  budget_max_concurrent_subagents: {}",
        b.max_concurrent_subagents
    );
    println!("  budget_child_max_rounds: {}", b.child_max_rounds);
    println!(
        "  budget_child_max_total_tokens: {}",
        b.child_max_total_tokens
    );
    println!("  budget_child_max_tool_calls: {}", b.child_max_tool_calls);
    println!("  budget_child_timeout_secs: {}", b.child_timeout_secs);
}

async fn check_doctor_provider(
    config: &AppConfig,
    key: Option<String>,
    cli_provider: Option<String>,
    cli_model: Option<String>,
) {
    // Provider catalog (live; /models is public but we send the key if present).
    let mut registry = ProviderRegistry::new();
    let openrouter = Arc::new(OpenRouterProvider::new(key));
    registry.register_usage_sink(OPENROUTER_PROVIDER_ID, openrouter.usage_sink());
    registry.register(OPENROUTER_PROVIDER_ID, "OpenRouter", openrouter);
    if config.fake_model {
        registry.register(
            FAKE_PROVIDER_ID,
            "Scripted",
            Arc::new(ember::provider::ScriptedProvider::default()),
        );
    }
    let selection =
        ember::agent::initial_selection(config, &registry, cli_provider, cli_model).await;
    println!(
        "  selected: {}/{}",
        selection.provider_id,
        selection
            .model_id
            .clone()
            .unwrap_or_else(|| "<first catalog entry>".into())
    );
    if let Some(provider) = registry.get(&selection.provider_id) {
        match tokio::time::timeout(std::time::Duration::from_secs(30), provider.list_models()).await
        {
            Ok(Ok(models)) => {
                println!("  provider_catalog: {} tool-capable models", models.len());
                for m in models.iter().take(5) {
                    println!("    - {} ({} ctx)", m.model_id, m.context_window);
                }
            }
            Ok(Err(e)) => println!("  provider_catalog: FAIL {e}"),
            Err(_) => println!("  provider_catalog: FAIL timed out after 30s"),
        }
    }
}

pub(crate) async fn run_doctor(
    config: &AppConfig,
    cli_provider: Option<String>,
    cli_model: Option<String>,
) -> i32 {
    println!("Ember doctor");
    println!("  version: {VERSION}");
    let ws = &config.workspace;
    println!(
        "  workspace: {} (exists={}, writable={})",
        ws.display(),
        ws.exists(),
        is_writable(ws)
    );
    println!("  data_dir: {}", config.data_dir.display());
    println!("  db_path: {}", config.db_path.display());
    match ember::store::Db::open(&config.db_path) {
        Ok(_) => println!("  database: sqlite opens OK"),
        Err(e) => println!("  database: FAIL {e}"),
    }
    let key = resolve_openrouter_key();
    match &key {
        Some(k) => println!("  openrouter_key: present (len={})", k.len()),
        None => println!(
            "  openrouter_key: absent (live OpenRouter calls will fail; --fake works offline)"
        ),
    }
    // T17 step 1: guided deprecation path. Warns only when a Hermes file
    // would previously have been used (no Ember-native key/skills, but
    // Hermes ones exist). Hints never contain any secret value.
    let ember_skills_present =
        !ember::skills::discover_skills(std::slice::from_ref(&config.user_skills_dir)).is_empty();
    for hint in
        ember::import_hermes::deprecation_hints(&home_dir(), key.is_some(), ember_skills_present)
    {
        println!("  {hint}");
    }
    println!("  permission_mode: {}", config.permission_mode);
    println!("  fake_model: {}", config.fake_model);
    print_doctor_budgets(config);
    check_doctor_provider(config, key, cli_provider, cli_model).await;
    0
}

fn is_writable(path: &std::path::Path) -> bool {
    // Probe without creating stray files in the user's workspace: check metadata bits.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            return meta.permissions().mode() & 0o200 != 0;
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}
