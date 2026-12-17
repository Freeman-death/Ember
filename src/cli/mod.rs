pub(crate) mod args;
pub(crate) mod daemon_cmd;
pub(crate) mod doctor;
pub(crate) mod eval_cmd;
pub(crate) mod import_cmd;
pub(crate) mod models;
pub(crate) mod once;
pub(crate) mod profile_cmd;
pub(crate) mod repl;
pub(crate) mod roles_cmd;
pub(crate) mod run_cmd;
pub(crate) mod security_cmd;
pub(crate) mod snapshots;
pub(crate) mod tui_client;
pub(crate) mod tui_driver;
pub(crate) mod tui_host;
pub(crate) mod workflow_cmd;
mod workflow_def_cmd;

use ember::agent::{model::initial_provider_id, Session};
use ember::approver::PolicyApprover;
use ember::config::{
    env_flag, resolve_data_dir, resolve_db_path, resolve_openrouter_key, resolve_user_skills_dir,
    AppConfig, BudgetConfig,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use args::Cli;
use doctor::run_doctor;
use models::run_list_models;
use once::{run_once, run_resume};
use repl::run_repl;
use tui_host::{run_tui, tui_tty_available};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, thiserror::Error)]
pub(crate) enum BuildConfigError {
    #[error("workspace must be an accessible directory. Set --workspace or EMBER_WORKSPACE")]
    Workspace,
    #[error("EMBER_PERMISSION_MODE must be ask, allow, or deny")]
    PermissionMode,
    #[cfg(feature = "security")]
    #[error(transparent)]
    ModeSeparation(#[from] ember::security::ScopeError),
}

impl BuildConfigError {
    fn report(&self) -> i32 {
        // Scope errors can embed absolute paths. Preserve the sanitized
        // personal-mode diagnostic and its existing exit status.
        #[cfg(feature = "security")]
        if let Self::ModeSeparation(e) = self {
            eprintln!(
                "personal: mode separation violated code={} next: {}",
                e.code(),
                e.next_action()
            );
            return 1;
        }
        eprintln!("ember: {self}.");
        2
    }
}

pub(crate) fn build_config(
    cli: &Cli,
    check_workspace: bool,
) -> Result<AppConfig, BuildConfigError> {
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
    if check_workspace {
        ember::tools::local::Workspace::new(workspace.clone())
            .root_dir()
            .map_err(|_| BuildConfigError::Workspace)?;
    }
    let fake = cli.fake || env_flag("EMBER_FAKE_MODEL");
    let permission_mode = resolve_permission_mode(cli)?;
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

fn resolve_permission_mode(cli: &Cli) -> Result<String, BuildConfigError> {
    if let Some(mode) = &cli.permission_mode {
        return Ok(mode.clone());
    }
    match std::env::var("EMBER_PERMISSION_MODE") {
        Ok(mode) if args::valid_permission_mode(&mode) => Ok(mode),
        Ok(mode) if mode.is_empty() => Ok("ask".into()),
        Err(std::env::VarError::NotPresent) => Ok("ask".into()),
        _ => Err(BuildConfigError::PermissionMode),
    }
}

pub(crate) async fn run_async(cli: Cli) -> i32 {
    let config = match build_config(&cli, !(cli.doctor || cli.list_models)) {
        Ok(c) => c,
        Err(e) => return e.report(),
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

    if tui_path {
        if let Some(code) = try_attach_tui(&config).await {
            return code;
        }
    }
    if (tui_path || cli.once.is_some())
        && report_missing_credentials(&config, cli.provider.as_deref())
    {
        return 1;
    }
    let approval_slot: Option<Arc<ember::tui::ApprovalSlot>> =
        tui_path.then(|| Arc::new(ember::tui::ApprovalSlot::new()));
    let approver = personal_approver(&config, approval_slot.as_ref());

    let was_fake = config.fake_model;
    let session = if tui_path {
        Session::start_for_tui(config, approver, cli.provider.clone(), cli.model.clone()).await
    } else {
        Session::start(config, approver, cli.provider.clone(), cli.model.clone()).await
    };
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

    let code = if let Some(prompt) = cli.once.as_deref() {
        run_once(&mut session, prompt).await
    } else if cli.resume {
        run_resume(&mut session).await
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

fn personal_approver(
    config: &AppConfig,
    approval_slot: Option<&Arc<ember::tui::ApprovalSlot>>,
) -> Arc<dyn ember::approver::Approver> {
    match approval_slot {
        Some(slot) => Arc::new(ember::tui::TuiApprover {
            mode: config.permission_mode.clone(),
            audit_path: Some(config.data_dir.join("approvals.log")),
            slot: slot.clone(),
        }),
        None => Arc::new(PolicyApprover {
            mode: config.permission_mode.clone(),
            audit_path: Some(config.data_dir.join("approvals.log")),
        }),
    }
}

/// Only the interactive TTY path reaches this probe. A stale socket falls
/// back locally, while a live incompatible daemon fails closed.
async fn try_attach_tui(config: &AppConfig) -> Option<i32> {
    let socket = ember::daemon::control::ControlConfig::resolve(&config.data_dir).socket_path;
    if !socket.exists() {
        return None;
    }
    match ember::daemon::client::probe_session(&socket).await {
        Ok(_) => Some(tui_client::run_tui_client(&socket, config.fake_model).await),
        Err(ember::daemon::client::ClientError::NotRunning)
        | Err(ember::daemon::client::ClientError::Connect) => {
            eprintln!(
                "ember: daemon control socket is stale or refused; \
                 running in-process (start `ember daemon` to attach)"
            );
            None
        }
        Err(e) => {
            eprintln!("ember: the running daemon is incompatible with this TUI client: {e}");
            Some(1)
        }
    }
}

fn report_missing_credentials(config: &AppConfig, cli_provider: Option<&str>) -> bool {
    let settings = config.current_settings();
    let provider = initial_provider_id(
        config.fake_model,
        cli_provider,
        settings.provider_id.as_deref(),
    );
    if provider != ember::provider::OPENROUTER_PROVIDER_ID || resolve_openrouter_key().is_some() {
        return false;
    }
    eprintln!(
        "OpenRouter configuration needed.\n\
         Set OPENROUTER_API_KEY and restart Ember.\n\
         For offline use, run ember --fake --provider scripted."
    );
    true
}
