//! T01 slice 7 acceptance: the daemon-hosted HTTP ingress listener
//! enqueues `webhook.*` events into the main DB instead of writing
//! the legacy callback ledger. Only built with `--features
//! http-ingress` (the feature alone never opens a port; the daemon
//! binds only on `--http`).
#![cfg(feature = "http-ingress")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ember::daemon::ingress::{import_legacy_callbacks, EventCallbackRecorder, WebhookHandler};
use ember::dispatcher::{Dispatcher, DispatcherConfig, EventHandler, HandlerRegistry};
use ember::ingress::{handle, serve, CallbackRecorder, CallbackStore, HttpRequest, IngressConfig};
use ember::store::{Db, EventRecord};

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

fn open_db(dir: &Path) -> Db {
    Db::open(&dir.join("ember.db")).expect("open main db")
}

fn webhook_rows(db: &Db) -> Vec<EventRecord> {
    db.list_events(None, 1000)
        .expect("list events")
        .into_iter()
        .filter(|ev| ev.kind.starts_with("webhook."))
        .collect()
}

fn recorder(db: &Db) -> EventCallbackRecorder {
    EventCallbackRecorder::new(db.clone())
}

#[test]
fn callback_enqueues_one_event() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_db(dir.path());
    let rec = recorder(&db);
    let body = r#"{"idempotency_key":"cb-1","action":"synthetic.ping"}"#;

    let first = handle(&rec, &config(), &authed("POST", "/v1/callbacks", body));
    assert_eq!(first.status, 202, "{}", first.body);
    assert!(first.body.contains("\"effects\":1"), "{}", first.body);

    let rows = webhook_rows(&db);
    assert_eq!(rows.len(), 1, "exactly one webhook event");
    assert_eq!(rows[0].kind, "webhook.callback");
    assert_eq!(rows[0].dedup_key, "cb-1");
    assert_eq!(rows[0].status, "pending");
    assert!(
        rows[0].payload_json.contains(r#""tenant":"staging""#),
        "{}",
        rows[0].payload_json
    );

    // Listing shape matches the legacy ledger endpoint.
    let list = handle(&rec, &config(), &authed("GET", "/v1/callbacks", ""));
    assert_eq!(list.status, 200);
    assert!(list.body.contains("\"count\":1"), "{}", list.body);
    assert!(list.body.contains("\"cb-1\""), "{}", list.body);
}

#[test]
fn cross_tenant_key_conflicts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_db(dir.path());
    let rec = recorder(&db);
    // Seed the key under a different tenant (as a production-tenant
    // delivery would), then deliver it as staging over HTTP.
    let body = r#"{"idempotency_key":"shared-1"}"#;
    rec.record("shared-1", "production", "callback", body)
        .expect("seed other tenant");

    let r = handle(&rec, &config(), &authed("POST", "/v1/callbacks", body));
    assert_eq!(
        r.status, 409,
        "cross-tenant reuse must conflict: {}",
        r.body
    );
    assert_eq!(
        webhook_rows(&db).len(),
        1,
        "original row kept, nothing added"
    );
}

#[test]
fn telegram_enqueues_webhook_event() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_db(dir.path());
    let rec = recorder(&db);
    let body = r#"{"update_id":424242,"message":{"chat":{"id":1},"text":"hi"}}"#;
    let headers = [("x-telegram-bot-api-secret-token", TG_SECRET)];

    let first = handle(
        &rec,
        &tg_config(),
        &req("POST", "/v1/telegram/webhook", &headers, body),
    );
    assert_eq!(first.status, 202, "{}", first.body);

    let rows = webhook_rows(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, "webhook.telegram");
    assert_eq!(rows[0].dedup_key, "telegram:424242");
}

#[tokio::test]
async fn dispatcher_claims_webhook_event() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_db(dir.path());
    let rec = recorder(&db);
    let body = r#"{"idempotency_key":"cb-dispatch"}"#;
    let r = handle(&rec, &config(), &authed("POST", "/v1/callbacks", body));
    assert_eq!(r.status, 202, "{}", r.body);

    let mut registry = HandlerRegistry::new();
    let handler: Arc<dyn EventHandler> = Arc::new(WebhookHandler);
    registry.register(&handler);
    let dispatcher = Dispatcher::new(db.clone(), registry, DispatcherConfig::default());
    let report = dispatcher
        .tick(ember::store::now_unix())
        .await
        .expect("tick");
    assert_eq!(report.claimed, 1);
    assert_eq!(report.completed, 1);

    let rows = webhook_rows(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "done");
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

fn spawn_serve(db_path: &Path) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let db = Db::open(db_path).expect("open db");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        serve(
            listener,
            Arc::new(EventCallbackRecorder::new(db)),
            Arc::new(config()),
            stop_thread,
        );
    });
    (addr, stop, thread)
}

fn post_callback(addr: &str, key: &str) -> String {
    let body = format!(r#"{{"idempotency_key":"{key}"}}"#);
    raw_http(
        addr,
        &format!(
            "POST /v1/callbacks HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\nx-ember-tenant: staging\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
}

#[test]
fn replay_and_restart_do_not_duplicate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("ember.db");

    let (addr, stop, thread) = spawn_serve(&db_path);
    let r = post_callback(&addr, "wire-1");
    assert!(r.starts_with("HTTP/1.1 202"), "expected 202, got: {r}");
    let r = post_callback(&addr, "wire-1");
    assert!(r.starts_with("HTTP/1.1 200"), "expected 200 dup, got: {r}");
    stop.store(true, Ordering::SeqCst);
    let _ = thread.join();

    // Restart against the same main DB: the key is still recorded once.
    let (addr2, stop2, thread2) = spawn_serve(&db_path);
    let r = post_callback(&addr2, "wire-1");
    assert!(r.starts_with("HTTP/1.1 200"), "after restart dup: {r}");
    stop2.store(true, Ordering::SeqCst);
    let _ = thread2.join();

    let db = Db::open(&db_path).expect("reopen");
    assert_eq!(webhook_rows(&db).len(), 1, "one event across restart");
}

#[test]
fn legacy_ledger_import_is_idempotent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy_path = dir.path().join("ingress.db");
    {
        let legacy = CallbackStore::open(&legacy_path).expect("legacy store");
        legacy
            .record(
                "old-1",
                TENANT,
                "callback",
                r#"{"idempotency_key":"old-1"}"#,
            )
            .expect("record callback");
        legacy
            .record("telegram:7", TENANT, "telegram", r#"{"update_id":7}"#)
            .expect("record telegram");
    }

    let db = open_db(dir.path());
    let first = import_legacy_callbacks(&db, &legacy_path).expect("first import");
    assert_eq!(first.imported, 2);
    assert_eq!(first.duplicates, 0);
    assert_eq!(first.conflicts, 0);

    let second = import_legacy_callbacks(&db, &legacy_path).expect("second import");
    assert_eq!(second.imported, 0);
    assert_eq!(second.duplicates, 2);

    let rows = webhook_rows(&db);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].dedup_key, "old-1");
    assert_eq!(rows[1].kind, "webhook.telegram");
}

fn free_addr() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind probe");
    let addr = listener.local_addr().expect("addr").to_string();
    drop(listener);
    addr
}

fn wait_exit(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            return child.wait().expect("reap after kill");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn wrapper_delegates_to_daemon() {
    let dir = tempfile::tempdir().expect("tempdir");
    let addr = free_addr();
    let wrapper_bin: PathBuf = PathBuf::from(env!("CARGO_BIN_EXE_ember-ingress"));
    let mut wrapper = Command::new(&wrapper_bin)
        .env("EMBER_DATA_DIR", dir.path())
        .env("EMBER_INGRESS_TOKEN", TOKEN)
        .env("EMBER_INGRESS_ADDR", &addr)
        .env("EMBER_INGRESS_DB", dir.path().join("ingress.db"))
        .env_remove("EMBER_DAEMON_HTTP")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wrapper");

    // Poll the daemon-hosted /healthz until the wrapper's daemon is up.
    let health = format!(
        "GET /healthz HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\nx-ember-tenant: staging\r\nconnection: close\r\n\r\n"
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut up = false;
    while Instant::now() < deadline {
        if wrapper.try_wait().expect("wrapper status").is_some() {
            break;
        }
        if let Ok(mut stream) = TcpStream::connect(&addr) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            if stream.write_all(health.as_bytes()).is_ok() {
                let mut resp = String::new();
                let _ = stream.read_to_string(&mut resp);
                if resp.starts_with("HTTP/1.1 200") {
                    up = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(up, "daemon-hosted listener never came up at {addr}");

    let r = post_callback(&addr, "wrap-1");
    assert!(r.starts_with("HTTP/1.1 202"), "expected 202, got: {r}");

    let db = open_db(dir.path());
    let rows = webhook_rows(&db);
    assert_eq!(rows.len(), 1, "wrapper delivery landed in main DB events");
    assert_eq!(rows[0].dedup_key, "wrap-1");
    drop(db);

    // SIGTERM to the wrapper must reach the daemon child (graceful
    // drain + exit), not orphan it.
    let status = Command::new("kill")
        .args(["-TERM", &wrapper.id().to_string()])
        .status()
        .expect("run kill -TERM");
    assert!(status.success(), "kill -TERM failed: {status:?}");
    let exit = wait_exit(&mut wrapper, Duration::from_secs(15));
    assert!(exit.success(), "wrapper exit: {exit:?}");
    assert!(
        TcpStream::connect(&addr).is_err(),
        "daemon listener must be down after wrapper SIGTERM"
    );
}
