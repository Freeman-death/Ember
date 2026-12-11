//! ember-ingress — P3 Dokploy staging ingress service.
//!
//! Modes:
//!   ember-ingress                       serve (env-configured, fail closed)
//!   ember-ingress --backup <db> <dst>   consistent SQLite snapshot
//!   ember-ingress --restore <b> <dst>   verified restore to a new file
//!   ember-ingress --healthcheck         GET /healthz to self, exit 0/1
//!
//! Serve configuration (environment):
//!   EMBER_INGRESS_TOKEN             required, >= 16 chars (Bearer token)
//!   EMBER_INGRESS_TENANT            default "staging"
//!   EMBER_TELEGRAM_WEBHOOK_SECRET   optional; enables /v1/telegram/webhook
//!   EMBER_INGRESS_DB                default <EMBER_DATA_DIR>/ingress.db
//!   EMBER_INGRESS_ADDR              default 0.0.0.0:8080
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
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use ember::backup::{backup_db, restore_db};
use ember::config::resolve_data_dir;
use ember::ingress::{serve, CallbackStore, IngressConfig};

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

/// Serve mode (default): env config, ledger open, bind, serve.
/// Extracted verbatim from `main`.
fn serve_mode(args: &[String]) -> ExitCode {
    let config = match IngressConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ember-ingress: refusing to start: {e}");
            return ExitCode::from(2);
        }
    };
    let db_path = ingress_db_path();
    // Reciprocal mode-separation guard: never open a ledger inside the
    // security-mode roots as personal state.
    // (Compiled out without the `security` feature, T00 Q11.)
    #[cfg(feature = "security")]
    if let Err(e) = ember::security::assert_mode_separation(
        &resolve_data_dir(),
        &db_path,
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
    let store = match CallbackStore::open(&db_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "ember-ingress: cannot open ledger {}: {e}",
                db_path.display()
            );
            return ExitCode::from(2);
        }
    };
    // --addr / --db flags override env for local fixtures.
    let addr = addr_flag_override(args);
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ember-ingress: cannot bind {addr}: {e}");
            return ExitCode::from(2);
        }
    };
    println!(
        "ember-ingress listening on {addr} (tenant={}, revision={}, db={})",
        config.tenant,
        config.revision,
        db_path.display()
    );
    serve(
        listener,
        Arc::new(store),
        Arc::new(config),
        Arc::new(AtomicBool::new(false)),
    );
    ExitCode::SUCCESS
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
