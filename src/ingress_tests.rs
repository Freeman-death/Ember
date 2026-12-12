use super::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};

fn pair() -> (std::net::TcpStream, std::net::TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let client = std::net::TcpStream::connect(addr).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    (client, server)
}

#[test]
fn read_request_parses_content_length_body() {
    let (mut client, mut server) = pair();
    client
            .write_all(b"POST /v1/callbacks HTTP/1.1\r\nhost: x\r\nContent-Length: 5\r\nx-custom: AbC\r\n\r\nhello")
            .expect("write");
    let req = read_request(&mut server).expect("parsed");
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/v1/callbacks");
    assert_eq!(req.body, "hello");
    assert_eq!(req.header("X-CUSTOM"), Some("AbC"));
    assert_eq!(req.header("content-length"), Some("5"));
}

#[test]
fn read_request_oversized_content_length_is_capped() {
    let (mut client, mut server) = pair();
    client
        .write_all(b"POST /v1/callbacks HTTP/1.1\r\nhost: x\r\ncontent-length: 70000\r\n\r\nshort")
        .expect("write");
    client
        .shutdown(std::net::Shutdown::Write)
        .expect("shutdown");
    let req = read_request(&mut server).expect("parsed");
    assert_eq!(req.body, "short");
}

#[test]
fn read_request_garbage_is_none() {
    let (mut client, mut server) = pair();
    client.write_all(b"garbage\r\n\r\n").expect("write");
    client
        .shutdown(std::net::Shutdown::Write)
        .expect("shutdown");
    assert!(read_request(&mut server).is_none());
}

#[test]
fn read_request_oversized_headers_rejected() {
    let (mut client, mut server) = pair();
    let writer = std::thread::spawn(move || {
        let _ = client.write_all(&vec![b'a'; 200_000]);
    });
    assert!(read_request(&mut server).is_none());
    let _ = writer.join();
}

#[test]
fn read_request_eof_is_none() {
    let (client, mut server) = pair();
    drop(client);
    assert!(read_request(&mut server).is_none());
}

// ---- T00b B2: header timeout + connection cap ----

#[test]
fn env_parsers_reject_invalid_zero_and_overflow() {
    assert_eq!(
        parse_positive_duration(Some("2")),
        Some(Duration::from_secs(2))
    );
    assert_eq!(
        parse_positive_duration(Some(" 3 ")),
        Some(Duration::from_secs(3))
    );
    assert_eq!(parse_positive_count(Some("256")), Some(256));
    for bad in [
        None,
        Some(""),
        Some("0"),
        Some("-1"),
        Some("abc"),
        Some("1.5"),
    ] {
        assert_eq!(parse_positive_duration(bad), None, "{bad:?}");
        assert_eq!(parse_positive_count(bad), None, "{bad:?}");
    }
    assert_eq!(
        parse_positive_u64(Some("18446744073709551616")),
        None,
        "overflow must be rejected, not wrapped"
    );
}

#[test]
fn rejection_log_is_throttled_to_once_per_minute() {
    let t0 = std::time::Instant::now();
    assert!(rejection_log_due(None, t0));
    assert!(!rejection_log_due(Some(t0), t0));
    assert!(!rejection_log_due(Some(t0), t0 + Duration::from_secs(59)));
    assert!(rejection_log_due(Some(t0), t0 + Duration::from_secs(60)));
    assert!(rejection_log_due(Some(t0), t0 + Duration::from_secs(3600)));
}

const TEST_TOKEN: &str = "test-ingress-token-0123456789";

fn spawn_limits_server(
    limits: ServeLimits,
) -> (
    tempfile::TempDir,
    String,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("ingress.db");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let store = Arc::new(CallbackStore::open(&db).expect("store"));
    let cfg = Arc::new(IngressConfig::new(TEST_TOKEN, "staging"));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        serve_with_limits(listener, store, cfg, stop_thread, limits);
    });
    (dir, addr, stop, thread)
}

fn stop_server(stop: &Arc<AtomicBool>, thread: std::thread::JoinHandle<()>) {
    stop.store(true, Ordering::SeqCst);
    thread.join().expect("server thread");
}

/// One complete authenticated `GET /healthz` over a fresh connection.
/// Returns whatever the server sent ("" when it closed us out).
fn valid_healthz(addr: &str) -> String {
    let mut stream = std::net::TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let req = format!(
            "GET /healthz HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TEST_TOKEN}\r\nx-ember-tenant: staging\r\nconnection: close\r\n\r\n"
        );
    let _ = stream.write_all(req.as_bytes());
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    resp
}

/// Poll `stream` until the peer closes it (EOF or a non-WouldBlock
/// error such as reset) or `within` elapses. Non-blocking polls:
/// `set_read_timeout` on an already-reset socket fails with EINVAL
/// on macOS, which is exactly the state of a cap-rejected stream.
fn disconnected_within(stream: &mut std::net::TcpStream, within: Duration) -> bool {
    let _ = stream.set_nonblocking(true);
    let deadline = std::time::Instant::now() + within;
    let mut buf = [0u8; 64];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return true,
        }
    }
}

/// True when a single non-blocking read on `stream` would block,
/// i.e. the peer is still holding the connection open.
fn still_open(stream: &mut std::net::TcpStream) -> bool {
    let _ = stream.set_nonblocking(true);
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(0) => false,
        Ok(_) => true,
        Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
    }
}

#[test]
fn slow_header_client_disconnected_within_timeout() {
    let header_timeout = Duration::from_secs(1);
    let (_dir, addr, stop, thread) = spawn_limits_server(ServeLimits {
        header_timeout,
        ..ServeLimits::default()
    });
    let mut stream = std::net::TcpStream::connect(&addr).expect("connect");
    let start = std::time::Instant::now();
    // Half a request: request line only, headers never completed.
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\n")
        .expect("write partial");
    let disconnected = disconnected_within(&mut stream, Duration::from_secs(3));
    let elapsed = start.elapsed();
    assert!(
        disconnected,
        "slow-header client was not cut off (elapsed {elapsed:?})"
    );
    assert!(
        elapsed < header_timeout + Duration::from_secs(1),
        "slow-header client disconnected too late: {elapsed:?} (timeout {header_timeout:?})"
    );
    assert!(
        elapsed >= Duration::from_millis(800),
        "slow-header client disconnected suspiciously early: {elapsed:?}"
    );
    drop(stream);
    // The server is unharmed and the slot is reusable.
    let resp = valid_healthz(&addr);
    assert!(resp.starts_with("HTTP/1.1 200"), "after slowloris: {resp}");
    stop_server(&stop, thread);
}

#[test]
fn connection_cap_rejects_excess_and_recovers_after_header_timeout() {
    let header_timeout = Duration::from_secs(2);
    let max_connections = 2usize;
    let (_dir, addr, stop, thread) = spawn_limits_server(ServeLimits {
        header_timeout,
        max_connections,
        ..ServeLimits::default()
    });
    // Open max+10 idle connections, each with a partial request
    // line so the admitted ones occupy header-read slots.
    let mut streams: Vec<std::net::TcpStream> = Vec::new();
    for _ in 0..(max_connections + 10) {
        let mut s = std::net::TcpStream::connect(&addr).expect("connect");
        let _ = s.write_all(b"GET /healthz HTTP/1.1\r\n");
        streams.push(s);
    }
    // Let the accept loop drain the backlog. Well before the 2s
    // header timeout can fire, the admitted connection must still
    // be open while an excess one is already closed by the cap —
    // that ordering is what distinguishes cap rejection from a
    // plain header timeout.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        still_open(&mut streams[0]),
        "admitted idle connection was closed early"
    );
    assert!(
        disconnected_within(&mut streams[max_connections + 1], Duration::from_secs(2)),
        "excess connection beyond the cap was not closed immediately"
    );
    // Once the admitted idle connections hit the header timeout,
    // their slots free up and a fresh valid request is served.
    let deadline = std::time::Instant::now() + header_timeout + Duration::from_secs(4);
    let mut served = false;
    while std::time::Instant::now() < deadline {
        if valid_healthz(&addr).starts_with("HTTP/1.1 200") {
            served = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        served,
        "fresh valid request never served after idle connections timed out"
    );
    drop(streams);
    stop_server(&stop, thread);
}

// ---- T00b B5: fault-injection branches ----

fn authed_req(method: &str, path: &str, body: &str) -> HttpRequest {
    HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        headers: vec![
            ("authorization".to_string(), format!("Bearer {TEST_TOKEN}")),
            ("x-ember-tenant".to_string(), "staging".to_string()),
        ],
        body: body.to_string(),
    }
}

fn expect_db_msg(e: &IngressError) -> &str {
    assert!(
        matches!(e, IngressError::Db(_)),
        "expected Db error, got {e:?}"
    );
    match e {
        IngressError::Db(msg) => msg.as_str(),
        _ => "",
    }
}

fn temp_store() -> (tempfile::TempDir, CallbackStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = CallbackStore::open(&dir.path().join("ingress.db")).expect("store");
    (dir, store)
}

/// B5: the same idempotency key under a *different* tenant is a
/// hard conflict (not a duplicate), and the original row is kept.
#[test]
fn record_conflict_for_other_tenant_errors_and_keeps_one_row() {
    let (_dir, store) = temp_store();
    assert_eq!(
        store
            .record("k1", "staging", "callback", "{}")
            .expect("first"),
        RecordOutcome::New
    );
    assert_eq!(
        store
            .record("k1", "staging", "callback", "{}")
            .expect("dup"),
        RecordOutcome::Duplicate
    );
    let e = store
        .record("k1", "other-tenant", "callback", "{}")
        .expect_err("tenant conflict must error");
    assert!(
        matches!(e, IngressError::KeyConflict),
        "expected KeyConflict, got {e:?}"
    );
    let msg = e.to_string();
    assert!(
        msg.contains("idempotency key already recorded for another tenant"),
        "{msg}"
    );
    assert_eq!(store.count().expect("count"), 1);
    assert_eq!(store.keys().expect("keys"), vec!["k1".to_string()]);
}

/// B5 fault injection: dropping the ledger table makes every
/// store operation (and the authenticated list route) fail with
/// its real error instead of fabricating an empty result.
#[test]
fn dropped_table_store_errors_surface_and_list_route_500s() {
    let (_dir, store) = temp_store();
    store
        .record("k1", "staging", "callback", "{}")
        .expect("seed row");
    store
        .conn
        .lock()
        .expect("lock")
        .execute_batch("DROP TABLE ingress_callbacks")
        .expect("drop table");

    let record_err = store
        .record("k2", "staging", "callback", "{}")
        .expect_err("record on dropped table");
    assert!(
        expect_db_msg(&record_err).contains("no such table"),
        "record: {record_err}"
    );
    let count_err = store.count().expect_err("count on dropped table");
    assert!(
        expect_db_msg(&count_err).contains("no such table"),
        "count: {count_err}"
    );
    let keys_err = store.keys().expect_err("keys on dropped table");
    assert!(
        expect_db_msg(&keys_err).contains("no such table"),
        "keys: {keys_err}"
    );

    let cfg = IngressConfig::new(TEST_TOKEN, "staging");
    let resp = handle(&store, &cfg, &authed_req("GET", "/v1/callbacks", ""));
    assert_eq!(resp.status, 500, "body: {}", resp.body);
    assert!(resp.body.contains("ledger unavailable"), "{}", resp.body);
}

/// B5 fault injection: a poisoned ledger mutex (a thread panicked
/// while holding it) fails every store op with the explicit
/// poisoned-lock error rather than panicking the handler.
#[test]
fn poisoned_ledger_lock_errors_all_store_ops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(CallbackStore::open(&dir.path().join("ingress.db")).expect("store"));
    let poisoner = Arc::clone(&store);
    let handle = std::thread::spawn(move || {
        let _guard = poisoner.conn.lock().expect("initial lock");
        unreachable!("intentional poison for B5 test");
    });
    assert!(handle.join().is_err(), "poisoning thread must panic");

    let e = store
        .record("k1", "staging", "callback", "{}")
        .expect_err("record on poisoned lock");
    assert!(e.to_string().contains("ledger lock poisoned"), "{e}");
    let e = store.count().expect_err("count on poisoned lock");
    assert!(e.to_string().contains("ledger lock poisoned"), "{e}");
    let e = store.keys().expect_err("keys on poisoned lock");
    assert!(e.to_string().contains("ledger lock poisoned"), "{e}");
}

/// B5: `CallbackStore::open` failures — parent path is a regular
/// file, and the db path itself is a directory.
#[test]
fn open_store_rejects_file_parent_and_directory_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "not a dir").expect("blocker file");
    let e = CallbackStore::open(&blocker.join("db.sqlite"))
        .err()
        .expect("open under a file must fail");
    let msg = expect_db_msg(&e);
    // macOS reports EEXIST ("File exists") here, Linux ENOTDIR
    // ("Not a directory"); both are the create_dir_all failure.
    assert!(
        msg.contains("exists") || msg.to_lowercase().contains("directory"),
        "parent-is-file error: {msg}"
    );

    let e = CallbackStore::open(dir.path())
        .err()
        .expect("open on a directory must fail");
    let msg = expect_db_msg(&e);
    assert!(msg.contains("unable to open"), "directory db error: {msg}");
}

/// B5: pure-handler branches not reached through the TCP fixture —
/// unknown route 404, oversized callback 413, invalid JSON 400,
/// missing idempotency key 400.
#[test]
fn handle_unknown_route_and_callback_validation_branches() {
    let (_dir, store) = temp_store();
    let cfg = IngressConfig::new(TEST_TOKEN, "staging");

    let resp = handle(&store, &cfg, &authed_req("GET", "/nope", ""));
    assert_eq!(resp.status, 404, "body: {}", resp.body);
    assert!(resp.body.contains("not found"), "{}", resp.body);

    let oversized = "x".repeat(MAX_BODY_LEN + 1);
    let resp = handle(
        &store,
        &cfg,
        &authed_req("POST", "/v1/callbacks", &oversized),
    );
    assert_eq!(resp.status, 413, "body: {}", resp.body);
    assert!(resp.body.contains("payload too large"), "{}", resp.body);

    let resp = handle(
        &store,
        &cfg,
        &authed_req("POST", "/v1/callbacks", "not-json"),
    );
    assert_eq!(resp.status, 400, "body: {}", resp.body);
    assert!(resp.body.contains("invalid json body"), "{}", resp.body);

    let resp = handle(&store, &cfg, &authed_req("POST", "/v1/callbacks", "{}"));
    assert_eq!(resp.status, 400, "body: {}", resp.body);
    assert!(
        resp.body.contains("idempotency_key required"),
        "{}",
        resp.body
    );
    assert_eq!(store.count().expect("nothing recorded"), 0);
}

/// B5: telegram webhook branches — disabled without a secret,
/// wrong secret, oversized/invalid/missing-update_id bodies, the
/// accepted/duplicate pair, and a store failure mapping to 409.
#[test]
fn telegram_handle_all_branches() {
    const SECRET: &str = "telegram-secret-0123456789";
    let telegram_req = |secret: Option<&str>, body: &str| {
        let headers = match secret {
            Some(s) => vec![("x-telegram-bot-api-secret-token".to_string(), s.to_string())],
            None => Vec::new(),
        };
        HttpRequest {
            method: "POST".to_string(),
            path: "/v1/telegram/webhook".to_string(),
            headers,
            body: body.to_string(),
        }
    };

    let (_dir, store) = temp_store();
    // Disabled: no secret configured.
    let cfg_off = IngressConfig::new(TEST_TOKEN, "staging");
    let resp = handle(
        &store,
        &cfg_off,
        &telegram_req(Some(SECRET), "{\"update_id\":1}"),
    );
    assert_eq!(resp.status, 404, "body: {}", resp.body);
    assert!(
        resp.body.contains("telegram adapter disabled"),
        "{}",
        resp.body
    );

    let mut cfg = IngressConfig::new(TEST_TOKEN, "staging");
    cfg.telegram_secret = Some(SECRET.to_string());

    let resp = handle(
        &store,
        &cfg,
        &telegram_req(Some("wrong-secret-0123456789"), "{\"update_id\":1}"),
    );
    assert_eq!(resp.status, 401, "body: {}", resp.body);
    assert!(resp.body.contains("unauthorized"), "{}", resp.body);

    let oversized = "x".repeat(MAX_BODY_LEN + 1);
    let resp = handle(&store, &cfg, &telegram_req(Some(SECRET), &oversized));
    assert_eq!(resp.status, 413, "body: {}", resp.body);
    assert!(resp.body.contains("payload too large"), "{}", resp.body);

    let resp = handle(&store, &cfg, &telegram_req(Some(SECRET), "not-json"));
    assert_eq!(resp.status, 400, "body: {}", resp.body);
    assert!(resp.body.contains("invalid json body"), "{}", resp.body);

    let resp = handle(&store, &cfg, &telegram_req(Some(SECRET), "{}"));
    assert_eq!(resp.status, 400, "body: {}", resp.body);
    assert!(resp.body.contains("update_id required"), "{}", resp.body);

    let resp = handle(
        &store,
        &cfg,
        &telegram_req(Some(SECRET), "{\"update_id\":42}"),
    );
    assert_eq!(resp.status, 202, "body: {}", resp.body);
    assert!(resp.body.contains("\"accepted\""), "{}", resp.body);

    let resp = handle(
        &store,
        &cfg,
        &telegram_req(Some(SECRET), "{\"update_id\":42}"),
    );
    assert_eq!(resp.status, 200, "body: {}", resp.body);
    assert!(resp.body.contains("\"duplicate\""), "{}", resp.body);

    // Store failure on a fresh update maps to the 409 conflict body.
    store
        .conn
        .lock()
        .expect("lock")
        .execute_batch("DROP TABLE ingress_callbacks")
        .expect("drop table");
    let resp = handle(
        &store,
        &cfg,
        &telegram_req(Some(SECRET), "{\"update_id\":43}"),
    );
    assert_eq!(resp.status, 409, "body: {}", resp.body);
    assert!(
        resp.body.contains("idempotency key conflict"),
        "{}",
        resp.body
    );
}

/// Env-mutating B5 tests serialize on this lock and restore every
/// variable they touch (saved on entry, restored on drop — also
/// when an assertion panics).
static INGRESS_ENV_LOCK: Mutex<()> = Mutex::new(());
const INGRESS_ENV_VARS: &[&str] = &[
    "EMBER_INGRESS_TOKEN",
    "EMBER_INGRESS_TENANT",
    "EMBER_TELEGRAM_WEBHOOK_SECRET",
    "EMBER_REVISION",
    "EMBER_INGRESS_HEADER_TIMEOUT_SECS",
    "EMBER_INGRESS_MAX_CONNECTIONS",
];

struct IngressEnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl IngressEnvGuard {
    fn new() -> Self {
        let lock = INGRESS_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = INGRESS_ENV_VARS
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        Self { _lock: lock, saved }
    }

    fn set(&self, name: &str, value: Option<&str>) {
        match value {
            Some(v) => std::env::set_var(name, v),
            None => std::env::remove_var(name),
        }
    }
}

impl Drop for IngressEnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}

/// B5: `IngressConfig::from_env` fails closed on missing/short
/// token, short telegram secret, and blank tenant; defaults fill
/// tenant/revision when env is absent.
#[test]
fn config_from_env_fails_closed_and_applies_defaults() {
    let env = IngressEnvGuard::new();

    env.set("EMBER_INGRESS_TOKEN", None);
    let e = IngressConfig::from_env().expect_err("missing token must fail");
    assert!(
        e.to_string()
            .contains("ingress token is missing or shorter than 16 characters"),
        "{e}"
    );

    env.set("EMBER_INGRESS_TOKEN", Some("short"));
    let e = IngressConfig::from_env().expect_err("short token must fail");
    assert!(
        e.to_string()
            .contains("ingress token is missing or shorter than 16 characters"),
        "{e}"
    );

    env.set("EMBER_INGRESS_TOKEN", Some(TEST_TOKEN));
    env.set("EMBER_INGRESS_TENANT", None);
    env.set("EMBER_TELEGRAM_WEBHOOK_SECRET", None);
    env.set("EMBER_REVISION", None);
    let cfg = IngressConfig::from_env().expect("valid env parses");
    assert_eq!(cfg.tenant, "staging");
    assert_eq!(cfg.revision, "unknown");
    assert_eq!(cfg.telegram_secret, None);

    env.set("EMBER_INGRESS_TENANT", Some("   "));
    let e = IngressConfig::from_env().expect_err("blank tenant must fail");
    assert!(e.to_string().contains("tenant must not be empty"), "{e}");

    env.set("EMBER_INGRESS_TENANT", Some("prod"));
    env.set("EMBER_TELEGRAM_WEBHOOK_SECRET", Some("short"));
    let e = IngressConfig::from_env().expect_err("short telegram secret must fail");
    assert!(
        e.to_string()
            .contains("telegram webhook secret is shorter than 16 characters"),
        "{e}"
    );

    // A blank telegram secret disables the webhook route (None),
    // it does not fail startup.
    env.set("EMBER_TELEGRAM_WEBHOOK_SECRET", Some("   "));
    let cfg = IngressConfig::from_env().expect("blank telegram secret parses");
    assert_eq!(cfg.telegram_secret, None);

    env.set(
        "EMBER_TELEGRAM_WEBHOOK_SECRET",
        Some("telegram-secret-0123456789"),
    );
    env.set("EMBER_REVISION", Some("rev-42"));
    let cfg = IngressConfig::from_env().expect("full env parses");
    assert_eq!(cfg.tenant, "prod");
    assert_eq!(cfg.revision, "rev-42");
    assert_eq!(
        cfg.telegram_secret.as_deref(),
        Some("telegram-secret-0123456789")
    );
}

/// B5: env limit helpers — valid values win, invalid/absent fall
/// back to the caller's default (and log for invalid).
#[test]
fn env_limit_helpers_parse_valid_and_fall_back_on_invalid() {
    let env = IngressEnvGuard::new();
    let fallback = Duration::from_secs(7);

    env.set("EMBER_INGRESS_HEADER_TIMEOUT_SECS", None);
    env.set("EMBER_INGRESS_MAX_CONNECTIONS", None);
    assert_eq!(header_timeout_from_env(fallback), fallback);
    assert_eq!(max_connections_from_env(), DEFAULT_MAX_CONNECTIONS);

    env.set("EMBER_INGRESS_HEADER_TIMEOUT_SECS", Some("3"));
    env.set("EMBER_INGRESS_MAX_CONNECTIONS", Some("9"));
    assert_eq!(header_timeout_from_env(fallback), Duration::from_secs(3));
    assert_eq!(max_connections_from_env(), 9);

    env.set("EMBER_INGRESS_HEADER_TIMEOUT_SECS", Some("abc"));
    env.set("EMBER_INGRESS_MAX_CONNECTIONS", Some("0"));
    assert_eq!(header_timeout_from_env(fallback), fallback);
    assert_eq!(max_connections_from_env(), DEFAULT_MAX_CONNECTIONS);
}

/// B5: a zero header timeout in explicit limits falls back to the
/// default instead of instantly expiring every connection.
#[test]
fn zero_header_timeout_limit_falls_back_to_default() {
    let (_dir, addr, stop, thread) = spawn_limits_server(ServeLimits {
        header_timeout: Duration::ZERO,
        ..ServeLimits::default()
    });
    let resp = valid_healthz(&addr);
    assert!(resp.starts_with("HTTP/1.1 200"), "healthz: {resp}");
    stop_server(&stop, thread);
}

/// B5: flipping `stop` while a keep-alive connection sits idle
/// between requests shuts the server down gracefully and
/// promptly — the idle connection is closed, not awaited to the
/// (60s) header timeout.
#[test]
fn stop_during_idle_connection_shuts_server_down() {
    let (_dir, addr, stop, thread) = spawn_limits_server(ServeLimits {
        request_timeout: Duration::from_secs(60),
        header_timeout: Duration::from_secs(60),
        max_connections: 10,
    });
    let mut stream = std::net::TcpStream::connect(&addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("read timeout");
    let req = format!(
            "GET /healthz HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TEST_TOKEN}\r\nx-ember-tenant: staging\r\n\r\n"
        );
    stream.write_all(req.as_bytes()).expect("write request");
    // Read the complete keep-alive response (its JSON body is the
    // tail), leaving the connection idle awaiting a next request.
    let mut resp = String::new();
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).expect("read response");
        assert!(n > 0, "server closed keep-alive connection early: {resp}");
        resp.push_str(&String::from_utf8_lossy(&chunk[..n]));
        if resp.contains("\"status\":\"ok\"") {
            break;
        }
    }
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");

    stop.store(true, Ordering::SeqCst);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = thread.join();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("server must exit promptly on stop despite idle connection");
    assert!(
        disconnected_within(&mut stream, Duration::from_secs(2)),
        "idle connection closed by shutdown"
    );
}
