//! `ember daemon` — supervised foreground loop (T01 slice 4, step 4).
//!
//! Service managers (systemd `Type=simple`, Docker) own backgrounding,
//! so this command deliberately does **not** double-fork: it stays in
//! the foreground, logs JSON to `<data-dir>/logs/daemon.log`, and exits
//! 0 after a clean SIGTERM/SIGINT drain. The lock is taken before the
//! database is opened, so a second instance fails fast with a clear
//! message instead of racing the first.
//!
//! Slice 4 registers no event handlers yet (they arrive with slices 5–7
//! and T02/T03); the dispatcher therefore drains the queue into
//! `failed`/`dead` rows exactly as its own contract says, and the
//! process mechanics (lock, runtimes, drain, logs) are what this command
//! proves.

use super::args::Cli;
use ember::approver::{Approver, PolicyApprover};
use ember::daemon::{Daemon, DaemonConfig};
use ember::dispatcher::{DispatcherConfig, HandlerRegistry};
use std::sync::Arc;

pub(crate) fn run_daemon_cli(args: &[String]) -> i32 {
    let mut foreground = false;
    for arg in args {
        match arg.as_str() {
            // The daemon is always a foreground loop; the flag is
            // accepted so units and docs can be explicit about it.
            "--foreground" => foreground = true,
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            other => {
                eprintln!("ember daemon: unknown argument '{other}'");
                print_usage();
                return 2;
            }
        }
    }
    let _ = foreground;
    let cli = Cli::default();
    let app = match super::build_config(&cli) {
        Ok(app) => app,
        Err(_) => {
            // Sanitized boundary: the raw error can embed configured
            // absolute paths.
            eprintln!("ember daemon: cannot resolve configuration (data dir / mode separation)");
            return 1;
        }
    };
    let approver: Arc<dyn Approver> = Arc::new(PolicyApprover {
        mode: app.permission_mode.clone(),
        audit_path: Some(app.data_dir.join("approvals.log")),
    });
    let config = DaemonConfig::from_env(app.data_dir.clone(), DispatcherConfig::from_env());
    let daemon = match Daemon::open(config, app, HandlerRegistry::new(), approver) {
        Ok(daemon) => daemon,
        Err(e) => {
            eprintln!("ember daemon: {e}");
            return 1;
        }
    };
    eprintln!(
        "ember daemon: foreground (pid {}), log: {}",
        std::process::id(),
        daemon.log_path().display()
    );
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

fn print_usage() {
    println!("Usage: ember daemon [--foreground]");
    println!();
    println!("Runs the durable event-queue worker in the foreground until SIGTERM/SIGINT.");
    println!("Single instance per data dir (flock on <data-dir>/ember.lock).");
    println!("SIGTERM drains in-flight work (<=30 s, EMBER_DAEMON_DRAIN_SECS) and exits;");
    println!("unfinished claims keep their leases and are reclaimed on the next start.");
    println!("Logs: <data-dir>/logs/daemon.log (JSON lines, bounded rotation,");
    println!("EMBER_DAEMON_LOG_MAX_BYTES / EMBER_DAEMON_LOG_BACKUPS).");
}
