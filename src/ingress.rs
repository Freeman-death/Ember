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
use std::path::Path;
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
    #[error("idempotency key already recorded for another tenant")]
    KeyConflict,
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
            Some(_) => Err(IngressError::KeyConflict),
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

    /// Every ledger row, oldest first, for the legacy-ledger import
    /// into the main DB's event queue (T01 slice 7). Read-only: the
    /// legacy file is never mutated by the import.
    pub fn rows(&self) -> Result<Vec<LegacyCallbackRow>, IngressError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| IngressError::Db("ledger lock poisoned".to_string()))?;
        let mut stmt = conn
            .prepare(
                "SELECT idempotency_key, tenant, source, payload, received_at \
                 FROM ingress_callbacks ORDER BY received_at, idempotency_key",
            )
            .map_err(|e| IngressError::Db(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(LegacyCallbackRow {
                    idempotency_key: r.get(0)?,
                    tenant: r.get(1)?,
                    source: r.get(2)?,
                    payload: r.get(3)?,
                    received_at: r.get(4)?,
                })
            })
            .map_err(|e| IngressError::Db(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| IngressError::Db(e.to_string()))?);
        }
        Ok(out)
    }
}

/// One row of the legacy `ingress_callbacks` ledger, as read for the
/// slice-7 import into the daemon event queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyCallbackRow {
    pub idempotency_key: String,
    pub tenant: String,
    pub source: String,
    pub payload: String,
    pub received_at: i64,
}

/// The recording seam behind [`handle`]/`serve` (T01 slice 7 step 1):
/// the pure HTTP handlers depend only on this trait, so the legacy
/// SQLite ledger ([`CallbackStore`]) and the daemon's event queue
/// (`daemon::ingress::EventCallbackRecorder`) share one auth/replay/
/// response implementation. Semantics are unchanged from the
/// ledger-only era: same key + tenant is [`RecordOutcome::Duplicate`],
/// same key under another tenant is [`IngressError::KeyConflict`].
pub trait CallbackRecorder: Send + Sync {
    fn record(
        &self,
        key: &str,
        tenant: &str,
        source: &str,
        payload: &str,
    ) -> Result<RecordOutcome, IngressError>;
    fn count(&self) -> Result<i64, IngressError>;
    fn keys(&self) -> Result<Vec<String>, IngressError>;
}

impl CallbackRecorder for CallbackStore {
    fn record(
        &self,
        key: &str,
        tenant: &str,
        source: &str,
        payload: &str,
    ) -> Result<RecordOutcome, IngressError> {
        CallbackStore::record(self, key, tenant, source, payload)
    }

    fn count(&self) -> Result<i64, IngressError> {
        CallbackStore::count(self)
    }

    fn keys(&self) -> Result<Vec<String>, IngressError> {
        CallbackStore::keys(self)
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
pub fn handle<R: CallbackRecorder + ?Sized>(
    store: &R,
    config: &IngressConfig,
    req: &HttpRequest,
) -> HttpResponse {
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

fn handle_callback<R: CallbackRecorder + ?Sized>(
    store: &R,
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

fn handle_telegram<R: CallbackRecorder + ?Sized>(
    store: &R,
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
    store: Arc<dyn CallbackRecorder>,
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
        &*state.store,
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

#[path = "ingress_serve.rs"]
mod serve_impl;
pub use serve_impl::{serve, serve_with_limits, serve_with_request_timeout};

#[cfg(test)]
#[path = "ingress_tests.rs"]
mod tests;
