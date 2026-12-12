//! ember-ingress — P3 Dokploy staging ingress service.
//!
//! Modes:
//!   ember-ingress                       serve wrapper (see below)
//!   ember-ingress --backup <db> <dst>   consistent SQLite snapshot
//!   ember-ingress --restore <b> <dst>   verified restore to a new file
//!   ember-ingress --healthcheck         GET /healthz to self, exit 0/1
//!
//! Serve mode is a compatibility wrapper (T01 slice 7, D7): it runs
//! `ember daemon --foreground --http <addr>` as a child and forwards
//! SIGTERM/SIGINT to it, so existing deployments keep working while
//! the listener, ledger-as-events and shutdown all live in the
//! daemon. The daemon imports any legacy `ingress.db` rows into its
//! event queue on that startup path. The binary is retained for one
//! full compatibility release, then removed by a separate issue.
//!
//! Serve configuration (environment, inherited by the daemon child):
//!   EMBER_INGRESS_TOKEN             required, >= 16 chars (Bearer token)
//!   EMBER_INGRESS_TENANT            default "staging"
//!   EMBER_TELEGRAM_WEBHOOK_SECRET   optional; enables /v1/telegram/webhook
//!   EMBER_INGRESS_DB                default <EMBER_DATA_DIR>/ingress.db
//!                                   (legacy ledger imported at daemon start)
//!   EMBER_INGRESS_ADDR              default 0.0.0.0:8080 (--addr overrides)
//!   EMBER_BIN                       ember binary to delegate to
//!                                   (default: sibling `ember`, else PATH)
//!   EMBER_INGRESS_HEADER_TIMEOUT_SECS  default 10 (slow-header cut-off)
//!   EMBER_INGRESS_MAX_CONNECTIONS   default 256 (concurrent connection cap)
//!   EMBER_REVISION                  reported by /healthz (deploy readback)

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::dbg_macro,
    unsafe_op_in_unsafe_fn
)]
// T00 Q2 selective pedantic lints (whole pedantic group not enabled).
// T00b B5: `needless_pass_by_value` enabled (see src/lib.rs).
#![deny(
    clippy::redundant_clone,
    clippy::inefficient_to_string,
    clippy::semicolon_if_nothing_returned,
    clippy::needless_pass_by_value
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::time::Duration;

use ember::backup::{backup_db, restore_db};
#[cfg(feature = "security")]
use ember::config::resolve_data_dir;
use ember::ingress::IngressConfig;

/// Legacy ledger path, referenced only by the security
/// mode-separation guard in serve mode.
#[cfg(feature = "security")]
fn ingress_db_path() -> PathBuf {
    if let Ok(v) = std::env::var("EMBER_INGRESS_DB") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    resolve_data_dir().join("ingress.db")
}

fn parse_pair(args: &[String]) -> Option<(&str, &str, Option<&str>)> {
    // --backup <src> <dst> | --restore <src> <dst> | --addr <a> --db <p>
    let flag = args.first()?.as_str();
    if flag == "--backup" || flag == "--restore" {
        return Some((flag, args.get(1)?.as_str(), args.get(2).map(String::as_str)));
    }
    None
}

fn healthcheck() -> ExitCode {
    let addr = std::env::var("EMBER_INGRESS_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let connect_addr = if addr.starts_with("0.0.0.0:") {
        addr.replacen("0.0.0.0", "127.0.0.1", 1)
    } else {
        addr
    };
    let token = std::env::var("EMBER_INGRESS_TOKEN").unwrap_or_default();
    let tenant = std::env::var("EMBER_INGRESS_TENANT").unwrap_or_else(|_| "staging".to_string());
    let Ok(mut stream) = TcpStream::connect(&connect_addr) else {
        return ExitCode::from(1);
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let req = format!(
        "GET /healthz HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {token}\r\nx-ember-tenant: {tenant}\r\nconnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return ExitCode::from(1);
    }
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    if resp.starts_with("HTTP/1.1 200") {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--healthcheck") => return healthcheck(),
        Some("--backup") | Some("--restore") => {
            return backup_restore_mode(&args).unwrap_or(ExitCode::from(2));
        }
        _ => {}
    }
    serve_mode(&args)
}

/// `--backup <src> <dst>` / `--restore <src> <dst>` mode. Returns
/// None only if the flag did not match (unreachable from `main`'s
/// dispatch). Extracted verbatim from `main`.
fn backup_restore_mode(args: &[String]) -> Option<ExitCode> {
    let Some((flag, src, dst)) = parse_pair(args) else {
        eprintln!("usage: ember-ingress {} <src> <dst>", args[0]);
        return Some(ExitCode::from(2));
    };
    let Some(dst) = dst else {
        eprintln!("usage: ember-ingress {flag} <src> <dst>");
        return Some(ExitCode::from(2));
    };
    // Reciprocal mode-separation guard (same as serve path):
    // backup/restore operands must never touch security-mode
    // state, as source or destination.
    #[cfg(feature = "security")]
    let sec_cfg = ember::security::SecurityConfig::resolve();
    #[cfg(feature = "security")]
    for operand in [src, dst] {
        if let Err(e) =
            ember::security::assert_path_outside_security_roots(Path::new(operand), &sec_cfg)
        {
            eprintln!("ember-ingress: {e} code={}", e.code());
            return Some(ExitCode::from(1));
        }
    }
    let result = if flag == "--backup" {
        backup_db(Path::new(src), Path::new(dst))
    } else {
        restore_db(Path::new(src), Path::new(dst))
    };
    Some(match result {
        Ok(info) => {
            println!("ok: {} ({} bytes)", info.path.display(), info.bytes);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{flag} failed: {e}");
            ExitCode::from(1)
        }
    })
}

/// Serve mode (default): the compatibility wrapper (T01 slice 7,
/// D7). Validate the fail-closed ingress config and the security
/// mode-separation guard here (unchanged refusal codes), then
/// delegate serving to `ember daemon --http` as a child process and
/// forward termination signals to it.
fn serve_mode(args: &[String]) -> ExitCode {
    if let Err(e) = IngressConfig::from_env() {
        eprintln!("ember-ingress: refusing to start: {e}");
        return ExitCode::from(2);
    }
    // Reciprocal mode-separation guard: never touch a ledger inside
    // the security-mode roots as personal state. The daemon child
    // re-checks its own data-dir separation before opening its DB.
    // (Compiled out without the `security` feature, T00 Q11.)
    #[cfg(feature = "security")]
    if let Err(e) = ember::security::assert_mode_separation(
        &resolve_data_dir(),
        &ingress_db_path(),
        &ember::security::SecurityConfig::resolve(),
    ) {
        eprintln!(
            "ember-ingress: {} code={} next: {}",
            e,
            e.code(),
            e.next_action()
        );
        return ExitCode::from(1);
    }
    let addr = addr_flag_override(args);
    run_daemon_wrapper(&resolve_ember_bin(), &addr)
}

/// The `ember` binary to delegate to: `$EMBER_BIN`, else the `ember`
/// sibling of this executable (the release layout), else `ember` on
/// PATH (resolved by `Command` at spawn).
fn resolve_ember_bin() -> PathBuf {
    if let Ok(v) = std::env::var("EMBER_BIN") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("ember");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from("ember")
}

/// Spawn `ember daemon --foreground --http <addr>` in its own
/// process group and wait for it, forwarding SIGTERM/SIGINT so a
/// wrapper stop drains the daemon instead of orphaning it. The
/// child's exit code becomes the wrapper's.
fn run_daemon_wrapper(ember_bin: &Path, addr: &str) -> ExitCode {
    let mut cmd = Command::new(ember_bin);
    cmd.arg("daemon")
        .arg("--foreground")
        .arg("--http")
        .arg(addr);
    #[cfg(unix)]
    ember::sys::process::detach(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!(
                "ember-ingress: cannot start ember daemon ({}): {e}",
                ember_bin.display()
            );
            return ExitCode::from(2);
        }
    };
    println!(
        "ember-ingress: delegating to ember daemon (pid {}, http {addr})",
        child.id()
    );
    wait_with_signal_forwarding(&mut child)
}

/// Forward one termination signal to the daemon child's process
/// group (the child was detached into its own group at spawn, so
/// this reaches the daemon and not the wrapper's own group).
fn forward_termination(child: &mut Child) {
    #[cfg(unix)]
    ember::sys::process::kill_group(child.id() as i32, ember::sys::process::GroupSignal::Term);
    #[cfg(not(unix))]
    let _ = child.kill();
}

fn exit_code_of(status: std::process::ExitStatus) -> ExitCode {
    match status.code() {
        Some(code) => ExitCode::from(code.clamp(0, 255) as u8),
        None => ExitCode::from(1),
    }
}

/// Wait for the daemon child; on SIGTERM/SIGINT forward the signal
/// and keep waiting through its graceful drain. Falls back to a
/// plain wait loop when no runtime/signal stream is available.
fn wait_with_signal_forwarding(child: &mut Child) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return wait_plain(child),
    };
    runtime.block_on(async move {
        use tokio::signal::unix::{signal, SignalKind};
        let streams = match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(term), Ok(int)) => Some((term, int)),
            _ => None,
        };
        let Some((mut sigterm, mut sigint)) = streams else {
            // Signal streams unavailable: poll for exit only.
            return wait_poll(child).await;
        };
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return exit_code_of(status),
                Ok(None) => {}
                Err(_) => return ExitCode::from(1),
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                _ = sigterm.recv() => forward_termination(child),
                _ = sigint.recv() => forward_termination(child),
            }
        }
    })
}

/// Async poll-wait used when signal streams are unavailable.
async fn wait_poll(child: &mut Child) -> ExitCode {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return exit_code_of(status),
            Ok(None) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(_) => return ExitCode::from(1),
        }
    }
}

/// Plain poll-wait used when no async runtime can start.
fn wait_plain(child: &mut Child) -> ExitCode {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return exit_code_of(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return ExitCode::from(1),
        }
    }
}

/// `--addr <a>` flag scan over env default. Extracted verbatim
/// from `main`.
fn addr_flag_override(args: &[String]) -> String {
    let mut addr =
        std::env::var("EMBER_INGRESS_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--addr" {
            if let Some(v) = args.get(i + 1) {
                addr = v.clone();
            }
        }
        i += 1;
    }
    addr
}
