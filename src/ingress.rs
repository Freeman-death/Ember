//! P3 authenticated ingress + replay-safe callback ledger.
//!
//! This module is the network boundary for the Dokploy staging service
//! (`ember-ingress` binary). It deliberately does NOT run an agent loop:
//! an authenticated callback is recorded exactly once in a durable SQLite
//! ledger (the "effect" at this boundary) and later adapter code may act
//! on the ledger. A duplicate delivery of the same idempotency key —
//! including after a restart — returns `duplicate` and records nothing new.
//!
//! Auth model (fail closed):
//! * Every route except the Telegram webhook requires
//!   `Authorization: Bearer <EMBER_INGRESS_TOKEN>` (constant-time compare)
//!   and an `X-Ember-Tenant` header equal to the configured tenant.
//!   Missing/wrong token -> 401; missing/wrong tenant -> 403.
//! * The optional Telegram webhook route instead requires the
//!   `X-Telegram-Bot-Api-Secret-Token` header to match
//!   `EMBER_TELEGRAM_WEBHOOK_SECRET` (Telegram's own mechanism). If no
//!   secret is configured the route is disabled (404). No live Hermes
//!   gateway token or bot token is ever consulted here.
//! * Startup refuses to run without a token of at least 16 characters.

use std::io::Read;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

/// Minimum acceptable ingress token / webhook secret length.
pub const MIN_SECRET_LEN: usize = 16;
/// Maximum accepted request body for callback payloads (64 KiB).
pub const MAX_BODY_LEN: usize = 64 * 1024;
/// Maximum idempotency-key length accepted from a caller.
pub const MAX_KEY_LEN: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum IngressError {
    #[error("ingress token is missing or shorter than {0} characters")]
    WeakToken(usize),
    #[error("telegram webhook secret is shorter than {0} characters")]
    WeakTelegramSecret(usize),
    #[error("tenant must not be empty")]
    EmptyTenant,
    #[error("database error: {0}")]
    Db(String),
}

#[derive(Debug, Clone)]
pub struct IngressConfig {
    pub token: String,
    pub tenant: String,
    pub telegram_secret: Option<String>,
    /// Build/deploy revision reported by /healthz for readback checks.
    pub revision: String,
}

impl IngressConfig {
    /// Build config from the environment. Fails closed: a missing or
    /// short token is an error, never a default.
    pub fn from_env() -> Result<Self, IngressError> {
        let token = std::env::var("EMBER_INGRESS_TOKEN").unwrap_or_default();
        if token.len() < MIN_SECRET_LEN {
            return Err(IngressError::WeakToken(MIN_SECRET_LEN));
        }
        let tenant =
            std::env::var("EMBER_INGRESS_TENANT").unwrap_or_else(|_| "staging".to_string());
        if tenant.trim().is_empty() {
            return Err(IngressError::EmptyTenant);
        }
        let telegram_secret = match std::env::var("EMBER_TELEGRAM_WEBHOOK_SECRET") {
            Ok(v) if !v.trim().is_empty() => {
                if v.len() < MIN_SECRET_LEN {
                    return Err(IngressError::WeakTelegramSecret(MIN_SECRET_LEN));
                }
                Some(v)
            }
            _ => None,
        };
        let revision = std::env::var("EMBER_REVISION").unwrap_or_else(|_| "unknown".to_string());
        Ok(Self {
            token,
            tenant,
            telegram_secret,
            revision,
        })
    }

    pub fn new(token: impl Into<String>, tenant: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            tenant: tenant.into(),
            telegram_secret: None,
            revision: "test".to_string(),
        }
    }
}

/// Constant-time equality for secrets (length is not treated as secret).
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u32;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as u32;
    }
    diff == 0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOutcome {
    /// First delivery: the effect row was inserted.
    New,
    /// Same key + tenant already recorded: no new effect.
    Duplicate,
}

/// Durable callback ledger. One row per idempotency key.
pub struct CallbackStore {
    conn: Mutex<Connection>,
}

impl CallbackStore {
    pub fn open(path: &Path) -> Result<Self, IngressError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| IngressError::Db(e.to_string()))?;
            }
        }
        let conn = Connection::open(path).map_err(|e| IngressError::Db(e.to_string()))?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| IngressError::Db(e.to_string()))?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(|e| IngressError::Db(e.to_string()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ingress_callbacks (
                idempotency_key TEXT PRIMARY KEY,
                tenant          TEXT NOT NULL,
                source          TEXT NOT NULL,
                payload         TEXT NOT NULL,
                received_at     INTEGER NOT NULL
            );",
        )
        .map_err(|e| IngressError::Db(e.to_string()))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Record a callback effect exactly once per (key, tenant).
    /// Same key under a *different* tenant is a conflict, not a duplicate.
    pub fn record(
        &self,
        key: &str,
        tenant: &str,
        source: &str,
        payload: &str,
    ) -> Result<RecordOutcome, IngressError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| IngressError::Db("ledger lock poisoned".to_string()))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| IngressError::Db(e.to_string()))?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT tenant FROM ingress_callbacks WHERE idempotency_key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| IngressError::Db(e.to_string()))?;
        match existing {
            Some(t) if t == tenant => {
                tx.commit().map_err(|e| IngressError::Db(e.to_string()))?;
                Ok(RecordOutcome::Duplicate)
            }
            Some(_) => Err(IngressError::Db(
                "idempotency key already recorded for another tenant".to_string(),
            )),
            None => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                tx.execute(
                    "INSERT INTO ingress_callbacks
                        (idempotency_key, tenant, source, payload, received_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![key, tenant, source, payload, now],
                )
                .map_err(|e| IngressError::Db(e.to_string()))?;
                tx.commit().map_err(|e| IngressError::Db(e.to_string()))?;
                Ok(RecordOutcome::New)
            }
        }
    }

    pub fn count(&self) -> Result<i64, IngressError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| IngressError::Db("ledger lock poisoned".to_string()))?;
        conn.query_row("SELECT COUNT(*) FROM ingress_callbacks", [], |r| r.get(0))
            .map_err(|e| IngressError::Db(e.to_string()))
    }

    pub fn keys(&self) -> Result<Vec<String>, IngressError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| IngressError::Db("ledger lock poisoned".to_string()))?;
        let mut stmt = conn
            .prepare("SELECT idempotency_key FROM ingress_callbacks ORDER BY received_at, idempotency_key LIMIT 1000")
            .map_err(|e| IngressError::Db(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| IngressError::Db(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| IngressError::Db(e.to_string()))?);
        }
        Ok(out)
    }
}

#[derive(Debug, Default)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

impl HttpResponse {
    fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            body: body.to_string(),
        }
    }
    fn error(status: u16, message: &str) -> Self {
        Self::json(status, &json!({ "error": message }))
    }
}

/// Pure request handling (no socket I/O) so auth/replay logic is
/// unit-testable and the TCP wrapper stays thin.
pub fn handle(store: &CallbackStore, config: &IngressConfig, req: &HttpRequest) -> HttpResponse {
    // Telegram webhook authenticates with its own secret header, exactly
    // like Telegram sends it; it can never fall back to the generic token.
    if req.method == "POST" && req.path == "/v1/telegram/webhook" {
        return handle_telegram(store, config, req);
    }
    // All other routes: bearer token first, then tenant.
    let presented = req
        .header("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if presented.is_empty() || !constant_time_eq(presented, &config.token) {
        return HttpResponse::error(401, "unauthorized");
    }
    match req.header("x-ember-tenant") {
        Some(t) if constant_time_eq(t, &config.tenant) => {}
        _ => return HttpResponse::error(403, "unknown or missing tenant"),
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/healthz") => HttpResponse::json(
            200,
            &json!({
                "status": "ok",
                "revision": config.revision,
                "tenant": config.tenant,
            }),
        ),
        ("POST", "/v1/callbacks") => handle_callback(store, config, req, "callback"),
        ("GET", "/v1/callbacks") => match (store.count(), store.keys()) {
            (Ok(count), Ok(keys)) => {
                HttpResponse::json(200, &json!({ "count": count, "keys": keys }))
            }
            _ => HttpResponse::error(500, "ledger unavailable"),
        },
        _ => HttpResponse::error(404, "not found"),
    }
}

fn handle_callback(
    store: &CallbackStore,
    config: &IngressConfig,
    req: &HttpRequest,
    source: &str,
) -> HttpResponse {
    if req.body.len() > MAX_BODY_LEN {
        return HttpResponse::error(413, "payload too large");
    }
    let value: Value = match serde_json::from_str(&req.body) {
        Ok(v) => v,
        Err(_) => return HttpResponse::error(400, "invalid json body"),
    };
    let key = match value.get("idempotency_key").and_then(Value::as_str) {
        Some(k) if !k.is_empty() && k.len() <= MAX_KEY_LEN => k.to_string(),
        _ => return HttpResponse::error(400, "idempotency_key required"),
    };
    match store.record(&key, &config.tenant, source, &req.body) {
        Ok(RecordOutcome::New) => HttpResponse::json(
            202,
            &json!({ "status": "accepted", "idempotency_key": key, "effects": 1 }),
        ),
        Ok(RecordOutcome::Duplicate) => HttpResponse::json(
            200,
            &json!({ "status": "duplicate", "idempotency_key": key, "effects": 1 }),
        ),
        Err(_) => HttpResponse::error(409, "idempotency key conflict"),
    }
}

fn handle_telegram(
    store: &CallbackStore,
    config: &IngressConfig,
    req: &HttpRequest,
) -> HttpResponse {
    let Some(secret) = &config.telegram_secret else {
        return HttpResponse::error(404, "telegram adapter disabled");
    };
    let presented = req.header("x-telegram-bot-api-secret-token").unwrap_or("");
    if presented.is_empty() || !constant_time_eq(presented, secret) {
        return HttpResponse::error(401, "unauthorized");
    }
    if req.body.len() > MAX_BODY_LEN {
        return HttpResponse::error(413, "payload too large");
    }
    let value: Value = match serde_json::from_str(&req.body) {
        Ok(v) => v,
        Err(_) => return HttpResponse::error(400, "invalid json body"),
    };
    let Some(update_id) = value.get("update_id").and_then(Value::as_i64) else {
        return HttpResponse::error(400, "update_id required");
    };
    let key = format!("telegram:{update_id}");
    match store.record(&key, &config.tenant, "telegram", &req.body) {
        Ok(RecordOutcome::New) => HttpResponse::json(
            202,
            &json!({ "status": "accepted", "idempotency_key": key, "effects": 1 }),
        ),
        Ok(RecordOutcome::Duplicate) => HttpResponse::json(
            200,
            &json!({ "status": "duplicate", "idempotency_key": key, "effects": 1 }),
        ),
        Err(_) => HttpResponse::error(409, "idempotency key conflict"),
    }
}

/// Read one HTTP/1.1 request (Content-Length only; chunked is rejected).
/// Kept for `security_service`, which still uses this parser; the
/// ingress `serve` above runs on axum since T00 Q8 and does not
/// call this. Removal lands with the Q11 security-feature freeze.
/// Returns None on EOF/garbage — the caller simply closes the connection.
pub fn read_request(stream: &mut std::net::TcpStream) -> Option<HttpRequest> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    header_end = pos;
                    break;
                }
                if buf.len() > 128 * 1024 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let (k, v) = (k.trim().to_string(), v.trim().to_string());
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse().ok()?;
                if content_length > MAX_BODY_LEN {
                    content_length = MAX_BODY_LEN + 1;
                }
            }
            headers.push((k, v));
        }
    }
    let mut body_bytes = buf[header_end + 4..].to_vec();
    while body_bytes.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body_bytes.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }
    body_bytes.truncate(content_length.min(body_bytes.len()));
    Some(HttpRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Default per-request timeout for [`serve`]: a client that stalls
/// mid-request (slowloris-style trickle) is cut off after this long.
/// Matches the old hand-written parser's 10s read timeout.
pub const REQUEST_TIMEOUT_SECS: u64 = 10;
/// Default HTTP/1 header-read timeout for [`serve`] (T00b B2): a client
/// that never finishes sending request headers (slowloris) is cut off
/// after this long. Configurable via `EMBER_INGRESS_HEADER_TIMEOUT_SECS`.
pub const DEFAULT_HEADER_TIMEOUT_SECS: u64 = REQUEST_TIMEOUT_SECS;
/// Default concurrent-connection cap for [`serve`] (T00b B2).
/// Configurable via `EMBER_INGRESS_MAX_CONNECTIONS`.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

/// Minimum interval between "connection cap reached" log lines.
const REJECTION_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Resource limits applied by [`serve_with_limits`].
///
/// * `request_timeout` — tower `TimeoutLayer` budget once headers are
///   parsed (the pre-B2 behaviour, still enforced).
/// * `header_timeout` — hyper HTTP/1 header-read timeout: the whole
///   header block must arrive within this long or the connection is
///   closed. `Duration::ZERO` is treated as
///   [`DEFAULT_HEADER_TIMEOUT_SECS`].
/// * `max_connections` — cap on concurrently served connections;
///   excess connections are closed immediately. `0` is treated as `1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServeLimits {
    pub request_timeout: Duration,
    pub header_timeout: Duration,
    pub max_connections: usize,
}

impl Default for ServeLimits {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(REQUEST_TIMEOUT_SECS),
            header_timeout: Duration::from_secs(DEFAULT_HEADER_TIMEOUT_SECS),
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }
}

/// Parse a positive integer env value. `None`, empty, non-numeric,
/// zero, negative, and overflowing values are all rejected so callers
/// fall back to a safe default instead of bricking the server.
fn parse_positive_u64(value: Option<&str>) -> Option<u64> {
    value?.trim().parse::<u64>().ok().filter(|v| *v > 0)
}

fn parse_positive_duration(value: Option<&str>) -> Option<Duration> {
    parse_positive_u64(value).map(Duration::from_secs)
}

fn parse_positive_count(value: Option<&str>) -> Option<usize> {
    parse_positive_u64(value)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| *v > 0)
}

/// `EMBER_INGRESS_HEADER_TIMEOUT_SECS` if set to a positive integer,
/// else `fallback`. An invalid value is logged and also falls back.
fn header_timeout_from_env(fallback: Duration) -> Duration {
    match std::env::var("EMBER_INGRESS_HEADER_TIMEOUT_SECS") {
        Ok(v) => match parse_positive_duration(Some(&v)) {
            Some(d) => d,
            None => {
                eprintln!(
                    "ember-ingress: ignoring invalid EMBER_INGRESS_HEADER_TIMEOUT_SECS={v:?}; using {fallback:?}"
                );
                fallback
            }
        },
        Err(_) => fallback,
    }
}

/// `EMBER_INGRESS_MAX_CONNECTIONS` if set to a positive integer,
/// else the default. An invalid value is logged and falls back.
fn max_connections_from_env() -> usize {
    match std::env::var("EMBER_INGRESS_MAX_CONNECTIONS") {
        Ok(v) => match parse_positive_count(Some(&v)) {
            Some(n) => n,
            None => {
                eprintln!(
                    "ember-ingress: ignoring invalid EMBER_INGRESS_MAX_CONNECTIONS={v:?}; using {DEFAULT_MAX_CONNECTIONS}"
                );
                DEFAULT_MAX_CONNECTIONS
            }
        },
        Err(_) => DEFAULT_MAX_CONNECTIONS,
    }
}

/// Whether a connection-cap rejection may be logged at `now` given the
/// time of the previous rejection log (at most once per minute).
fn rejection_log_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= REJECTION_LOG_INTERVAL)
}

#[derive(Clone)]
struct AppState {
    store: Arc<CallbackStore>,
    config: Arc<IngressConfig>,
}

fn into_axum_response(resp: HttpResponse) -> axum::response::Response {
    use axum::response::IntoResponse;
    let status = axum::http::StatusCode::from_u16(resp.status)
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        resp.body,
    )
        .into_response()
}

/// axum adapter: converts a real HTTP request into the pure
/// [`HttpRequest`] and delegates to [`handle`], preserving its
/// exact semantics (auth before routing, idempotency, status
/// codes). The whole router is this one fallback handler so the
/// auth-first ordering of `handle` is unchanged.
async fn axum_handler(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: axum::extract::Request,
) -> axum::response::Response {
    let method = req.method().as_str().to_string();
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| req.uri().path().to_string());
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    // Cap collection at MAX_BODY_LEN + 1: anything larger is the
    // same 413 `handle` would produce for an oversized body.
    let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_BODY_LEN + 1).await {
        Ok(b) => b,
        Err(_) => return into_axum_response(HttpResponse::error(413, "payload too large")),
    };
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    let resp = handle(
        &state.store,
        &state.config,
        &HttpRequest {
            method,
            path,
            headers,
            body,
        },
    );
    into_axum_response(resp)
}

/// Serve the ingress on a real HTTP stack (axum/hyper, T00 Q8).
///
/// Signature unchanged from the hand-written parser era: a std
/// `TcpListener`, the store/config arcs, and a stop flag tests can
/// flip to shut the server down (graceful shutdown). Internally a
/// current-thread tokio runtime drives axum on this thread, so
/// callers keep spawning it on a plain std thread.
///
/// T00b B2 hardening, applied on top of the axum router: a hyper
/// HTTP/1 header-read timeout ([`DEFAULT_HEADER_TIMEOUT_SECS`]s,
/// `EMBER_INGRESS_HEADER_TIMEOUT_SECS`) so slow-header clients are
/// cut off before headers are even parsed, and a concurrent-connection
/// cap ([`DEFAULT_MAX_CONNECTIONS`], `EMBER_INGRESS_MAX_CONNECTIONS`)
/// enforced with a semaphore in the accept loop.
pub fn serve(
    listener: TcpListener,
    store: Arc<CallbackStore>,
    config: Arc<IngressConfig>,
    stop: Arc<AtomicBool>,
) {
    let limits = ServeLimits {
        header_timeout: header_timeout_from_env(Duration::from_secs(DEFAULT_HEADER_TIMEOUT_SECS)),
        max_connections: max_connections_from_env(),
        ..ServeLimits::default()
    };
    serve_with_limits(listener, store, config, stop, limits);
}

/// [`serve`] with an explicit per-request timeout (slow-client
/// cut-off). Tests use a short timeout for the slowloris case.
///
/// The header-read timeout falls back to `timeout` unless
/// `EMBER_INGRESS_HEADER_TIMEOUT_SECS` is set; the connection cap
/// comes from `EMBER_INGRESS_MAX_CONNECTIONS` or its default.
pub fn serve_with_request_timeout(
    listener: TcpListener,
    store: Arc<CallbackStore>,
    config: Arc<IngressConfig>,
    stop: Arc<AtomicBool>,
    timeout: Duration,
) {
    let limits = ServeLimits {
        request_timeout: timeout,
        header_timeout: header_timeout_from_env(timeout),
        max_connections: max_connections_from_env(),
    };
    serve_with_limits(listener, store, config, stop, limits);
}

/// [`serve`] with explicit [`ServeLimits`]. The accept loop is owned
/// here (instead of `axum::serve`) so each connection can be served
/// through a `hyper_util::server::conn::auto::Builder` carrying the
/// header-read timeout, and gated by a semaphore connection cap.
/// Graceful shutdown mirrors `axum::serve`: flipping `stop` stops
/// accepting, asks in-flight connections to shut down gracefully,
/// and returns once they have finished.
pub fn serve_with_limits(
    listener: TcpListener,
    store: Arc<CallbackStore>,
    config: Arc<IngressConfig>,
    stop: Arc<AtomicBool>,
    limits: ServeLimits,
) {
    let header_timeout = if limits.header_timeout.is_zero() {
        Duration::from_secs(DEFAULT_HEADER_TIMEOUT_SECS)
    } else {
        limits.header_timeout
    };
    let max_connections = limits.max_connections.max(1);
    let app = build_ingress_app(store, config, limits.request_timeout);

    let _ = listener.set_nonblocking(true);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ember-ingress: cannot start tokio runtime: {e}");
            return;
        }
    };
    runtime.block_on(run_ingress_loop(
        listener,
        app,
        header_timeout,
        max_connections,
        stop,
    ));
}

/// The axum router: fallback handler, body limit, per-request
/// timeout layer, ledger state. Extracted verbatim from
/// `serve_with_limits`.
fn build_ingress_app(
    store: Arc<CallbackStore>,
    config: Arc<IngressConfig>,
    request_timeout: Duration,
) -> axum::Router<()> {
    use axum::extract::DefaultBodyLimit;
    use tower_http::timeout::TimeoutLayer;

    axum::Router::new()
        .fallback(axum_handler)
        .layer(DefaultBodyLimit::max(MAX_BODY_LEN))
        .layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .with_state(AppState { store, config })
}

/// Accept loop + graceful drain. Extracted verbatim from
/// `serve_with_limits`.
async fn run_ingress_loop(
    listener: TcpListener,
    app: axum::Router<()>,
    header_timeout: Duration,
    max_connections: usize,
    stop: Arc<AtomicBool>,
) {
    let tokio_listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ember-ingress: cannot convert listener: {e}");
            return;
        }
    };
    let semaphore = Arc::new(tokio::sync::Semaphore::new(max_connections));
    // Shutdown signal: the watcher task drops its receiver when
    // `stop` flips, which closes every `signal_tx.closed()` future
    // (accept loop and per-connection tasks), as in axum::serve.
    let (signal_tx, signal_rx) = tokio::sync::watch::channel(());
    spawn_stop_watcher(stop, signal_rx);
    // Completion signal: each connection task holds a clone of
    // `close_rx`; the accept loop waits on `close_tx.closed()`
    // once it stops accepting.
    let (close_tx, close_rx) = tokio::sync::watch::channel(());
    let mut last_rejection_log: Option<std::time::Instant> = None;

    loop {
        let accepted = tokio::select! {
            conn = tokio_listener.accept() => conn,
            _ = signal_tx.closed() => break,
        };
        let (socket, _remote_addr) = match accepted {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("ember-ingress: accept error: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = signal_tx.closed() => break,
                }
                continue;
            }
        };
        // Connection cap: excess connections are closed at once,
        // logged at most once per minute. The permit is held by
        // the connection task for the connection's lifetime.
        let permit = match try_acquire_permit(&semaphore, max_connections, &mut last_rejection_log)
        {
            Some(permit) => permit,
            None => continue,
        };
        tokio::spawn(serve_one_connection(
            socket,
            app.clone(),
            header_timeout,
            permit,
            signal_tx.clone(),
            close_rx.clone(),
        ));
    }

    drop(close_rx);
    drop(tokio_listener);
    close_tx.closed().await;
}

/// Poll `stop` and drop the shutdown receiver when it flips.
/// Extracted verbatim from `serve_with_limits`.
fn spawn_stop_watcher(stop: Arc<AtomicBool>, signal_rx: tokio::sync::watch::Receiver<()>) {
    tokio::spawn(async move {
        while !stop.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(signal_rx);
    });
}

/// Acquire one connection permit, logging (throttled) when the cap
/// is reached. Extracted verbatim from `serve_with_limits`.
fn try_acquire_permit(
    semaphore: &Arc<tokio::sync::Semaphore>,
    max_connections: usize,
    last_rejection_log: &mut Option<std::time::Instant>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    match semaphore.clone().try_acquire_owned() {
        Ok(permit) => Some(permit),
        Err(_) => {
            let now = std::time::Instant::now();
            if rejection_log_due(*last_rejection_log, now) {
                eprintln!(
                    "ember-ingress: connection cap {max_connections} reached; closing excess connection"
                );
                *last_rejection_log = Some(now);
            }
            None
        }
    }
}

/// Serve one accepted connection through hyper with the header-read
/// timeout, holding its semaphore permit until the connection ends.
/// Extracted verbatim from `serve_with_limits`.
async fn serve_one_connection(
    socket: tokio::net::TcpStream,
    app: axum::Router<()>,
    header_timeout: Duration,
    permit: tokio::sync::OwnedSemaphorePermit,
    signal_tx: tokio::sync::watch::Sender<()>,
    close_rx: tokio::sync::watch::Receiver<()>,
) {
    use tower::ServiceExt as _;

    let _permit = permit;
    let hyper_service = hyper_util::service::TowerToHyperService::new(app.clone().map_request(
        |req: axum::http::Request<hyper::body::Incoming>| req.map(axum::body::Body::new),
    ));
    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header_timeout);
    let builder = builder.http1_only();
    let io = hyper_util::rt::TokioIo::new(socket);
    let mut conn = std::pin::pin!(builder.serve_connection_with_upgrades(io, hyper_service));
    tokio::select! {
        result = conn.as_mut() => {
            // Connection errors (incl. header timeouts) are
            // client faults; axum::serve likewise only
            // traces them. Nothing to do but move on.
            let _ = result;
        }
        _ = signal_tx.closed() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
    drop(close_rx);
}

#[cfg(test)]
#[path = "ingress_tests.rs"]
mod tests;
