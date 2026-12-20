//! `ember daemon` (slice 4) and the control-socket subcommands
//! `status` / `pause` / `resume` / `events` (T01 slice 5, step 5).
//!
//! Service managers (systemd `Type=simple`, Docker) own backgrounding,
//! so `ember daemon` deliberately does **not** double-fork: it stays in
//! the foreground, logs JSON to `<data-dir>/logs/daemon.log`, and exits
//! 0 after a clean SIGTERM/SIGINT/drain. The lock is taken before the
//! database is opened, so a second instance fails fast with a clear
//! message instead of racing the first.
//!
//! The operational subcommands are thin clients: they never open the
//! database or start a `Session` (T01 slice-5 decision), they connect to
//! the control socket and print what the daemon says.

use super::args::Cli;
use ember::approver::Approver;
use ember::config::resolve_data_dir;
use ember::daemon::client::{self, ClientError};
use ember::daemon::control::ControlConfig;
use ember::daemon::protocol::{Request, Response, StatusResult};
use ember::daemon::{Daemon, DaemonConfig};
use ember::dispatcher::{DispatcherConfig, HandlerRegistry};
use std::path::PathBuf;
use std::sync::Arc;

// ------------------------------------------------------------------ daemon

pub(crate) fn run_daemon_cli(args: &[String]) -> i32 {
    let mut foreground = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            // The daemon is always a foreground loop; the flag is
            // accepted so units and docs can be explicit about it.
            "--foreground" => foreground = true,
            // Slice 7: record the requested HTTP ingress bind. The
            // daemon binds it only in `http-ingress` builds (and
            // fails closed otherwise; see `Daemon::open`).
            "--http" => match args.get(i + 1) {
                Some(addr) => {
                    std::env::set_var("EMBER_DAEMON_HTTP", addr);
                    i += 1;
                }
                None => {
                    eprintln!("ember daemon: --http requires an address (host:port)");
                    print_daemon_usage();
                    return 2;
                }
            },
            other if other.starts_with("--http=") => {
                let addr = other.trim_start_matches("--http=");
                std::env::set_var("EMBER_DAEMON_HTTP", addr);
            }
            "-h" | "--help" => {
                print_daemon_usage();
                return 0;
            }
            other => {
                eprintln!("ember daemon: unknown argument '{other}'");
                print_daemon_usage();
                return 2;
            }
        }
        i += 1;
    }
    let _ = foreground;
    let cli = Cli::default();
    let app = match super::build_config(&cli, false) {
        Ok(app) => app,
        Err(_) => {
            // Sanitized boundary: the raw error can embed configured
            // absolute paths.
            eprintln!("ember daemon: cannot resolve configuration (data dir / mode separation)");
            return 1;
        }
    };
    let hub = std::sync::Arc::new(ember::daemon::session::SessionHub::new());
    let approver: Arc<dyn Approver> = Arc::new(ember::daemon::session::DaemonApprover {
        mode: app.permission_mode.clone(),
        audit_path: Some(app.data_dir.join("approvals.log")),
        hub: hub.clone(),
    });
    let config = DaemonConfig::from_env(app.data_dir.clone(), DispatcherConfig::from_env());
    let http_bind = config.http_bind.clone();
    let daemon = match Daemon::open_with_runner_and_hub(
        config,
        app,
        webhook_registry(),
        approver,
        None,
        Some(hub),
    ) {
        Ok(daemon) => daemon,
        Err(e) => {
            eprintln!("ember daemon: {e}");
            return 1;
        }
    };
    eprintln!(
        "ember daemon: foreground (pid {}), control socket: {}, log: {}",
        std::process::id(),
        daemon.socket_path().display(),
        daemon.log_path().display()
    );
    if let Some(bind) = &http_bind {
        eprintln!("ember daemon: HTTP ingress listener on {bind}");
    }
    match daemon.run() {
        Ok(exit) => {
            eprintln!("ember daemon: stopped ({})", exit.as_str());
            0
        }
        Err(e) => {
            eprintln!("ember daemon: {e}");
            1
        }
    }
}

/// Slice 7: webhook events are claimed by an acknowledge-only
/// handler (the enqueue is the durable effect; channels are T12).
/// Without the `http-ingress` feature the registry stays empty and
/// `--http` fails closed in `Daemon::open` instead.
fn webhook_registry() -> HandlerRegistry {
    #[cfg(feature = "http-ingress")]
    let mut registry = HandlerRegistry::new();
    #[cfg(not(feature = "http-ingress"))]
    let registry = HandlerRegistry::new();
    #[cfg(feature = "http-ingress")]
    {
        let handler: Arc<dyn ember::dispatcher::EventHandler> =
            Arc::new(ember::daemon::ingress::WebhookHandler);
        registry.register(&handler);
    }
    registry
}

fn print_daemon_usage() {
    println!("Usage: ember daemon [--foreground] [--http <host:port>]");
    println!();
    println!("Runs the durable event-queue worker in the foreground until SIGTERM/SIGINT");
    println!("or a `shutdown` control command.");
    println!("Single instance per data dir (flock on <data-dir>/ember.lock).");
    println!("Control socket: <data-dir>/ember.sock (EMBER_DAEMON_SOCKET), mode 0600.");
    println!("SIGTERM drains in-flight work (<=30 s, EMBER_DAEMON_DRAIN_SECS) and exits;");
    println!("unfinished claims keep their leases and are reclaimed on the next start.");
    println!("--http <host:port> binds the daemon-hosted ingress listener (T01 slice 7):");
    println!("requires a --features http-ingress build and EMBER_INGRESS_TOKEN (>=16 chars);");
    println!("without the feature --http fails closed instead of being ignored. Webhook");
    println!("deliveries enqueue webhook.* events; any legacy ingress.db is imported first.");
    println!("Logs: <data-dir>/logs/daemon.log (JSON lines, bounded rotation,");
    println!("EMBER_DAEMON_LOG_MAX_BYTES / EMBER_DAEMON_LOG_BACKUPS).");
}

// --------------------------------------------------------------- subcommands

pub(crate) fn run_status_cli(args: &[String]) -> i32 {
    if let Some(code) = help_or_bad_args("status", args, print_status_usage) {
        return code;
    }
    let rt = match cli_runtime() {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    let path = socket_path();
    let frames = rt.block_on(client::run_command(&path, &new_id(), Request::Status));
    match frames {
        Ok(frames) => match client::reply_value(&frames) {
            Ok(value) => print_status(&value),
            Err(e) => report("status", &e),
        },
        Err(e) => report("status", &e),
    }
}

pub(crate) fn run_pause_cli(args: &[String]) -> i32 {
    let (target, now) = match parse_target(args, "pause", print_pause_usage) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let request = match target {
        Target::All => Request::GlobalPause,
        Target::Run(run_id) => Request::RunPause { run_id, now },
    };
    run_simple("pause", request)
}

pub(crate) fn run_resume_cli(args: &[String]) -> i32 {
    let (target, now) = match parse_target(args, "resume", print_resume_usage) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    if now {
        eprintln!("ember resume: --now is only meaningful for `pause`");
        print_resume_usage();
        return 2;
    }
    let request = match target {
        Target::All => Request::GlobalResume,
        Target::Run(run_id) => Request::RunResume { run_id },
    };
    run_simple("resume", request)
}

pub(crate) fn run_events_cli(args: &[String]) -> i32 {
    let mut run_id: Option<String> = None;
    let mut follow = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run" => match args.get(i + 1) {
                Some(id) => {
                    run_id = Some(id.clone());
                    i += 1;
                }
                None => {
                    eprintln!("ember events: --run requires an id");
                    print_events_usage();
                    return 2;
                }
            },
            "--follow" | "-f" => follow = true,
            "-h" | "--help" => {
                print_events_usage();
                return 0;
            }
            other if other.starts_with("--run=") => {
                run_id = Some(other.trim_start_matches("--run=").to_string());
            }
            other => {
                eprintln!("ember events: unknown argument '{other}'");
                print_events_usage();
                return 2;
            }
        }
        i += 1;
    }
    let rt = match cli_runtime() {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    let path = socket_path();
    let request = Request::EventsTail { run_id, follow };
    rt.block_on(async move {
        let mut client = match client::ControlClient::connect(&path).await {
            Ok(client) => client,
            Err(e) => return report("events", &e),
        };
        let env = ember::daemon::protocol::RequestEnvelope::new(new_id(), request);
        if let Err(e) = client.send(&env).await {
            return report("events", &e);
        }
        loop {
            match client.read_frame().await {
                Ok(frame) => {
                    let is_end = frame.is_end();
                    print_event_frame(&frame);
                    if let Response::Error { code, message } = &frame.body {
                        eprintln!("ember events: {message} ({code:?})");
                        return 1;
                    }
                    if is_end {
                        return 0;
                    }
                    if !follow {
                        return 0;
                    }
                }
                Err(ClientError::Transport) => {
                    // Disconnect behaviour: the daemon stopped or the
                    // socket closed; end the stream cleanly.
                    if follow {
                        eprintln!("ember events: stream ended (daemon disconnected)");
                        return 0;
                    }
                    return report("events", &ClientError::Transport);
                }
                Err(e) => return report("events", &e),
            }
        }
    })
}

enum Target {
    All,
    Run(String),
}

/// Parse `[run|--all] [--now]` for `pause`/`resume`.
fn parse_target(args: &[String], verb: &str, usage: fn()) -> Result<(Target, bool), i32> {
    let mut all = false;
    let mut now = false;
    let mut run: Option<String> = None;
    for arg in args {
        match arg.as_str() {
            "--all" => all = true,
            "--now" => now = true,
            "-h" | "--help" => {
                usage();
                return Err(0);
            }
            other if other.starts_with('-') => {
                eprintln!("ember {verb}: unknown argument '{other}'");
                usage();
                return Err(2);
            }
            other => {
                if run.is_some() {
                    eprintln!("ember {verb}: at most one run id may be given");
                    usage();
                    return Err(2);
                }
                run = Some(other.to_string());
            }
        }
    }
    match (all, run) {
        (true, Some(_)) => {
            eprintln!("ember {verb}: use either a run id or --all, not both");
            usage();
            Err(2)
        }
        (true, None) => Ok((Target::All, now)),
        (false, Some(run_id)) => Ok((Target::Run(run_id), now)),
        (false, None) => {
            eprintln!("ember {verb}: a run id or --all is required");
            usage();
            Err(2)
        }
    }
}

fn run_simple(verb: &str, request: Request) -> i32 {
    let rt = match cli_runtime() {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    let path = socket_path();
    let frames = rt.block_on(client::run_command(&path, &new_id(), request));
    match frames {
        Ok(frames) => match client::reply_value(&frames) {
            Ok(value) => {
                println!("{}", serde_json::to_string(&value).unwrap_or_default());
                0
            }
            Err(e) => report(verb, &e),
        },
        Err(e) => report(verb, &e),
    }
}

/// Handle the shared `-h`/`--help` and no-extra-args rules for a
/// zero-argument subcommand. Returns `Some(exit_code)` when handled.
fn help_or_bad_args(verb: &str, args: &[String], usage: fn()) -> Option<i32> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        usage();
        return Some(0);
    }
    if let Some(other) = args.first() {
        eprintln!("ember {verb}: unexpected argument '{other}'");
        usage();
        return Some(2);
    }
    None
}

pub(super) fn cli_runtime() -> Result<tokio::runtime::Runtime, i32> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| {
            eprintln!("ember: cannot start the control client runtime");
            2
        })
}

pub(super) fn socket_path() -> PathBuf {
    ControlConfig::resolve(&resolve_data_dir()).socket_path
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn report(verb: &str, error: &ClientError) -> i32 {
    eprintln!("ember {verb}: {error}");
    1
}

fn print_status(value: &serde_json::Value) -> i32 {
    let Ok(status) = serde_json::from_value::<StatusResult>(value.clone()) else {
        println!("{}", serde_json::to_string(value).unwrap_or_default());
        return 0;
    };
    println!("daemon pid:       {}", status.pid);
    println!("version:          {}", status.daemon_version);
    println!("protocol:         {}", status.protocol_version);
    println!("socket:           {}", status.socket);
    println!("global paused:    {}", status.global_paused);
    println!("turn active:      {}", status.turn_active);
    if status.paused_runs.is_empty() {
        println!("paused runs:      (none)");
    } else {
        println!("paused runs:      {}", status.paused_runs.join(", "));
    }
    println!(
        "events:           pending={} claimed={} done={} failed={} dead={}",
        status.events.pending,
        status.events.claimed,
        status.events.done,
        status.events.failed,
        status.events.dead
    );
    0
}

fn print_event_frame(frame: &ember::daemon::protocol::ResponseEnvelope) {
    if let Response::Stream { event } = &frame.body {
        println!(
            "[{}] {} {} run={} attempts={}",
            event.id,
            event.status,
            event.kind,
            event.run_id.as_deref().unwrap_or("-"),
            event.attempts
        );
    } else if let Response::Reply { result } = &frame.body {
        if let Some(events) = result.get("events").and_then(|e| e.as_array()) {
            for event in events {
                println!("{}", serde_json::to_string(event).unwrap_or_default());
            }
        } else {
            println!("{}", serde_json::to_string(result).unwrap_or_default());
        }
    }
}

fn print_status_usage() {
    println!("Usage: ember status");
    println!();
    println!("Print daemon health, pause state and event tallies via the control socket.");
}

fn print_pause_usage() {
    println!("Usage: ember pause [<run-id> | --all] [--now]");
    println!();
    println!("Pause a run's event queue (--all pauses every run).");
    println!("Soft pause (default) lets the in-flight tool call finish, then interrupts;");
    println!("--now interrupts immediately and persists the interruption.");
}

fn print_resume_usage() {
    println!("Usage: ember resume [<run-id> | --all]");
    println!();
    println!("Resume a paused run's event queue (--all resumes every run).");
}

fn print_events_usage() {
    println!("Usage: ember events [--run <id>] [--follow]");
    println!();
    println!("List queued events, optionally for one run.");
    println!("--follow streams new events as JSON lines until the daemon stops or the");
    println!("connection drops.");
}
