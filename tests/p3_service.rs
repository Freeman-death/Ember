//! P3 exit evidence, exercised in-process and over real local TCP:
//! (1) ingress auth rejects missing/wrong token and wrong/missing tenant;
//! (2) backup/restore round-trips a disposable database, refuses overwrites;
//! (3) a duplicate synthetic callback (incl. after restart, and a duplicate
//!     Telegram-shaped webhook) produces exactly one recorded effect.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ember::backup::{backup_db, restore_db};
#[cfg(feature = "http-ingress")]
use ember::daemon::ingress::EventCallbackRecorder;
use ember::ingress::{handle, serve, CallbackRecorder, CallbackStore, HttpRequest, IngressConfig};
#[cfg(feature = "http-ingress")]
use ember::store::Db;

const TOKEN: &str = "test-ingress-token-0123456789";
const TENANT: &str = "staging";
const TG_SECRET: &str = "test-telegram-secret-0123456789";

fn config() -> IngressConfig {
    IngressConfig::new(TOKEN, TENANT)
}

fn tg_config() -> IngressConfig {
    IngressConfig {
        telegram_secret: Some(TG_SECRET.to_string()),
        ..config()
    }
}

fn req(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> HttpRequest {
    HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: body.to_string(),
    }
}

fn authed(method: &str, path: &str, body: &str) -> HttpRequest {
    req(
        method,
        path,
        &[
            ("authorization", &format!("Bearer {TOKEN}")),
            ("x-ember-tenant", TENANT),
        ],
        body,
    )
}

fn store(dir: &Path) -> CallbackStore {
    open_legacy_recorder(&dir.join("ingress.db"))
}

fn open_legacy_recorder(db: &Path) -> CallbackStore {
    CallbackStore::open(db).expect("open legacy recorder")
}

#[cfg(feature = "http-ingress")]
fn open_event_recorder(db: &Path) -> EventCallbackRecorder {
    EventCallbackRecorder::new(Db::open(db).expect("open event recorder"))
}

#[test]
fn ingress_auth_rejects_missing_wrong_token_and_tenant() {
    assert_ingress_auth_rejects_missing_wrong_token_and_tenant(open_legacy_recorder);
}

#[cfg(feature = "http-ingress")]
#[test]
fn daemon_ingress_auth_rejects_missing_wrong_token_and_tenant() {
    assert_ingress_auth_rejects_missing_wrong_token_and_tenant(open_event_recorder);
}

fn assert_ingress_auth_rejects_missing_wrong_token_and_tenant<R: CallbackRecorder + 'static>(
    open_recorder: impl Fn(&Path) -> R,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = open_recorder(&dir.path().join("callbacks.db"));
    let body = r#"{"idempotency_key":"k1"}"#;

    // No credentials at all.
    let r = handle(&s, &config(), &req("POST", "/v1/callbacks", &[], body));
    assert_eq!(r.status, 401, "no token must be 401: {}", r.body);

    // Wrong token (correct tenant).
    let r = handle(
        &s,
        &config(),
        &req(
            "POST",
            "/v1/callbacks",
            &[
                ("authorization", "Bearer wrong-token-000000000000"),
                ("x-ember-tenant", TENANT),
            ],
            body,
        ),
    );
    assert_eq!(r.status, 401);

    // Right token, wrong tenant.
    let r = handle(
        &s,
        &config(),
        &req(
            "POST",
            "/v1/callbacks",
            &[
                ("authorization", &format!("Bearer {TOKEN}")),
                ("x-ember-tenant", "production"),
            ],
            body,
        ),
    );
    assert_eq!(r.status, 403, "wrong tenant must be 403");

    // Right token, tenant header missing.
    let r = handle(
        &s,
        &config(),
        &req(
            "POST",
            "/v1/callbacks",
            &[("authorization", &format!("Bearer {TOKEN}"))],
            body,
        ),
    );
    assert_eq!(r.status, 403, "missing tenant must be 403");

    // Even health is authenticated.
    let r = handle(&s, &config(), &req("GET", "/healthz", &[], ""));
    assert_eq!(r.status, 401);

    // Nothing was recorded by any rejected request.
    assert_eq!(s.count().expect("count"), 0);

    // Correct credentials pass.
    let r = handle(&s, &config(), &authed("GET", "/healthz", ""));
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("\"tenant\":\"staging\""));
}

#[test]
fn config_fails_closed_without_a_strong_token() {
    // from_env reads the process env; pin behaviour by using the
    // constructor-level invariant: empty/short tokens never authenticate.
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let weak = IngressConfig::new("", TENANT);
    let r = handle(
        &s,
        &weak,
        &req(
            "GET",
            "/healthz",
            &[("authorization", "Bearer "), ("x-ember-tenant", TENANT)],
            "",
        ),
    );
    assert_eq!(r.status, 401, "empty configured token must fail closed");
}

#[test]
fn duplicate_callback_produces_one_effect() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let body = r#"{"idempotency_key":"cb-1","action":"synthetic.ping"}"#;

    let first = handle(&s, &config(), &authed("POST", "/v1/callbacks", body));
    assert_eq!(first.status, 202, "{}", first.body);
    assert!(first.body.contains("\"effects\":1"));

    let second = handle(&s, &config(), &authed("POST", "/v1/callbacks", body));
    assert_eq!(second.status, 200, "{}", second.body);
    assert!(second.body.contains("\"status\":\"duplicate\""));

    assert_eq!(s.count().expect("count"), 1, "exactly one effect row");

    // A different key is a new effect.
    let third = handle(
        &s,
        &config(),
        &authed("POST", "/v1/callbacks", r#"{"idempotency_key":"cb-2"}"#),
    );
    assert_eq!(third.status, 202);
    assert_eq!(s.count().expect("count"), 2);

    // Missing key / bad JSON are rejected, not recorded.
    assert_eq!(
        handle(&s, &config(), &authed("POST", "/v1/callbacks", "{}")).status,
        400
    );
    assert_eq!(
        handle(&s, &config(), &authed("POST", "/v1/callbacks", "not json")).status,
        400
    );
    assert_eq!(s.count().expect("count"), 2);

    // Readback endpoint reflects the ledger.
    let list = handle(&s, &config(), &authed("GET", "/v1/callbacks", ""));
    assert_eq!(list.status, 200);
    assert!(list.body.contains("\"count\":2"), "{}", list.body);
}

#[test]
fn telegram_webhook_duplicate_produces_one_effect() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let body = r#"{"update_id":424242,"message":{"chat":{"id":1},"text":"hi"}}"#;

    // Adapter disabled when no secret configured (never falls back open).
    let r = handle(
        &s,
        &config(),
        &req(
            "POST",
            "/v1/telegram/webhook",
            &[("x-telegram-bot-api-secret-token", TG_SECRET)],
            body,
        ),
    );
    assert_eq!(r.status, 404, "disabled adapter must 404");

    // Wrong secret -> 401, nothing recorded.
    let r = handle(
        &s,
        &tg_config(),
        &req(
            "POST",
            "/v1/telegram/webhook",
            &[("x-telegram-bot-api-secret-token", "wrong-secret-000000000")],
            body,
        ),
    );
    assert_eq!(r.status, 401);

    // Missing secret header -> 401.
    let r = handle(
        &s,
        &tg_config(),
        &req("POST", "/v1/telegram/webhook", &[], body),
    );
    assert_eq!(r.status, 401);
    assert_eq!(s.count().expect("count"), 0);

    // Correct secret: first delivery accepted, duplicate is a no-op.
    let headers = [("x-telegram-bot-api-secret-token", TG_SECRET)];
    let first = handle(
        &s,
        &tg_config(),
        &req("POST", "/v1/telegram/webhook", &headers, body),
    );
    assert_eq!(first.status, 202, "{}", first.body);
    let dup = handle(
        &s,
        &tg_config(),
        &req("POST", "/v1/telegram/webhook", &headers, body),
    );
    assert_eq!(dup.status, 200, "{}", dup.body);
    assert!(dup.body.contains("telegram:424242"), "{}", dup.body);
    assert_eq!(
        s.count().expect("count"),
        1,
        "one effect for duplicate update"
    );
}

fn raw_http(addr: &str, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    stream.write_all(request.as_bytes()).expect("write");
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    resp
}

#[test]
fn tcp_fixture_auth_replay_and_restart_persistence() {
    assert_tcp_auth_replay_and_restart_persistence(open_legacy_recorder);
}

#[cfg(feature = "http-ingress")]
#[test]
fn daemon_tcp_fixture_auth_replay_and_restart_persistence() {
    assert_tcp_auth_replay_and_restart_persistence(open_event_recorder);
}

fn assert_tcp_auth_replay_and_restart_persistence<R: CallbackRecorder + 'static>(
    open_recorder: impl Fn(&Path) -> R,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("ingress.db");
    let stop = Arc::new(AtomicBool::new(false));

    let spawn = |db: &std::path::Path, stop: Arc<AtomicBool>| {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let store = Arc::new(open_recorder(db));
        let cfg = Arc::new(config());
        let handle_thread = std::thread::spawn(move || {
            serve(listener, store, cfg, stop);
        });
        (addr, handle_thread)
    };

    let (addr, thread) = spawn(&db, Arc::clone(&stop));
    let post = |key: &str, token: Option<&str>| {
        let auth = token
            .map(|t| format!("authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        raw_http(
            &addr,
            &format!(
                "POST /v1/callbacks HTTP/1.1\r\nhost: localhost\r\n{auth}x-ember-tenant: staging\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{{\"idempotency_key\":\"{key}\"}}",
                format!("{{\"idempotency_key\":\"{key}\"}}").len()
            ),
        )
    };

    // Unauthenticated over the wire.
    let r = post("wire-1", None);
    assert!(r.starts_with("HTTP/1.1 401"), "expected 401, got: {r}");
    // Wrong token.
    let r = post("wire-1", Some("wrong-token-0000000000000"));
    assert!(r.starts_with("HTTP/1.1 401"), "expected 401, got: {r}");
    // Authenticated delivery, then duplicate.
    let r = post("wire-1", Some(TOKEN));
    assert!(r.starts_with("HTTP/1.1 202"), "expected 202, got: {r}");
    let r = post("wire-1", Some(TOKEN));
    assert!(r.starts_with("HTTP/1.1 200"), "expected 200 dup, got: {r}");
    assert!(r.contains("\"status\":\"duplicate\""), "{r}");

    stop.store(true, Ordering::SeqCst);
    let _ = thread.join();

    // Restart on the same DB file: the key is still recorded exactly once.
    let stop2 = Arc::new(AtomicBool::new(false));
    let (addr2, thread2) = spawn(&db, Arc::clone(&stop2));
    let body = "{\"idempotency_key\":\"wire-1\"}";
    let r = raw_http(
        &addr2,
        &format!(
            "POST /v1/callbacks HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\nx-ember-tenant: staging\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(r.starts_with("HTTP/1.1 200"), "after restart dup: {r}");
    let r = raw_http(
        &addr2,
        &format!(
            "GET /v1/callbacks HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\nx-ember-tenant: staging\r\nconnection: close\r\n\r\n"
        ),
    );
    assert!(r.contains("\"count\":1"), "one effect after restart: {r}");
    stop2.store(true, Ordering::SeqCst);
    let _ = thread2.join();
}

#[test]
fn backup_restore_roundtrip_on_disposable_data() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("ingress.db");
    {
        let s = CallbackStore::open(&src).expect("store");
        s.record("bk-1", TENANT, "callback", "{}").expect("record");
        s.record("bk-2", TENANT, "telegram", "{}").expect("record");
    }
    let backup = dir.path().join("backups").join("ingress-1.db");
    let info = backup_db(&src, &backup).expect("backup");
    assert!(info.bytes > 0);
    assert!(backup.exists());

    // Backup never overwrites an existing file (sole-copy protection).
    assert!(backup_db(&src, &backup).is_err());

    // Tear down the source copy entirely, then restore from the backup.
    std::fs::remove_file(&src).expect("remove src");
    let restored = dir.path().join("restored.db");
    restore_db(&backup, &restored).expect("restore");
    let s = CallbackStore::open(&restored).expect("reopen restored");
    assert_eq!(s.count().expect("count"), 2);
    assert_eq!(
        s.keys().expect("keys"),
        vec!["bk-1".to_string(), "bk-2".to_string()]
    );

    // Restore refuses to overwrite live data.
    assert!(restore_db(&backup, &restored).is_err());

    // A corrupt "backup" is rejected before anything is written.
    let corrupt = dir.path().join("corrupt.db");
    std::fs::write(&corrupt, b"not a sqlite file at all").expect("write corrupt");
    let target = dir.path().join("should-not-exist.db");
    assert!(restore_db(&corrupt, &target).is_err());
    assert!(
        !target.exists(),
        "failed restore must not create destination"
    );

    // Missing source is an error, not an empty database.
    assert!(backup_db(&dir.path().join("missing.db"), &dir.path().join("x.db")).is_err());
}

// ---- T00 Q8: axum stack protocol tests (real TCP) ----

fn spawn_with_timeout<R: CallbackRecorder + 'static>(
    db: &Path,
    timeout: Duration,
    open_recorder: impl FnOnce(&Path) -> R,
) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let store = Arc::new(open_recorder(db));
    let cfg = Arc::new(config());
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        ember::ingress::serve_with_request_timeout(listener, store, cfg, stop_thread, timeout);
    });
    (addr, stop, thread)
}

#[test]
fn axum_chunked_body_accepted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("ingress.db");
    let (addr, stop, thread) =
        spawn_with_timeout(&db, Duration::from_secs(10), open_legacy_recorder);
    let body = r#"{"idempotency_key":"chunked-1"}"#;
    let (a, b) = body.split_at(10);
    let framed = format!("{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n", a.len(), b.len());
    let raw = format!(
        "POST /v1/callbacks HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\nx-ember-tenant: staging\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{framed}"
    );
    let r = raw_http(&addr, &raw);
    assert!(
        r.starts_with("HTTP/1.1 202"),
        "chunked must be accepted: {r}"
    );
    stop.store(true, Ordering::SeqCst);
    let _ = thread.join();
}

#[test]
fn axum_oversized_body_rejected_413() {
    assert_oversized_body_rejected_413(open_legacy_recorder);
}

#[cfg(feature = "http-ingress")]
#[test]
fn daemon_axum_oversized_body_rejected_413() {
    assert_oversized_body_rejected_413(open_event_recorder);
}

fn assert_oversized_body_rejected_413<R: CallbackRecorder + 'static>(
    open_recorder: impl Fn(&Path) -> R,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("ingress.db");
    let (addr, stop, thread) = spawn_with_timeout(&db, Duration::from_secs(10), open_recorder);
    let body = format!(
        "{{\"idempotency_key\":\"big-1\",\"pad\":\"{}\"}}",
        "x".repeat(70_000)
    );
    let raw = format!(
        "POST /v1/callbacks HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\nx-ember-tenant: staging\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let r = raw_http(&addr, &raw);
    assert!(
        r.starts_with("HTTP/1.1 413"),
        "oversized must be 413: {}",
        &r[..r.len().min(120)]
    );
    stop.store(true, Ordering::SeqCst);
    let _ = thread.join();
}

#[test]
fn axum_header_names_case_insensitive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("ingress.db");
    let (addr, stop, thread) =
        spawn_with_timeout(&db, Duration::from_secs(10), open_legacy_recorder);
    let body = r#"{"idempotency_key":"case-1"}"#;
    let raw = format!(
        "POST /v1/callbacks HTTP/1.1\r\nHOST: localhost\r\nAUTHORIZATION: Bearer {TOKEN}\r\nX-EMBER-TENANT: staging\r\nContent-Length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let r = raw_http(&addr, &raw);
    assert!(
        r.starts_with("HTTP/1.1 202"),
        "upper-case headers must auth: {r}"
    );
    stop.store(true, Ordering::SeqCst);
    let _ = thread.join();
}

#[test]
fn axum_slow_body_trickle_times_out() {
    assert_slow_body_trickle_times_out(open_legacy_recorder);
}

#[cfg(feature = "http-ingress")]
#[test]
fn daemon_axum_slow_body_trickle_times_out() {
    assert_slow_body_trickle_times_out(open_event_recorder);
}

fn assert_slow_body_trickle_times_out<R: CallbackRecorder + 'static>(
    open_recorder: impl Fn(&Path) -> R,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("ingress.db");
    // 1s request timeout: a body that never finishes must be cut off
    // well inside the client's 5s read timeout (slowloris-style).
    let (addr, stop, thread) = spawn_with_timeout(&db, Duration::from_secs(1), open_recorder);
    let mut stream = TcpStream::connect(&addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let start = std::time::Instant::now();
    stream
        .write_all(format!("POST /v1/callbacks HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\nx-ember-tenant: staging\r\ncontent-length: 100\r\n\r\n{{\"idempotency_key\":\"slow-1\"").as_bytes())
        .expect("write partial");
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "trickled request not cut off in time ({elapsed:?}); resp: {resp}"
    );
    assert!(
        resp.starts_with("HTTP/1.1 408") || resp.is_empty(),
        "expected timeout response or closed connection, got: {resp}"
    );
    assert!(
        !resp.starts_with("HTTP/1.1 202"),
        "partial body must not be accepted: {resp}"
    );
    stop.store(true, Ordering::SeqCst);
    let _ = thread.join();
}
