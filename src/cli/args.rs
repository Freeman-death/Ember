use std::path::PathBuf;

use super::VERSION;

#[derive(Default)]
pub(crate) struct Cli {
    pub(crate) once: Option<String>,
    pub(crate) resume: bool,
    pub(crate) doctor: bool,
    pub(crate) list_models: bool,
    pub(crate) models_limit: usize,
    pub(crate) help: bool,
    pub(crate) workspace: Option<PathBuf>,
    pub(crate) provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) permission_mode: Option<String>,
    pub(crate) fake: bool,
    pub(crate) update: bool,
    pub(crate) update_check: bool,
    pub(crate) update_force: bool,
    pub(crate) version: bool,
}

pub(crate) fn print_help() {
    println!("Ember {VERSION} — personal coding agent on the Hydro Infinity runtime\n");
    println!("Usage:");
    println!("  ember                          interactive TUI on a terminal, line-based REPL with piped input or output");
    println!("  ember --once \"<prompt>\"        send one prompt and exit");
    println!("  ember --resume                 deliver pending job results for the saved thread, then exit");
    println!("                                  Use /sessions in the TUI to reopen conversation history.");
    println!("  ember daemon [--foreground] [--http <host:port>]  run the durable event-queue worker (control socket <data-dir>/ember.sock, SIGTERM drains <=30s)");
    println!("  ember status                  daemon health, pause state and event tallies");
    println!(
        "  ember pause [<run>|--all] [--now]  pause a run's queue (--now = interrupt immediately)"
    );
    println!("  ember resume [<run>|--all]    resume a paused run's queue");
    println!("  ember events [--run <id>] [--follow]  list/stream queued events");
    println!("  ember profile <command>       list, use, create or edit agent prompt profiles");
    println!("  ember workflow <cmd> ...       P2 app/service workflow (create|snapshot|test|review|approve|promote|preview|external|status|verify-staging)");
    println!("  ember import hermes [--skills] [--env]  copy Hermes skills/key into ~/.config/ember (explicit, one-time)");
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

enum FlagStep {
    ConsumedOne,
    ConsumedTwo,
    UnknownFlag(String),
    Bare(String),
}

fn step_cli_flag(
    args: &[String],
    i: usize,
    cli: &mut Cli,
    want_once: &mut bool,
) -> Result<FlagStep, String> {
    let a = args[i].as_str();
    let (key, inline_value) = match a.split_once('=') {
        Some((key, value)) => (key, Some(value)),
        None => (a, None),
    };
    if matches!(
        key,
        "--limit" | "--workspace" | "--provider" | "--model" | "--permission-mode"
    ) {
        let value = inline_value
            .or_else(|| {
                args.get(i + 1)
                    .map(String::as_str)
                    .filter(|arg| !arg.starts_with("--") && *arg != "-h")
            })
            .filter(|arg| !arg.is_empty())
            .ok_or_else(|| format!("{key} requires a value"))?;
        match key {
            "--limit" => {
                cli.models_limit = value
                    .parse()
                    .map_err(|_| "--limit requires a nonnegative integer")?;
            }
            "--workspace" => cli.workspace = Some(PathBuf::from(value)),
            "--provider" => cli.provider = Some(value.to_owned()),
            "--model" => cli.model = Some(value.to_owned()),
            "--permission-mode" => {
                if !valid_permission_mode(value) {
                    return Err("--permission-mode must be ask, allow, or deny".into());
                }
                cli.permission_mode = Some(value.to_owned());
            }
            _ => return Err(format!("unknown argument: {key}")),
        }
        return Ok(if inline_value.is_some() {
            FlagStep::ConsumedOne
        } else {
            FlagStep::ConsumedTwo
        });
    }
    match a {
        "-h" | "--help" | "help" => cli.help = true,
        "--once" => *want_once = true,
        "--resume" => cli.resume = true,
        "--doctor" => cli.doctor = true,
        "--models" => cli.list_models = true,
        "--fake" => cli.fake = true,
        "--update" => cli.update = true,
        "--check" => cli.update_check = true,
        "--force" => cli.update_force = true,
        "--version" => cli.version = true,
        other if other.starts_with("--") => return Ok(FlagStep::UnknownFlag(other.to_string())),
        other => return Ok(FlagStep::Bare(other.to_string())),
    }
    Ok(FlagStep::ConsumedOne)
}

pub(super) fn valid_permission_mode(mode: &str) -> bool {
    matches!(mode, "ask" | "allow" | "deny")
}

fn finalize_cli(mut cli: Cli, want_once: bool, prompt_words: &[String]) -> Result<Cli, String> {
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

pub(crate) fn parse_cli(args: &[String]) -> Result<Cli, String> {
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
        match step_cli_flag(args, i, &mut cli, &mut want_once)? {
            FlagStep::ConsumedOne => i += 1,
            FlagStep::ConsumedTwo => i += 2,
            FlagStep::UnknownFlag(other) => return Err(format!("unknown argument: {other}")),
            FlagStep::Bare(other) => {
                // `update` subcommand: only as the first bare token and not
                // after `--once` (so `--once update the code` stays a prompt).
                if other == "update" && !cli.update && !want_once && prompt_words.is_empty() {
                    cli.update = true;
                } else {
                    prompt_words.push(other);
                }
                i += 1;
            }
        }
    }
    finalize_cli(cli, want_once, &prompt_words)
}

pub(crate) fn workflow_flag(args: &[String], name: &str) -> Option<String> {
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
