//! Daemon-hosted HTTP ingress (T01 slice 7, D7): the standalone
//! `ember-ingress` ledger becomes `webhook.*` rows in the daemon's
//! main event queue.
//!
//! * [`EventCallbackRecorder`] is the slice-7
//!   [`crate::ingress::CallbackRecorder`] implementation backed by the
//!   event store: the dedup key is exactly the legacy idempotency key,
//!   the tenant rides in the payload, same-tenant replay is a
//!   duplicate and cross-tenant reuse is a conflict (the legacy
//!   ledger's semantics, carried over unchanged).
//! * [`WebhookHandler`] registers `webhook.callback` /
//!   `webhook.telegram` with the dispatcher as acknowledge-only
//!   handlers: claiming and completing the event is the whole effect
//!   for now (channel work is T12); handlers stay idempotent per D3.
//! * [`import_legacy_callbacks`] moves legacy `ingress_callbacks`
//!   rows into the main DB as events with their original keys and
//!   timestamps; replaying it is a no-op.
//!
//! This module only exists in builds with `--features http-ingress`.
//! Enabling the feature never opens a port: the daemon binds the
//! listener only when `--http` is given ([`super::DaemonConfig`]).
//! Tokens and payloads are never logged here.

use crate::dispatcher::{DaemonCtx, EventHandler, HandlerOutcome};
use crate::ingress::{
    CallbackRecorder, CallbackStore, IngressError, LegacyCallbackRow, RecordOutcome,
};
use crate::store::{
    now_unix, Db, NewEvent, SqliteStoreError, WebhookEnqueueResult, WEBHOOK_CALLBACK_KIND,
    WEBHOOK_TELEGRAM_KIND,
};
use async_trait::async_trait;
use serde_json::json;
use std::path::{Path, PathBuf};

/// Map a recording source to its event kind.
fn kind_for_source(source: &str) -> &'static str {
    if source == "telegram" {
        WEBHOOK_TELEGRAM_KIND
    } else {
        WEBHOOK_CALLBACK_KIND
    }
}

/// Payload stored on every webhook event: tenant + source envelope
/// around the original request body (parsed, so handlers see JSON;
/// a non-JSON legacy payload is preserved verbatim as a string).
fn webhook_payload_json(tenant: &str, source: &str, payload: &str) -> String {
    let inner = serde_json::from_str(payload)
        .unwrap_or_else(|_| serde_json::Value::String(payload.to_string()));
    json!({ "tenant": tenant, "source": source, "payload": inner }).to_string()
}

/// [`CallbackRecorder`] over the daemon event queue: recording a
/// callback enqueues one `webhook.*` event (or reports the
/// duplicate/conflict the legacy ledger would have).
pub struct EventCallbackRecorder {
    db: Db,
}

impl EventCallbackRecorder {
    pub fn new(db: Db) -> Self {
        EventCallbackRecorder { db }
    }
}

impl CallbackRecorder for EventCallbackRecorder {
    fn record(
        &self,
        key: &str,
        tenant: &str,
        source: &str,
        payload: &str,
    ) -> Result<RecordOutcome, IngressError> {
        let ev = NewEvent::new(
            None,
            kind_for_source(source),
            webhook_payload_json(tenant, source, payload),
            key,
            now_unix(),
        );
        match self
            .db
            .enqueue_webhook_event(&ev)
            .map_err(|e| IngressError::Db(e.to_string()))?
        {
            WebhookEnqueueResult::Inserted(_) => Ok(RecordOutcome::New),
            WebhookEnqueueResult::Duplicate => Ok(RecordOutcome::Duplicate),
            WebhookEnqueueResult::Conflict => Err(IngressError::KeyConflict),
        }
    }

    fn count(&self) -> Result<i64, IngressError> {
        self.db
            .count_webhook_events()
            .map_err(|e| IngressError::Db(e.to_string()))
    }

    fn keys(&self) -> Result<Vec<String>, IngressError> {
        self.db
            .webhook_dedup_keys(1000)
            .map_err(|e| IngressError::Db(e.to_string()))
    }
}

/// Acknowledge-only handler for `webhook.*` events: the enqueue was
/// the durable effect (persist intent → act), so handling is
/// idempotent by construction and has no external side effects until
/// the channel layer (T12) consumes these kinds.
pub struct WebhookHandler;

#[async_trait]
impl EventHandler for WebhookHandler {
    fn kinds(&self) -> &[&'static str] {
        &[WEBHOOK_CALLBACK_KIND, WEBHOOK_TELEGRAM_KIND]
    }

    async fn handle(
        &self,
        _ev: &crate::store::EventRecord,
        _ctx: &DaemonCtx,
    ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>> {
        Ok(HandlerOutcome::Done)
    }
}

/// Legacy ledger location for the import: `EMBER_INGRESS_DB` when set
/// (the standalone binary's env contract), else
/// `<data-dir>/ingress.db` next to the main database.
pub fn legacy_ledger_path(data_dir: &Path) -> PathBuf {
    match std::env::var("EMBER_INGRESS_DB") {
        Ok(v) if !v.trim().is_empty() => PathBuf::from(v),
        _ => data_dir.join("ingress.db"),
    }
}

/// What one [`import_legacy_callbacks`] pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub imported: usize,
    pub duplicates: usize,
    pub conflicts: usize,
}

#[derive(Debug)]
pub enum ImportError {
    /// The legacy ledger could not be read (missing is *not* an
    /// error: a fresh install has nothing to import).
    LegacyUnavailable,
    Store(SqliteStoreError),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::LegacyUnavailable => {
                f.write_str("legacy ingress ledger is unavailable or unreadable")
            }
            ImportError::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ImportError {}

impl From<SqliteStoreError> for ImportError {
    fn from(e: SqliteStoreError) -> Self {
        ImportError::Store(e)
    }
}

/// Move every legacy `ingress_callbacks` row into the main DB as a
/// `webhook.*` event with its original idempotency key and
/// `received_at`. Idempotent: a replay reports duplicates (and any
/// cross-tenant conflicts) without writing new rows or producing a
/// second effect. A missing ledger file imports nothing.
pub fn import_legacy_callbacks(db: &Db, legacy_path: &Path) -> Result<ImportReport, ImportError> {
    if !legacy_path.exists() {
        return Ok(ImportReport::default());
    }
    let store = CallbackStore::open(legacy_path).map_err(|_| ImportError::LegacyUnavailable)?;
    let rows: Vec<LegacyCallbackRow> = store.rows().map_err(|_| ImportError::LegacyUnavailable)?;
    let mut report = ImportReport::default();
    for row in &rows {
        let ev = NewEvent::new(
            None,
            kind_for_source(&row.source),
            webhook_payload_json(&row.tenant, &row.source, &row.payload),
            &row.idempotency_key,
            row.received_at,
        );
        match db.enqueue_webhook_event(&ev)? {
            WebhookEnqueueResult::Inserted(_) => report.imported += 1,
            WebhookEnqueueResult::Duplicate => report.duplicates += 1,
            WebhookEnqueueResult::Conflict => report.conflicts += 1,
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_maps_to_webhook_kinds() {
        assert_eq!(kind_for_source("telegram"), WEBHOOK_TELEGRAM_KIND);
        assert_eq!(kind_for_source("callback"), WEBHOOK_CALLBACK_KIND);
        assert_eq!(kind_for_source("anything-else"), WEBHOOK_CALLBACK_KIND);
    }

    #[test]
    fn payload_json_envelopes_tenant_source_and_body() {
        let out = webhook_payload_json("staging", "callback", r#"{"a":1}"#);
        let value: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(value["tenant"], "staging");
        assert_eq!(value["source"], "callback");
        assert_eq!(value["payload"]["a"], 1);
        // Non-JSON legacy payloads survive verbatim as a string.
        let out = webhook_payload_json("staging", "callback", "not json");
        let value: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(value["payload"], "not json");
    }
}
