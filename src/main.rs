//! Ember CLI.
//!
//! Modes:
//! - (default) interactive TUI on a TTY (P4); legacy REPL on non-TTY stdin/stdout,
//!   with `/model`, `/status`, `/tools`, `/new`, `/help`, `/exit`
//! - `--once "<prompt>"`  send one prompt, print the reply, exit
//! - `--resume`           reconcile pending durable jobs for the saved thread and exit
//! - `--doctor`           environment/provider checks (secrets redacted)
//! - `--models`           list live tool-capable models from the selected provider
//! - `update [--check|--force]`  self-update from GitHub releases (`--check` reports only)
//! - `--version`          print the ember version and exit
//! - `__job-worker ...`   detached worker process for `run_delayed_job` (internal)

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::dbg_macro,
    unsafe_op_in_unsafe_fn
)]
// T00 Q2 selective pedantic lints (whole pedantic group not enabled).
// `needless_pass_by_value` is deferred to Q5/Q8: current sites are
// mostly pub `serve`/tool-constructor signatures those items rewrite.
#![deny(
    clippy::redundant_clone,
    clippy::inefficient_to_string,
    clippy::semicolon_if_nothing_returned
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use ember::agent::{Session, TurnStats};
use ember::approver::PolicyApprover;
use ember::config::{
    env_flag, resolve_data_dir, resolve_db_path, resolve_openrouter_key, resolve_user_skills_dir,
    AppConfig, BudgetConfig, WorkflowConfig,
};
use ember::provider::openrouter::OpenRouterProvider;
use ember::provider::{
    ProviderRegistry, FAKE_PROVIDER_ID, OPENROUTER_PROVIDER_ID, SCRIPTED_MODEL_ID,
};
use ember::store::Db;
use ember::tools::job::run_job_worker;
use ember::workflow as ember_workflow;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
struct Cli {
    once: Option<String>,
    resume: bool,
    doctor: bool,
    list_models: bool,
    models_limit: usize,
    help: bool,
    workspace: Option<PathBuf>,
    provider: Option<String>,
    model: Option<String>,
    permission_mode: Option<String>,
    fake: bool,
    update: bool,
    update_check: bool,
    update_force: bool,
    version: bool,
}

fn print_help() {
    println!("Ember {VERSION} — personal coding agent on the Hydro Infinity runtime\n");
    println!("Usage:");
    println!("  ember                          interactive REPL");
    println!("  ember --once \"<prompt>\"        send one prompt and exit");
    println!("  ember --resume                 deliver pending job results for the saved thread, then exit");
    println!("  ember workflow <cmd> ...       P2 app/service workflow (create|snapshot|test|review|approve|promote|preview|external|status|verify-staging)");
    println!("  ember security <cmd> ...       P5 security mode (status|validate-scope); separate state, fail-closed scope gate");
    println!("  ember --doctor                 check workspace, database, credentials (redacted), provider");
    println!(
        "  ember --models [--limit N]     list tool-capable models from the selected provider"
    );
    println!("  ember update [--check] [--force]  self-update from the latest GitHub release");
    println!(
        "                                  --check: report current vs latest, install nothing"
    );
    println!(
        "                                  --force: reinstall (also allows downgrade to latest)"
    );
    println!("  ember --version                print the ember version and exit");
    println!();
    println!("Options:");
    println!(
        "  --workspace <path>             project workspace root (default: current directory)"
    );
    println!(
        "  --provider <id>                provider id (default: openrouter; scripted with --fake)"
    );
    println!("  --model <id>                   model id override");
    println!(
        "  --permission-mode <mode>       ask | allow | deny for mutating tools (default: ask)"
    );
    println!("  --fake                         use the deterministic offline scripted model");
    println!("  -h, --help                     this help");
    println!();
    println!("REPL commands: /model  /status  /tools  /stop <thread_id>  /new  /help  /exit");
    println!("Environment: OPENROUTER_API_KEY, EMBER_MODEL, EMBER_DATA_DIR, EMBER_DB,");
    println!("  EMBER_WORKSPACE, EMBER_PERMISSION_MODE, EMBER_FAKE_MODEL=1, EMBER_ENV_FILE");
    println!("  EMBER_GITHUB_TOKEN (optional; only used by `ember update` for private repos)");
    println!("Budget: EMBER_MAX_ROUNDS_PER_TURN, EMBER_MAX_TOKENS_PER_TURN,");
    println!(
        "  EMBER_TURN_TIMEOUT_SECS, EMBER_MAX_SUBAGENT_DEPTH, EMBER_MAX_CONCURRENT_SUBAGENTS,"
    );
    println!("  EMBER_CHILD_MAX_ROUNDS, EMBER_CHILD_MAX_TOKENS, EMBER_CHILD_MAX_TOOL_CALLS,");
    println!("  EMBER_CHILD_TIMEOUT_SECS");
    println!("  (rounds/tokens 0 = unlimited; defaults: timeout 900s, depth 1, concurrent 4)");
}

fn parse_cli(args: &[String]) -> Result<Cli, String> {
    // Flags may appear before or after `--once "<prompt>"`: known flags are
    // extracted wherever they occur and every remaining bare token joins
    // the prompt. (Previously `--once` swallowed all trailing flags as
    // prompt text.)
    let mut cli = Cli {
        models_limit: 50,
        ..Default::default()
    };
    let mut prompt_words: Vec<String> = Vec::new();
    let mut want_once = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].clone();
        match a.as_str() {
            "-h" | "--help" | "help" => cli.help = true,
            "--once" => want_once = true,
            "--resume" => cli.resume = true,
            "--doctor" => cli.doctor = true,
            "--models" => cli.list_models = true,
            "--fake" => cli.fake = true,
            "--update" => cli.update = true,
            "--check" => cli.update_check = true,
            "--force" => cli.update_force = true,
            "--version" => cli.version = true,
            "--limit" => {
                i += 1;
                cli.models_limit = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(50);
            }
            "--workspace" => {
                i += 1;
                cli.workspace = args.get(i).map(PathBuf::from);
            }
            "--provider" => {
                i += 1;
                cli.provider = args.get(i).cloned();
            }
            "--model" => {
                i += 1;
                cli.model = args.get(i).cloned();
            }
            "--permission-mode" => {
                i += 1;
                cli.permission_mode = args.get(i).cloned();
            }
            other if other.starts_with("--limit=") => {
                cli.models_limit = other.trim_start_matches("--limit=").parse().unwrap_or(50);
            }
            other if other.starts_with("--workspace=") => {
                cli.workspace = Some(PathBuf::from(other.trim_start_matches("--workspace=")));
            }
            other if other.starts_with("--provider=") => {
                cli.provider = Some(other.trim_start_matches("--provider=").to_string());
            }
            other if other.starts_with("--model=") => {
                cli.model = Some(other.trim_start_matches("--model=").to_string());
            }
            other if other.starts_with("--permission-mode=") => {
                cli.permission_mode =
                    Some(other.trim_start_matches("--permission-mode=").to_string());
            }
            other if other.starts_with("--") => return Err(format!("unknown argument: {other}")),
            other => {
                // `update` subcommand: only as the first bare token and not
                // after `--once` (so `--once update the code` stays a prompt).
                if other == "update" && !cli.update && !want_once && prompt_words.is_empty() {
                    cli.update = true;
                } else {
                    prompt_words.push(other.to_string());
                }
            }
        }
        i += 1;
    }
    if (cli.update_check || cli.update_force) && !cli.update {
        return Err("--check/--force are only valid with the `update` subcommand".into());
    }
    if cli.update && want_once {
        return Err("`update` cannot be combined with --once".into());
    }
    if cli.update && !prompt_words.is_empty() {
        return Err(format!(
            "unexpected argument(s) for `update`: {}",
            prompt_words.join(" ")
        ));
    }
    if want_once {
        if prompt_words.is_empty() {
            return Err("--once requires a prompt".into());
        }
        cli.once = Some(prompt_words.join(" "));
    } else if !prompt_words.is_empty() {
        return Err(format!(
            "unexpected argument(s): {}",
            prompt_words.join(" ")
        ));
    }
    Ok(cli)
}

/// `build_config` error type: the security `ScopeError` when the
/// `security` feature is compiled in, an infallible `String` when
/// it is not (the mode-separation guard below is compiled out).
#[cfg(feature = "security")]
type BuildConfigError = ember::security::ScopeError;
#[cfg(not(feature = "security"))]
type BuildConfigError = String;

fn build_config(cli: &Cli) -> Result<AppConfig, BuildConfigError> {
    let data_dir = resolve_data_dir();
    let db_path = resolve_db_path(&data_dir);
    // Reciprocal mode-separation guard (P5 M1 B2): personal entrypoints
    // refuse before reading personal settings or creating the data dir
    // when the configured personal roots overlap the security roots.
    // A no-op when security mode is unused (disjoint sibling defaults).
    #[cfg(feature = "security")]
    ember::security::assert_mode_separation(
        &data_dir,
        &db_path,
        &ember::security::SecurityConfig::resolve(),
    )?;
    let workspace = cli
        .workspace
        .clone()
        .or_else(|| {
            std::env::var("EMBER_WORKSPACE")
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let fake = cli.fake || env_flag("EMBER_FAKE_MODEL");
    let permission_mode = cli
        .permission_mode
        .clone()
        .or_else(|| {
            std::env::var("EMBER_PERMISSION_MODE")
                .ok()
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| "ask".to_string());
    let settings = {
        let path = data_dir.join("settings.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Default::default(),
        }
    };
    let _ = std::fs::create_dir_all(&data_dir);
    Ok(AppConfig {
        data_dir,
        db_path,
        workspace,
        user_skills_dir: resolve_user_skills_dir(),
        fake_model: fake,
        permission_mode,
        settings: Arc::new(Mutex::new(settings)),
        budget: BudgetConfig::from_env(),
    })
}

fn print_stats(label: &str, stats: &TurnStats) {
    eprintln!(
        "[{label}] rounds={} usage(input={}, output={}, total={})",
        stats.rounds, stats.input_tokens, stats.output_tokens, stats.total_tokens
    );
}

async fn run_doctor(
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
    println!("  permission_mode: {}", config.permission_mode);
    println!("  fake_model: {}", config.fake_model);
    println!(
        "  budget_max_rounds_per_turn: {} (0 = unlimited)",
        config.budget.max_rounds_per_turn
    );
    println!(
        "  budget_max_total_tokens_per_turn: {} (0 = unlimited)",
        config.budget.max_total_tokens_per_turn
    );
    println!(
        "  budget_turn_timeout_secs: {}",
        config.budget.turn_timeout_secs
    );
    println!(
        "  budget_max_subagent_depth: {}",
        config.budget.max_subagent_depth
    );
    println!(
        "  budget_max_concurrent_subagents: {}",
        config.budget.max_concurrent_subagents
    );
    println!(
        "  budget_child_max_rounds: {}",
        config.budget.child_max_rounds
    );
    println!(
        "  budget_child_max_total_tokens: {}",
        config.budget.child_max_total_tokens
    );
    println!(
        "  budget_child_max_tool_calls: {}",
        config.budget.child_max_tool_calls
    );
    println!(
        "  budget_child_timeout_secs: {}",
        config.budget.child_timeout_secs
    );

    // Provider catalog (live; /models is public but we send the key if present).
    let mut registry = ProviderRegistry::new();
    let openrouter = Arc::new(OpenRouterProvider::new(key.clone()));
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

async fn run_list_models(config: &AppConfig, limit: usize, cli_provider: Option<String>) -> i32 {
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

/// UiSink bridging the agent driver to the TUI loop over a channel.
struct ChannelSink(std::sync::mpsc::Sender<ember::tui::UiEvent>);

impl ember::tui::UiSink for ChannelSink {
    fn emit(&mut self, event: ember::tui::UiEvent) {
        let _ = self.0.send(event);
    }
}

fn tui_tty_available() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Build the host-supplied overlay snapshots (context/usage/sessions/
/// memory/tools/skills) from the live session. Called at startup and
/// after every turn so overlays always show measured, current data.
async fn refresh_tui_snapshots(session: &Session, app: &Arc<Mutex<ember::tui::App>>) {
    use ember::tui::{MemoryItem, SessionItem};
    let snapshot = session.context_breakdown().await;
    // Usage lines from persisted provider-reported rows (exact; NULL
    // cost shown as `—` here only, per P4 S5 — this is a report).
    let mut usage_lines: Vec<String> = Vec::new();
    let thread_id = session.thread_id();
    if let Ok(t) = session.db.usage_for_thread(&thread_id) {
        usage_lines.push(format!(
            "this thread: {} calls · in {} tok · out {} tok · cache-read {} · reasoning {} · cost {}",
            t.api_calls,
            t.input_tokens,
            t.output_tokens,
            t.cache_read_tokens,
            t.reasoning_tokens,
            t.cost_usd.map(|c| format!("${c:.4}")).unwrap_or_else(|| "—".into())
        ));
    }
    if let Ok(models) = session.db.usage_by_model() {
        for m in models.iter().take(10) {
            usage_lines.push(format!(
                "{}: {} calls · in {} tok · out {} tok · cost {}",
                if m.model.is_empty() {
                    "(unknown)"
                } else {
                    &m.model
                },
                m.api_calls,
                m.input_tokens,
                m.output_tokens,
                m.cost_usd
                    .map(|c| format!("${c:.4}"))
                    .unwrap_or_else(|| "—".into())
            ));
        }
    }
    let since = ember::store::now_unix() as f64 - 90.0 * 86400.0;
    if let Ok(days) = session.db.usage_by_day(since) {
        for d in days.iter().take(14) {
            usage_lines.push(format!(
                "day {}: {} calls · in {} tok · out {} tok",
                d.day, d.api_calls, d.input_tokens, d.output_tokens
            ));
        }
    }
    // Sessions: root threads, most recently active first.
    let mut sessions: Vec<SessionItem> = Vec::new();
    if let Ok(rows) = session.db.list_root_threads() {
        for r in rows {
            let snippet = snippet_from_message_json(&r.first_message_json);
            sessions.push(SessionItem {
                is_current: r.thread_id == thread_id,
                id: r.thread_id,
                title: snippet,
                updated_label: format!("{} msgs", r.msg_count),
                msg_count: r.msg_count as usize,
            });
        }
    }
    // Memory: live recalled rows for this thread (the resolve set).
    let now = ember::store::now_unix();
    let memory_items: Vec<MemoryItem> = session
        .db
        .recall_memory(&thread_id)
        .unwrap_or_default()
        .into_iter()
        .map(|row| MemoryItem {
            id: row.id,
            key: row.key,
            value: row.value,
            age_label: age_label(now - row.created_at),
        })
        .collect();
    // Tools + skills lines for the /tools, /skills overlays.
    let mut tools_lines: Vec<String> = Vec::new();
    for name in ember::tools::TOOL_NAMES {
        let perm = match *name {
            "write" | "edit" | "shell" | "run_delayed_job" => "approval unless allow",
            _ => "auto",
        };
        tools_lines.push(format!("{name}  ·  {perm}"));
    }
    for name in [
        "spawn_thread",
        "report_to_parent",
        "close_thread",
        "send_message_to_child",
        "cancel_subscription",
        "sleep_until_event_or_input",
    ] {
        tools_lines.push(format!("{name}  ·  upstream built-in · auto"));
    }
    let _ = session.refresh_skill_registry();
    let skills_lines: Vec<String> = session
        .db
        .list_skills()
        .unwrap_or_default()
        .into_iter()
        .map(|s| format!("{}: {} ({})", s.name, s.description, s.path))
        .collect();
    if let Ok(mut guard) = app.lock() {
        guard.set_context_snapshot(snapshot);
        guard.set_usage_lines(usage_lines);
        guard.set_sessions(sessions);
        guard.set_memory_items(memory_items);
        guard.set_tools_lines(tools_lines);
        guard.set_skills_lines(skills_lines);
    }
}

fn age_label(age_secs: i64) -> String {
    let a = age_secs.max(0);
    if a < 3600 {
        format!("{}m", a / 60)
    } else if a < 86400 {
        format!("{}h", a / 3600)
    } else {
        format!("{}d", a / 86400)
    }
}

/// Extract a title snippet from a stored message JSON: the first
/// string value longer than a few chars (recursively), squashed.
fn snippet_from_message_json(json: &str) -> String {
    fn find(v: &serde_json::Value) -> Option<String> {
        match v {
            serde_json::Value::String(s) if s.trim().len() > 3 => Some(s.clone()),
            serde_json::Value::Array(a) => a.iter().find_map(find),
            serde_json::Value::Object(m) => {
                // Prefer obvious text-bearing keys.
                for k in ["text", "content", "message"] {
                    if let Some(inner) = m.get(k) {
                        if let Some(s) = find(inner) {
                            return Some(s);
                        }
                    }
                }
                m.values().find_map(find)
            }
            _ => None,
        }
    }
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
    let s = find(&v).unwrap_or_default();
    let squashed: String = s
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .take(56)
        .collect();
    if squashed.is_empty() {
        "(no messages)".to_string()
    } else {
        squashed
    }
}

/// Lock the shared TUI app, recovering from poison (the app state
/// stays consistent under the mutex; a panicked holder must not
/// take the UI loop down with it).
fn lock_app(
    app: &std::sync::Arc<std::sync::Mutex<ember::tui::App>>,
) -> std::sync::MutexGuard<'_, ember::tui::App> {
    match app.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// P4 M3 ratatui host loop. Threading (§10 resolved in the TUI layer):
/// `Session` is `!Send` upstream, so the turn-driving future runs as a
/// `spawn_local` task on this (LocalSet) task and owns the session
/// while running. The terminal UI runs on a dedicated std thread
/// sharing `Arc<Mutex<App>>`: it draws, reads keys, polls the
/// approval slot, and forwards effects over a tokio channel. Blocking
/// in `TuiApprover::approve_bound` on the driver task therefore never
/// blocks the UI. Returns the session for shutdown.
async fn run_tui(
    mut session: Session,
    approval_slot: Option<Arc<ember::tui::ApprovalSlot>>,
) -> (Option<Session>, i32) {
    use crossterm::event::{self, Event, KeyEvent};
    use ember::tui::{format_context_len, App, AppConfig, AppInput, Effect, ModelItem};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (ui_tx, ui_rx) = std::sync::mpsc::channel::<ember::tui::UiEvent>();
    session.set_ui_sink(Box::new(ChannelSink(ui_tx.clone())));

    let _ = session.resume_pending_jobs().await;

    let selection = session.current_selection();
    let model_label = selection
        .model_id
        .clone()
        .unwrap_or_else(|| selection.provider_id.clone());
    let interrupt = session.interrupt_handle();
    let selection_handle = session.selection.clone();
    let config_handle = session.config.clone();

    // Model catalogue for /model (+ current context limit for D2).
    let mut model_items: Vec<ModelItem> = Vec::new();
    let mut context_limit: Option<usize> = None;
    for info in session.registry.infos().to_vec() {
        let Some(provider) = session.registry.get(&info.id) else {
            continue;
        };
        let Ok(models) =
            tokio::time::timeout(std::time::Duration::from_secs(15), provider.list_models())
                .await
                .unwrap_or_else(|_| Err("list_models timed out".into()))
        else {
            continue;
        };
        for m in models {
            let is_current = info.id == selection.provider_id
                && selection.model_id.as_deref() == Some(m.model_id.as_str());
            if is_current {
                context_limit = Some(m.context_window);
            }
            let mut meta = format!("{} ctx", format_context_len(m.context_window));
            if is_current {
                meta.push_str(" · recent");
            }
            model_items.push(ModelItem::new(
                info.id.clone(),
                m.model_id,
                meta,
                Some(m.context_window),
            ));
        }
    }

    let no_color = std::env::var_os("NO_COLOR").is_some();
    let mut app = App::with_real_clock(
        AppConfig {
            model_label,
            context_limit,
            // F2/§4: --fake uses the scripted provider ⇒ TPS absent.
            suppress_tps: config_handle.fake_model,
        },
        no_color,
    );
    app.set_model_items(model_items);
    let app = Arc::new(Mutex::new(app));
    refresh_tui_snapshots(&session, &app).await;

    let (effect_tx, mut effect_rx) = tokio::sync::mpsc::unbounded_channel::<Effect>();
    let ui_shutdown = Arc::new(AtomicBool::new(false));

    // --- UI thread: terminal, keys, draws, approval polling. ---
    let ui_app = app.clone();
    let ui_effect_tx = effect_tx.clone();
    let ui_interrupt = interrupt.clone();
    let ui_slot = approval_slot.clone();
    let ui_shutdown_thread = ui_shutdown.clone();
    let ui_handle = std::thread::spawn(move || {
        use crossterm::terminal::{
            disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
        };
        use crossterm::ExecutableCommand;
        let (key_tx, key_rx) = std::sync::mpsc::channel::<KeyEvent>();
        std::thread::spawn(move || loop {
            match event::read() {
                Ok(Event::Key(k)) => {
                    if key_tx.send(k).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        });
        let mut stdout = std::io::stdout();
        let _ = enable_raw_mode();
        let _ = stdout.execute(EnterAlternateScreen);
        let backend = ratatui::backend::CrosstermBackend::new(stdout);
        let mut terminal = match ratatui::Terminal::new(backend) {
            Ok(t) => t,
            Err(_) => {
                let _ = disable_raw_mode();
                return;
            }
        };
        let _ = terminal.clear();
        let mut quit = false;
        while !quit && !ui_shutdown_thread.load(Ordering::SeqCst) {
            // Drain turn events + any pending approval into App.
            let mut pending_view = None;
            if let Some(slot) = &ui_slot {
                if !ui_app.lock().map(|g| g.approval_active()).unwrap_or(false) {
                    if let Some(req) = slot.take_pending() {
                        pending_view = Some(req.view);
                    }
                }
            }
            let mut key_effects: Vec<Effect> = Vec::new();
            {
                let mut guard = lock_app(&ui_app);
                while let Ok(ev) = ui_rx.try_recv() {
                    guard.update(AppInput::Ui(ev));
                }
                if let Some(view) = pending_view {
                    guard.show_approval(view);
                }
                // Drain queued keys without blocking long.
                while let Ok(k) = key_rx.try_recv() {
                    key_effects.extend(guard.update(AppInput::Key(k)));
                }
            }
            for eff in key_effects {
                match eff {
                    Effect::ApprovalDecision(allow) => {
                        if let Some(slot) = &ui_slot {
                            slot.decide(if allow {
                                ember::approver::Decision::Allow
                            } else {
                                ember::approver::Decision::Deny
                            });
                        }
                    }
                    Effect::Interrupt => {
                        ui_interrupt.store(true, Ordering::SeqCst);
                    }
                    Effect::Quit => {
                        let _ = ui_effect_tx.send(Effect::Quit);
                        quit = true;
                    }
                    other => {
                        let _ = ui_effect_tx.send(other);
                    }
                }
            }
            let _ = terminal.draw(|f| {
                let area = f.area();
                let guard = lock_app(&ui_app);
                *f.buffer_mut() = ember::tui::render::render(&guard, area);
                if let Some(pos) = ember::tui::render::cursor_position(&guard, area) {
                    f.set_cursor_position(pos);
                }
            });
            // Wait briefly for the next key (bounds redraw latency).
            if let Ok(k) = key_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                let mut guard = lock_app(&ui_app);
                for eff in guard.update(AppInput::Key(k)) {
                    match eff {
                        Effect::ApprovalDecision(allow) => {
                            drop(guard);
                            if let Some(slot) = &ui_slot {
                                slot.decide(if allow {
                                    ember::approver::Decision::Allow
                                } else {
                                    ember::approver::Decision::Deny
                                });
                            }
                            break;
                        }
                        Effect::Interrupt => {
                            ui_interrupt.store(true, Ordering::SeqCst);
                        }
                        Effect::Quit => {
                            let _ = ui_effect_tx.send(Effect::Quit);
                            quit = true;
                        }
                        other => {
                            let _ = ui_effect_tx.send(other);
                        }
                    }
                }
            }
        }
        if let Some(slot) = &ui_slot {
            slot.close();
        }
        let _ = terminal.show_cursor();
        let _ = terminal.backend_mut().execute(LeaveAlternateScreen);
        let _ = disable_raw_mode();
    });

    // --- Main (LocalSet) loop: owns Session, drives turns. ---
    let mut session_opt: Option<Session> = Some(session);
    let mut turn: Option<tokio::task::JoinHandle<Option<Session>>> = None;
    let mut queued: VecDeque<Effect> = VecDeque::new();
    let mut quit = false;
    loop {
        if quit && turn.is_none() {
            break;
        }
        // Process queued effects when idle.
        if turn.is_none() {
            if let Some(eff) = queued.pop_front() {
                match eff {
                    Effect::SendPrompt(prompt) => {
                        let Some(mut s) = session_opt.take() else {
                            continue;
                        };
                        let tx = ui_tx.clone();
                        turn = Some(tokio::task::spawn_local(async move {
                            if let Err(e) = s.send_and_drive(&prompt).await {
                                let _ = tx
                                    .send(ember::tui::UiEvent::Notice(format!("turn failed: {e}")));
                                let _ = tx.send(ember::tui::UiEvent::TurnFinished);
                            }
                            Some(s)
                        }));
                        continue;
                    }
                    Effect::Quit => {
                        quit = true;
                        continue;
                    }
                    other => {
                        // Handled here with the session present.
                        handle_idle_effect(
                            other,
                            session_opt.as_ref(),
                            &selection_handle,
                            &config_handle,
                            &ui_tx,
                            &app,
                        )
                        .await;
                        continue;
                    }
                }
            }
        }
        tokio::select! {
            biased;
            eff = effect_rx.recv() => {
                match eff {
                    Some(Effect::SendPrompt(prompt)) => {
                        if turn.is_some() || session_opt.is_none() {
                            queued.push_back(Effect::SendPrompt(prompt));
                        } else {
                            let Some(mut s) = session_opt.take() else {
                                continue;
                            };
                            let tx = ui_tx.clone();
                            turn = Some(tokio::task::spawn_local(async move {
                                if let Err(e) = s.send_and_drive(&prompt).await {
                                    let _ = tx.send(ember::tui::UiEvent::Notice(format!(
                                        "turn failed: {e}"
                                    )));
                                    let _ = tx.send(ember::tui::UiEvent::TurnFinished);
                                }
                                Some(s)
                            }));
                        }
                    }
                    Some(Effect::Quit) => {
                        quit = true;
                        interrupt.store(true, Ordering::SeqCst);
                    }
                    Some(Effect::Interrupt) => {
                        interrupt.store(true, Ordering::SeqCst);
                    }
                    Some(Effect::ApprovalDecision(_)) => {
                        // Answered directly by the UI thread.
                    }
                    Some(other) => {
                        if turn.is_some() {
                            queued.push_back(other);
                        } else {
                            handle_idle_effect(
                                other,
                                session_opt.as_ref(),
                                &selection_handle,
                                &config_handle,
                                &ui_tx,
                                &app,
                            )
                            .await;
                        }
                    }
                    None => {
                        if turn.is_none() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                }
            }
            res = async {
                match &mut turn {
                    Some(h) => Some(h.await),
                    None => std::future::pending().await,
                }
            } => {
                turn = None;
                session_opt = res.and_then(Result::ok).flatten();
                if let Some(s) = &session_opt {
                    refresh_tui_snapshots(s, &app).await;
                }
            }
        }
    }

    ui_shutdown.store(true, Ordering::SeqCst);
    if let Some(slot) = &approval_slot {
        slot.close();
    }
    let _ = ui_handle.join();
    (session_opt, 0)
}

/// Handle a non-turn effect while the session is idle (main loop).
async fn handle_idle_effect(
    eff: ember::tui::Effect,
    session: Option<&Session>,
    selection_handle: &Arc<Mutex<ember::provider::ModelSelection>>,
    config_handle: &AppConfig,
    ui_tx: &std::sync::mpsc::Sender<ember::tui::UiEvent>,
    app: &Arc<Mutex<ember::tui::App>>,
) {
    use ember::tui::Effect;
    let notice = |text: String| {
        let _ = ui_tx.send(ember::tui::UiEvent::Notice(text));
    };
    match eff {
        Effect::PersistModel {
            provider_id,
            model_id,
            ..
        } => {
            if let Ok(mut guard) = selection_handle.lock() {
                guard.provider_id = provider_id.clone();
                guard.model_id = Some(model_id.clone());
            }
            config_handle.update_settings(|settings| {
                settings.provider_id = Some(provider_id.clone());
                settings.model_id = Some(model_id.clone());
            });
        }
        Effect::ResumeSession(id) => {
            // Honesty rule (P4 §5): `thread_handle` attach exists
            // upstream, but the Session supervisor is bound to the
            // launch root and attach replays history into the handle
            // stream; an in-process swap is not safe in this slice.
            // Persist the choice and say so plainly.
            config_handle.update_settings(|s| s.thread_id = Some(id.clone()));
            let short: String = id.chars().take(8).collect();
            notice(format!(
                "session {short} saved — restart Ember to resume it (in-process switch not supported)"
            ));
        }
        Effect::NewThread => {
            config_handle.update_settings(|s| s.thread_id = None);
            notice(
                "saved thread cleared — restart Ember for a new thread (history kept)".to_string(),
            );
        }
        Effect::StopChild(id) => {
            if let Some(s) = session {
                match s.stop_child(&id, "stopped by user via /stop").await {
                    Ok(true) => notice(format!("stopped child {id}")),
                    Ok(false) => notice(format!("child {id} was already closed")),
                    Err(e) => notice(format!("failed to stop child {id}: {e}")),
                }
            }
        }
        Effect::PurgeThread(id) => {
            if let Some(s) = session {
                match s.purge_thread_scope(&id) {
                    Ok(_) => notice(format!("purged thread {id} (tombstoned)")),
                    Err(e) => notice(format!("failed to purge thread {id}: {e}")),
                }
            }
        }
        Effect::ActivateSkill(name) => {
            if let Some(s) = session {
                match s.activate_skill_for_current_thread(&name) {
                    Ok(true) => notice(format!(
                        "skill {name} activated for this thread; applies from next resolve"
                    )),
                    Ok(false) => notice(format!("skill {name} is already active for this thread")),
                    Err(e) => notice(format!("failed to activate skill {name}: {e}")),
                }
            }
        }
        Effect::PurgeMemory(id) => {
            // Upstream fact (recorded): the store exposes only
            // thread-scope tombstone (`purge_thread_scope`); there is
            // no per-row memory tombstone API, so a single-row purge
            // cannot be done honestly from here.
            notice(format!(
                "memory row {id}: per-row purge unavailable (no tombstone API for single rows; /purge <thread> purges a whole scope)"
            ));
        }
        Effect::SendPrompt(_) | Effect::Quit | Effect::Interrupt | Effect::ApprovalDecision(_) => {}
    }
    let _ = app;
}

async fn run_repl(session: &mut Session) -> i32 {
    use rustyline::error::ReadlineError;
    use rustyline::DefaultEditor;

    // Resume anything pending from a previous process before prompting.
    match session.resume_pending_jobs().await {
        Ok(Some(stats)) => {
            println!();
            print_stats("resumed", &stats);
        }
        Ok(None) => {}
        Err(e) => eprintln!("[resume] warning: {e}"),
    }

    let sel = session.current_selection();
    println!(
        "Ember {VERSION} — workspace {}",
        session.config.workspace.display()
    );
    println!(
        "model: {}/{}  ·  thread: {}",
        sel.provider_id,
        sel.model_id.clone().unwrap_or_else(|| "<default>".into()),
        session.thread_id()
    );
    println!("Type a message, or /help for commands. Ctrl-C/Ctrl-D exits.\n");

    let mut rl: DefaultEditor = match DefaultEditor::new() {
        Ok(ed) => ed,
        Err(e) => {
            eprintln!("failed to initialise line editor: {e}");
            return 2;
        }
    };
    let hist = session.config.data_dir.join("history.txt");
    let _ = rl.load_history(&hist);

    loop {
        let line = match rl.readline("ember› ") {
            Ok(l) => l,
            Err(ReadlineError::Interrupted) | Err(ReadlineError::Eof) => {
                println!();
                break;
            }
            Err(e) => {
                eprintln!("input error: {e}");
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let _ = rl.add_history_entry(line.as_str());
        let _ = rl.save_history(&hist);
        match trimmed {
            "/exit" | "/quit" => break,
            "/help" => {
                println!("/model   pick provider, then model (arrow keys)");
                println!("/status  show provider/model, thread, pending jobs");
                println!("/tools   list tools and permission mode");
                println!("/stop <thread_id>  stop a child worker thread");
                println!("/skills   list discovered skills (frontmatter only)");
                println!("/skill <name>  activate a skill for this thread (next resolve)");
                println!("/purge <thread_id>  tombstone-delete a thread's messages/memory");
                println!("/new     start a new thread (old history stays in the database)");
                println!("/exit    quit");
                continue;
            }
            "/status" => {
                let s = session.current_selection();
                let pending = session
                    .db
                    .pending_jobs_for_thread(&session.thread_id())
                    .unwrap_or_default();
                println!("provider: {}", s.provider_id);
                println!(
                    "model: {}",
                    s.model_id.as_deref().unwrap_or("<first catalog entry>")
                );
                println!("thread: {}", session.thread_id());
                println!("workspace: {}", session.config.workspace.display());
                println!("pending_jobs: {}", pending.len());
                continue;
            }
            "/tools" => {
                // TOOL_NAMES lists Ember-provided tools only; the six
                // upstream built-ins are appended by the runtime on top.
                println!(
                    "tools: {}, {}",
                    ember::tools::TOOL_NAMES.join(", "),
                    [
                        "spawn_thread",
                        "report_to_parent",
                        "close_thread",
                        "send_message_to_child",
                        "cancel_subscription",
                        "sleep_until_event_or_input",
                    ]
                    .join(", ")
                );
                println!("permission_mode: {} (read/list/search auto; write/edit/shell/run_delayed_job need approval unless allow)", session.config.permission_mode);
                continue;
            }
            "/model" => {
                session.pick_model_interactive().await;
                continue;
            }
            "/new" => {
                // New thread: clear saved id; next session launch picks it up.
                // For this process, safest is to tell the user to restart —
                // Infinity thread handles are bound to the launching system,
                // and swapping mid-process needs a relaunch flow (v2).
                session.config.update_settings(|s| s.thread_id = None);
                println!("Saved thread cleared. Restart Ember to start a fresh thread (history remains in the database).");
                continue;
            }
            _ if trimmed == "/stop" || trimmed.starts_with("/stop ") => {
                let target = trimmed["/stop".len()..].trim();
                if target.is_empty() {
                    println!("usage: /stop <thread_id>");
                } else {
                    match session
                        .stop_child(target, "stopped by user via /stop")
                        .await
                    {
                        Ok(true) => println!("stopped child {target}"),
                        Ok(false) => println!("child {target} was already closed"),
                        Err(e) => println!("failed to stop child {target}: {e}"),
                    }
                }
                continue;
            }
            "/skills" => {
                match session.refresh_skill_registry() {
                    Ok(_) => match session.db.list_skills() {
                        Ok(skills) if skills.is_empty() => println!("no skills discovered"),
                        Ok(skills) => {
                            for s in &skills {
                                println!("{}: {} ({})", s.name, s.description, s.path);
                            }
                        }
                        Err(e) => println!("failed to list skills: {e}"),
                    },
                    Err(e) => println!("skill discovery failed: {e}"),
                }
                continue;
            }
            _ if trimmed.starts_with("/skill ") => {
                let name = trimmed["/skill".len()..].trim();
                if name.is_empty() {
                    println!("usage: /skill <name>");
                } else {
                    match session.activate_skill_for_current_thread(name) {
                        Ok(true) => {
                            println!(
                                "skill {name} activated for this thread; applies from next resolve"
                            );
                        }
                        Ok(false) => println!("skill {name} is already active for this thread"),
                        Err(e) => println!("failed to activate skill {name}: {e}"),
                    }
                }
                continue;
            }
            _ if trimmed.starts_with("/purge ") => {
                let target = trimmed["/purge".len()..].trim();
                if target.is_empty() {
                    println!("usage: /purge <thread_id>");
                } else {
                    match session.purge_thread_scope(target) {
                        Ok(_) => println!("purged thread {target} (tombstoned; parent spawn resolution preserved)"),
                        Err(e) => println!("failed to purge thread {target}: {e}"),
                    }
                }
                continue;
            }
            _ if trimmed.starts_with('/') => {
                println!("Unknown command '{trimmed}'. Try /help.");
                continue;
            }
            _ => {}
        }
        match session.send_and_drive(trimmed).await {
            Ok(stats) => {
                print_stats("turn", &stats);
            }
            Err(e) => {
                eprintln!("turn failed: {e}");
            }
        }
        println!();
    }
    0
}

async fn run_async(cli: Cli) -> i32 {
    let config = match build_config(&cli) {
        Ok(c) => c,
        Err(e) => {
            #[cfg(feature = "security")]
            eprintln!(
                "personal: {} code={} next: {}",
                e,
                e.code(),
                e.next_action()
            );
            #[cfg(not(feature = "security"))]
            eprintln!("personal: {e}");
            return 1;
        }
    };
    if cli.doctor {
        return run_doctor(&config, cli.provider.clone(), cli.model.clone()).await;
    }
    if cli.list_models {
        return run_list_models(&config, cli.models_limit, cli.provider.clone()).await;
    }

    // P4 M3: the TUI path gets a TuiApprover (dialog over the
    // ratatui UI, identical bound audit); every other path keeps
    // PolicyApprover on /dev/tty, fail-closed, exactly as before.
    let tui_path = cli.once.is_none() && !cli.resume && tui_tty_available();
    let approval_slot: Option<Arc<ember::tui::ApprovalSlot>> =
        tui_path.then(|| Arc::new(ember::tui::ApprovalSlot::new()));
    let approver: Arc<dyn ember::approver::Approver> = match &approval_slot {
        Some(slot) => Arc::new(ember::tui::TuiApprover {
            mode: config.permission_mode.clone(),
            audit_path: Some(config.data_dir.join("approvals.log")),
            slot: slot.clone(),
        }),
        None => Arc::new(PolicyApprover {
            mode: config.permission_mode.clone(),
            audit_path: Some(config.data_dir.join("approvals.log")),
        }),
    };

    let was_fake = config.fake_model;
    let session = Session::start(config, approver, cli.provider.clone(), cli.model.clone()).await;
    let mut session = match session {
        Ok(s) => s,
        Err(e) => {
            eprintln!("failed to start Ember: {e}");
            if !was_fake && resolve_openrouter_key().is_none() {
                eprintln!("hint: set OPENROUTER_API_KEY or run with --fake for the offline scripted model");
            }
            return 1;
        }
    };

    let code = if let Some(prompt) = cli.once.clone() {
        // Resume first (continuation output precedes the new prompt's reply).
        if let Ok(Some(stats)) = session.resume_pending_jobs().await {
            print_stats("resumed", &stats);
        }
        match session.send_and_drive(&prompt).await {
            Ok(stats) => {
                print_stats("turn", &stats);
                0
            }
            Err(e) => {
                eprintln!("turn failed: {e}");
                1
            }
        }
    } else if cli.resume {
        match session.resume_pending_jobs().await {
            Ok(Some(stats)) => {
                print_stats("resumed", &stats);
                0
            }
            Ok(None) => {
                println!(
                    "Nothing to resume: no pending jobs for thread {}.",
                    session.thread_id()
                );
                0
            }
            Err(e) => {
                eprintln!("resume failed: {e}");
                1
            }
        }
    } else if !tui_tty_available() {
        // Non-TTY stdin/stdout: legacy rustyline REPL, bytes unchanged
        // (T7 parity). The transitional escape-hatch flag was removed
        // in P4 M4; there is no flag-selected REPL any more.
        run_repl(&mut session).await
    } else {
        match run_tui(session, approval_slot).await {
            (Some(returned), code) => {
                session = returned;
                code
            }
            (None, code) => return code,
        }
    };

    session.shutdown().await;
    code
}

fn workflow_flag(args: &[String], name: &str) -> Option<String> {
    let prefix = format!("--{name}=");
    let mut i = 0;
    while i < args.len() {
        if args[i] == format!("--{name}") {
            return args.get(i + 1).cloned();
        }
        if args[i].starts_with(&prefix) {
            return Some(args[i][prefix.len()..].to_string());
        }
        i += 1;
    }
    None
}

/// P2 workflow CLI: DB/filesystem only, no agent runtime. Intercepted in
/// `main` like `__job-worker` so a bare `workflow` token never collides
/// with `--once` prompt parsing.
fn run_workflow_cli(args: &[String]) -> i32 {
    let cmd = match args.first() {
        Some(c) => c.as_str(),
        None => {
            eprintln!(
                "usage: ember workflow <create|snapshot|test|review|approve|promote|preview|external|status|verify-staging> [--run ID] ..."
            );
            return 2;
        }
    };
    let rest = &args[1..];
    let data_dir = resolve_data_dir();
    let db_path = resolve_db_path(&data_dir);
    // Reciprocal mode-separation guard (P5 M1 B2): workflow bypasses
    // build_config, so refuse here before Db::open creates anything.
    // (Compiled out without the `security` feature, T00 Q11.)
    #[cfg(feature = "security")]
    if let Err(e) = ember::security::assert_mode_separation(
        &data_dir,
        &db_path,
        &ember::security::SecurityConfig::resolve(),
    ) {
        eprintln!(
            "workflow: {} code={} next: {}",
            e,
            e.code(),
            e.next_action()
        );
        return 1;
    }
    let db = match Db::open(&db_path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("workflow: cannot open db {}: {e}", db_path.display());
            return 1;
        }
    };
    let root = data_dir.join("workflow");
    let cfg = WorkflowConfig::from_env();
    let run_id = workflow_flag(rest, "run").unwrap_or_default();
    let result: Result<String, String> = (|| match cmd {
        "create" => {
            let kind = workflow_flag(rest, "kind").ok_or("create requires --kind app|service")?;
            let title = workflow_flag(rest, "title").unwrap_or_default();
            let created_by = workflow_flag(rest, "created-by").unwrap_or_else(|| "operator".into());
            let id = ember_workflow::create_run(&db, &kind, &title, &created_by)
                .map_err(|e| e.to_string())?;
            Ok(format!("run={id} kind={kind}"))
        }
        "snapshot" => {
            let source = workflow_flag(rest, "source").ok_or("snapshot requires --source DIR")?;
            let rev =
                ember_workflow::snapshot_artifact(&db, &run_id, &PathBuf::from(&source), &root)
                    .map_err(|e| e.to_string())?;
            Ok(format!("run={run_id} revision={rev}"))
        }
        "test" => {
            let command = workflow_flag(rest, "command").ok_or("test requires --command CMD")?;
            let run = ember_workflow::get_run(&db, &run_id).map_err(|e| e.to_string())?;
            let work = workflow_flag(rest, "workdir")
                .or_else(|| run.artifact_source.clone())
                .unwrap_or_else(|| ".".into());
            let ev = ember_workflow::run_test_evidence(
                &db,
                &run_id,
                &command,
                &PathBuf::from(&work),
                &root.join("evidence"),
                &cfg,
            )
            .map_err(|e| e.to_string())?;
            if ev.status != "pass" {
                return Err(format!(
                    "evidence={} status=fail exit={} command={command}",
                    ev.id,
                    ev.exit_code.unwrap_or(-1)
                ));
            }
            Ok(format!(
                "evidence={} status={} exit={} command={command}",
                ev.id,
                ev.status,
                ev.exit_code.unwrap_or(-1)
            ))
        }
        "review" => {
            let reviewer =
                workflow_flag(rest, "reviewer").ok_or("review requires --reviewer ID")?;
            let verdict = workflow_flag(rest, "verdict").unwrap_or_else(|| "pass".into());
            let summary = workflow_flag(rest, "summary").unwrap_or_default();
            let ev = ember_workflow::record_review_evidence(
                &db, &run_id, &reviewer, &verdict, &summary, &cfg,
            )
            .map_err(|e| e.to_string())?;
            Ok(format!("evidence={} verdict={verdict}", ev.id))
        }
        "approve" => {
            let action = workflow_flag(rest, "action").ok_or("approve requires --action")?;
            let revision =
                workflow_flag(rest, "revision").ok_or("approve requires --revision HASH")?;
            let approver = workflow_flag(rest, "approver").unwrap_or_else(|| "operator".into());
            let id = ember_workflow::approve(&db, &run_id, &action, &approver, &revision)
                .map_err(|e| e.to_string())?;
            Ok(format!("approval={id} action={action} revision={revision}"))
        }
        "promote" => {
            let dep = ember_workflow::promote_to_staging(&db, &run_id, &root.join("staging"))
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "staging deployment={} env={} revision={} verified={} path={}",
                dep.id,
                dep.environment,
                dep.revision_hash,
                dep.verified_hash.as_deref().unwrap_or("none"),
                dep.staging_path
            ))
        }
        "preview" => {
            let dest = ember_workflow::create_private_preview(&db, &run_id, &root.join("previews"))
                .map_err(|e| e.to_string())?;
            Ok(format!("private preview path={}", dest.display()))
        }
        "external" => {
            let action = workflow_flag(rest, "action")
                .ok_or("external requires --action send|publish|dns")?;
            let rec = ember_workflow::authorize_external_action(&db, &run_id, &action)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "external action={} id={} external_effect={} (recorded only, no effect performed)",
                rec.action, rec.id, rec.external_effect
            ))
        }
        "verify-staging" => {
            let verified = ember_workflow::verify_staging(&db, &run_id, &root.join("staging"))
                .map_err(|e| e.to_string())?;
            Ok(format!("staging verified revision={verified}"))
        }
        "status" => ember_workflow::status_summary(&db, &run_id).map_err(|e| e.to_string()),
        other => Err(format!("unknown workflow command '{other}'")),
    })();
    match result {
        Ok(out) => {
            println!("{out}");
            0
        }
        Err(e) => {
            eprintln!("workflow: {e}");
            1
        }
    }
}

/// P5 security CLI (M1 only): `status` + `validate-scope`. Intercepted in
/// `main` before the agent runtime. Creates no personal state; on a scope
/// refusal it writes only a refusal record (code + time, no evidence
/// content) to the separate security database. In M1 it never opens
/// evidence bytes: `validate-scope` proves the gate and the reference to
/// the authorized path, and opens nothing.
#[cfg(feature = "security")]
fn run_security_cli(args: &[String]) -> i32 {
    use ember::security::{
        assert_mode_separation, load_security_settings, Clock, ExpectedScope, FixedClock,
        ScopeError, SecurityConfig, SecurityDb, SystemClock,
    };
    let cmd = match args.first() {
        Some(c) => c.as_str(),
        None => {
            eprintln!(
                "usage: ember security <status|validate-scope> [--json] [--manifest PATH --root DIR --input REL --revision REV [--owner ID --workspace-id ID] [--activity import] [--now UNIX (test-only FixedClock; requires EMBER_SECURITY_ALLOW_FIXED_CLOCK=1)]]"
            );
            return 2;
        }
    };
    let rest = &args[1..];
    let json = rest.iter().any(|a| a == "--json");
    let cfg = SecurityConfig::resolve();
    let personal_dir = resolve_data_dir();
    let personal_db = resolve_db_path(&personal_dir);
    if let Err(e) = assert_mode_separation(&personal_dir, &personal_db, &cfg) {
        eprintln!(
            "security: {} code={} next: {}",
            e,
            e.code(),
            e.next_action()
        );
        return 1;
    }
    let record_refusal =
        |err: &ScopeError, hash: Option<&str>, at: i64| match SecurityDb::open(&cfg.db_path) {
            Ok(db) => {
                if let Err(re) = db.record_refusal(err.code(), hash, at) {
                    eprintln!("security: refusal record failed: {re}");
                }
            }
            Err(re) => eprintln!("security: refusal record unavailable: {re}"),
        };
    match cmd {
        "status" => {
            let db_exists = cfg.db_path.exists();
            let settings_exists = cfg.settings_path.exists();
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "mode": "security",
                        "security_data_root": cfg.data_dir.display().to_string(),
                        "security_db": cfg.db_path.display().to_string(),
                        "security_settings": cfg.settings_path.display().to_string(),
                        "db_exists": db_exists,
                        "settings_exists": settings_exists,
                        "evidence_opened": false,
                    })
                );
            } else {
                println!("mode: security");
                println!("security_data_root: {}", cfg.data_dir.display());
                println!("security_db: {}", cfg.db_path.display());
                println!("security_settings: {}", cfg.settings_path.display());
                println!("db_exists: {db_exists}");
                println!("settings_exists: {settings_exists}");
            }
            0
        }
        "validate-scope" => {
            let usage = "validate-scope requires --manifest PATH --root DIR --input REL --revision REV [--owner ID --workspace-id ID] [--now UNIX (test-only; requires EMBER_SECURITY_ALLOW_FIXED_CLOCK=1)]";
            let (manifest, root, input, revision) = {
                let m = workflow_flag(rest, "manifest");
                let r = workflow_flag(rest, "root");
                let i = workflow_flag(rest, "input");
                let rev = workflow_flag(rest, "revision");
                match (m, r, i, rev) {
                    (Some(m), Some(r), Some(i), Some(rev)) => (m, r, i, rev),
                    _ => {
                        eprintln!("security: {usage}");
                        return 2;
                    }
                }
            };
            let owner_flag = workflow_flag(rest, "owner");
            let workspace_flag = workflow_flag(rest, "workspace-id");
            let activity = workflow_flag(rest, "activity").unwrap_or_else(|| "import".into());
            let now_opt = match workflow_flag(rest, "now") {
                Some(v) => match v.parse::<i64>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        eprintln!("security: --now must be unix seconds");
                        return 2;
                    }
                },
                None => None,
            };
            // `--now` selects the injectable FixedClock. In the CLI it is a
            // test/diagnostic override only — never a silent production
            // clock — so it requires an explicit env opt-in, is labeled in
            // every output, and never pollutes the audit row timestamp.
            if now_opt.is_some()
                && std::env::var("EMBER_SECURITY_ALLOW_FIXED_CLOCK")
                    .ok()
                    .as_deref()
                    != Some("1")
            {
                eprintln!(
                    "security: --now is a test-only FixedClock override; set EMBER_SECURITY_ALLOW_FIXED_CLOCK=1 to enable it"
                );
                return 2;
            }
            let clock_source = if now_opt.is_some() {
                "fixed_test_override"
            } else {
                "system"
            };
            let audit_at = SystemClock.now_unix();
            let emit_refused = |e: &ScopeError, hash: Option<&str>, vnow: i64| {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "mode": "security",
                            "result": "refused",
                            "code": e.code(),
                            "error": e.to_string(),
                            "next_action": e.next_action(),
                            "manifest_hash": hash,
                            "clock_source": clock_source,
                            "validation_now_unix": vnow,
                            "evidence_opened": false,
                        })
                    );
                } else {
                    eprintln!(
                        "security: scope refused code={} error={} next: {} clock_source={} validation_now_unix={}{}",
                        e.code(),
                        e,
                        e.next_action(),
                        clock_source,
                        vnow,
                        hash.map(|h| format!(" manifest_hash={h}"))
                            .unwrap_or_default()
                    );
                }
            };
            // Authoritative expected owner/workspace come from the
            // security-root settings file (fail closed if missing or
            // malformed). `--owner`/`--workspace-id` are optional
            // assertions only: a flag conflicting with settings refuses
            // before the manifest is read, and never overrides settings.
            let settings = match load_security_settings(&cfg.settings_path) {
                Ok(s) => s,
                Err(e) => {
                    let vnow = now_opt.unwrap_or(audit_at);
                    record_refusal(&e, None, audit_at);
                    emit_refused(&e, None, vnow);
                    return 1;
                }
            };
            for (flag_val, configured, label) in [
                (&owner_flag, &settings.owner, "owner"),
                (&workspace_flag, &settings.workspace_id, "workspace-id"),
            ] {
                if let Some(fv) = flag_val {
                    if fv != configured {
                        let e = ScopeError::Settings(format!(
                            "--{label} conflicts with configured security settings {label}"
                        ));
                        let vnow = now_opt.unwrap_or(audit_at);
                        record_refusal(&e, None, audit_at);
                        emit_refused(&e, None, vnow);
                        return 1;
                    }
                }
            }
            let root_path = PathBuf::from(&root);
            let expected = ExpectedScope {
                owner: &settings.owner,
                workspace_id: &settings.workspace_id,
                authorized_root: &root_path,
            };
            // Validate once (manifest read only), then gate activity/input
            // with a no-read opener. Evidence bytes are never opened in M1.
            let (validated, at) = {
                let clock_box: Box<dyn ember::security::Clock> = match now_opt {
                    Some(n) => Box::new(FixedClock(n)),
                    None => Box::new(SystemClock),
                };
                let a = clock_box.now_unix();
                match ember::security::load_and_validate_detailed(
                    &PathBuf::from(&manifest),
                    &expected,
                    &*clock_box,
                ) {
                    Ok(v) => {
                        let hash = v.manifest_hash().to_owned();
                        // Full gate re-check (activity/input) with no-read opener.
                        match v.with_evidence(&activity, &input, &revision, |p| p) {
                            Ok(_) => (Ok(v), a),
                            Err(e) => (
                                Err(ember::security::ScopeFailure {
                                    error: e,
                                    manifest_hash: Some(hash),
                                }),
                                a,
                            ),
                        }
                    }
                    Err(f) => (Err(f), a),
                }
            };
            match validated {
                Ok(v) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "mode": "security",
                                "result": "valid",
                                "manifest_hash": v.manifest_hash(),
                                "owner": v.owner(),
                                "workspace_id": v.workspace_id(),
                                "clock_source": clock_source,
                                "validation_now_unix": at,
                                "evidence_opened": false,
                            })
                        );
                    } else {
                        println!("mode: security");
                        println!("result: valid");
                        println!("manifest_hash: {}", v.manifest_hash());
                        println!("clock_source: {clock_source}");
                        println!("validation_now_unix: {at}");
                        println!("evidence_opened: false");
                    }
                    0
                }
                Err(f) => {
                    record_refusal(&f.error, f.manifest_hash.as_deref(), audit_at);
                    emit_refused(&f.error, f.manifest_hash.as_deref(), at);
                    1
                }
            }
        }
        other => {
            eprintln!("security: unknown command '{other}' (expected status|validate-scope)");
            2
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // Internal worker mode: must not start the agent runtime.
    if args.get(1).map(|s| s.as_str()) == Some("__job-worker") {
        std::process::exit(run_job_worker(&args[2..]));
    }
    // P5 security mode (M1): intercepted before parse_cli/agent runtime,
    // like `workflow`. Never resolves personal credentials or personal Db.
    // T00 Q11: frozen behind the `security` cargo feature (default off).
    #[cfg(feature = "security")]
    if args.get(1).map(|s| s.as_str()) == Some("security") {
        std::process::exit(run_security_cli(&args[2..]));
    }
    #[cfg(not(feature = "security"))]
    if args.get(1).map(|s| s.as_str()) == Some("security") {
        eprintln!("ember: security mode is not compiled in (build with --features security)");
        std::process::exit(2);
    }
    // P2 workflow mode: must not start the agent runtime.
    if args.get(1).map(|s| s.as_str()) == Some("workflow") {
        std::process::exit(run_workflow_cli(&args[2..]));
    }
    let _ = std::io::stdout().flush();
    let cli = match parse_cli(&args[1..]) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            print_help();
            std::process::exit(2);
        }
    };
    if cli.help {
        print_help();
        return;
    }
    if cli.version {
        println!("ember {VERSION}");
        return;
    }
    // Self-update mode: must not start the agent runtime/session.
    let update_args = cli.update.then_some((cli.update_check, cli.update_force));
    // Keep referenced constants honest about the default provider wiring.
    let _ = SCRIPTED_MODEL_ID;
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ember: cannot start tokio runtime: {e}");
            std::process::exit(2);
        }
    };
    let local = tokio::task::LocalSet::new();
    let code = local.block_on(&runtime, async move {
        match update_args {
            Some((check, force)) => ember::update::run_update_cli(check, force).await,
            None => run_async(cli).await,
        }
    });
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::parse_cli;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_update_subcommand_and_flags() {
        let cli = parse_cli(&args(&["update"])).unwrap();
        assert!(cli.update && !cli.update_check && !cli.update_force);

        let cli = parse_cli(&args(&["update", "--check"])).unwrap();
        assert!(cli.update && cli.update_check && !cli.update_force);

        let cli = parse_cli(&args(&["update", "--force", "--check"])).unwrap();
        assert!(cli.update && cli.update_force && cli.update_check);

        // Flags may precede the subcommand, like other flags anywhere.
        let cli = parse_cli(&args(&["--check", "update"])).unwrap();
        assert!(cli.update && cli.update_check);

        let cli = parse_cli(&args(&["--update"])).unwrap();
        assert!(cli.update);

        let cli = parse_cli(&args(&["update", "--help"])).unwrap();
        assert!(cli.update && cli.help);
    }

    #[test]
    fn parse_update_rejects_misuse() {
        assert!(parse_cli(&args(&["--check"])).is_err());
        assert!(parse_cli(&args(&["--force"])).is_err());
        assert!(parse_cli(&args(&["update", "extra"])).is_err());
        assert!(parse_cli(&args(&["update", "--once", "hi"])).is_err());
        assert!(parse_cli(&args(&["--bogus"])).is_err());
    }

    #[test]
    fn parse_once_prompt_starting_with_update_is_preserved() {
        let cli = parse_cli(&args(&["--once", "update", "the", "code"])).unwrap();
        assert!(!cli.update);
        assert_eq!(cli.once.as_deref(), Some("update the code"));
    }

    #[test]
    fn parse_version_flag() {
        let cli = parse_cli(&args(&["--version"])).unwrap();
        assert!(cli.version);
    }
}
