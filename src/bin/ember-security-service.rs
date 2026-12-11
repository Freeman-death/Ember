//! ember-security-service — P7 M1 authenticated service skeleton.
//!
//! Local/disposable only: this binary binds loopback by default, drives no
//! real security loop (that is milestone 2), and deploys nothing anywhere.
//! Deployment to any host is a separate later approval (P7 sections 5.3/7).
//!
//! Modes:
//!   ember-security-service              serve (env-configured, fail closed)
//!   ember-security-service --healthcheck  GET coarse /healthz, exit 0/1
//!
//! Serve configuration (environment):
//!   EMBER_SECURITY_SERVICE_TOKEN        required, >= 16 chars (Bearer token)
//!   EMBER_SECURITY_SERVICE_TENANT       default "operator"
//!   EMBER_SECURITY_SERVICE_DB           default <security data dir>/security-service.db
//!   EMBER_SECURITY_SERVICE_ADDR         default 127.0.0.1:8090 (loopback;
//!                                       loopback/private/link-local IP
//!                                       literals only — wildcard/public
//!                                       binds are refused fail-closed)
//!   EMBER_SECURITY_SERVICE_MAX_ATTEMPTS default 3 (1..=5)
//!   EMBER_SECURITY_SERVICE_MAX_QUEUED   default 100
//!   EMBER_SECURITY_SERVICE_MAX_RUNNING  default 4
//!   EMBER_REVISION                      reported by /healthz (readback)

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

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use ember::config::resolve_data_dir;
use ember::security::resolve_security_data_dir;
use ember::security_service::{serve_security, validate_bind_addr, JobStore, ServiceConfig};

fn service_db_path() -> PathBuf {
    if let Ok(v) = std::env::var("EMBER_SECURITY_SERVICE_DB") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    resolve_security_data_dir().join("security-service.db")
}

fn service_addr() -> String {
    std::env::var("EMBER_SECURITY_SERVICE_ADDR").unwrap_or_else(|_| "127.0.0.1:8090".to_string())
}

/// Lexical absolutize (no filesystem access) for the mode-separation
/// refusal below. Physical canonicalization hardening is milestone 3.
fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

fn healthcheck(addr: &str) -> ExitCode {
    // `addr` has already passed validate_bind_addr (loopback/private
    // literal only), so connect to it as-is; wildcard forms never reach
    // here.
    let Ok(mut stream) = TcpStream::connect(addr) else {
        return ExitCode::from(1);
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    // /healthz is coarse and unauthenticated by design (P7 section 5.1).
    let req = "GET /healthz HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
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
    let mut addr = service_addr();
    let mut healthcheck_flag = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--healthcheck" => healthcheck_flag = true,
            "--addr" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("usage: ember-security-service --addr <addr>");
                    return ExitCode::from(2);
                };
                addr = v.clone();
                i += 1;
            }
            other => {
                eprintln!("ember-security-service: unknown argument {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }
    // Fail closed on the bind address (both serve and healthcheck modes):
    // loopback / RFC1918 private / link-local IP literal only — wildcard
    // and public binds are refused before any socket or DB is touched.
    let bind_addr = match validate_bind_addr(&addr) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ember-security-service: refusing to start: {e}");
            return ExitCode::from(2);
        }
    };
    if healthcheck_flag {
        return healthcheck(&addr);
    }

    let config = match ServiceConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ember-security-service: refusing to start: {e}");
            return ExitCode::from(2);
        }
    };
    let db_path = service_db_path();
    // Mode separation (M1 lexical form): the security-service queue must
    // never live inside the personal data root.
    let personal = absolutize(&resolve_data_dir());
    if absolutize(&db_path).starts_with(&personal) {
        eprintln!(
            "ember-security-service: refusing to start: database path {} is inside the personal data directory",
            db_path.display()
        );
        return ExitCode::from(1);
    }
    let store = match JobStore::open(&db_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "ember-security-service: cannot open job store {}: {e}",
                db_path.display()
            );
            return ExitCode::from(2);
        }
    };
    let listener = match TcpListener::bind(bind_addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ember-security-service: cannot bind {addr}: {e}");
            return ExitCode::from(2);
        }
    };
    println!(
        "ember-security-service listening on {addr} (tenant={}, revision={}, db={}, milestone=m1-skeleton; acknowledgement is not completion)",
        config.tenant,
        config.revision,
        db_path.display()
    );
    serve_security(
        listener,
        Arc::new(store),
        Arc::new(config),
        Arc::new(AtomicBool::new(false)),
    );
    ExitCode::SUCCESS
}
