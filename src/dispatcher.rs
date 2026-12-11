//! Event dispatcher (T01 slice 3): the loop that consumes the
//! slice-2 event store. It claims due events in batches, runs the
//! registered handler for each event's `kind` with bounded
//! concurrency, and applies the outcome back to the store:
//!
//! * [`HandlerOutcome::Done`] → [`Db::complete_event`]
//! * [`HandlerOutcome::Retry`] → [`Db::retry_event`] at
//!   `now + after_secs` (or at the store backoff
//!   `min(2^attempts × 5s, 10min)` when `after_secs == 0`); at
//!   `max_attempts` the row dead-letters instead of re-pending.
//! * [`HandlerOutcome::Fail`] → [`Db::fail_event`] (terminal).
//! * handler `Err` → retry at the store backoff with the error as
//!   `last_error` (transient until attempts run out).
//! * no handler registered for the kind → `fail_event` with a
//!   "no handler registered" `last_error`.
//!
//! Pause is a filter, not a kill (T01 D5): while `global_paused` is
//! set a tick claims nothing; an event whose run is paused is
//! released straight back to `pending` untouched
//! ([`Db::release_claimed_event`]) and never reaches a handler.
//! The paused-run set is snapshotted **once at the start of a tick**
//! ([`Db::paused_runs`]) and applied uniformly to every event in the
//! batch: a `run.resume` that lands mid-tick cannot split one run's
//! claimed batch into released-now vs dispatched-now, which would
//! rotate the resume order away from `id` order (issue #24 acceptance
//! "resume → processed in `id` order"). Every event of a run therefore
//! sees the same pause verdict — either the whole batch is released
//! (and claimed together, in `(available_at, id)` order, on a later
//! tick) or the whole batch is dispatched.
//! Run pause is currently the `run_paused:<run_id>` daemon_state
//! keys (see `store::events`); when T03 lands `runs.status`, the
//! backing check changes behind [`Db::paused_runs`] and this
//! module does not change.
//!
//! A tick is one drain pass: reclaim expired leases, then claim up
//! to `claim_limit` due events and process that batch. Because
//! claimed rows sit under a lease while the batch drains, the
//! lease should comfortably exceed a tick's duration; a crashed
//! claim is recovered by the next tick's reclaim (at-least-once,
//! handlers are idempotent per T01 D3). The daemon process, its
//! signal handling, and the control socket are slice 4+; [`run`]
//! here is only the polling loop those will drive.

use crate::store::{
    configured_event_lease_secs, event_retry_available_at, Db, EventRecord, SqliteStoreError,
    EVENT_STATUS_DEAD,
};
use async_trait::async_trait;
use futures_util::stream::{self, StreamExt};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Default handler concurrency (`EMBER_DISPATCH_CONCURRENCY`).
pub const DEFAULT_DISPATCH_CONCURRENCY: usize = 4;
/// Default events claimed per tick.
pub const DEFAULT_CLAIM_LIMIT: usize = 32;

/// What a handler decided for one event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandlerOutcome {
    Done,
    /// Retry after `after_secs` (0 = store backoff); `reason` becomes
    /// the row's `last_error`.
    Retry {
        after_secs: u64,
        reason: String,
    },
    /// Permanent failure: `last_error` set, row terminally `failed`.
    Fail(String),
}

/// Context handed to handlers. Slice 3 carries just the store; the
/// slice-4 daemon enriches it (run state, shutdown, …).
#[derive(Clone)]
pub struct DaemonCtx {
    pub db: Db,
}

/// A handler for one or more event kinds. Implementations must be
/// idempotent (T01 D3): a crashed claim is redelivered after its
/// lease expires, so "already done" must be checked first.
#[async_trait]
pub trait EventHandler: Send + Sync {
    fn kinds(&self) -> &[&'static str];
    async fn handle(
        &self,
        ev: &EventRecord,
        ctx: &DaemonCtx,
    ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>>;
}

/// `kind` → handler registry. Registering a second handler for a
/// kind replaces the first.
#[derive(Default)]
pub struct HandlerRegistry {
    by_kind: HashMap<String, Arc<dyn EventHandler>>,
}

impl HandlerRegistry {
    pub fn new() -> Self {
        HandlerRegistry {
            by_kind: HashMap::new(),
        }
    }

    pub fn register(&mut self, handler: &Arc<dyn EventHandler>) -> &mut Self {
        for kind in handler.kinds() {
            self.by_kind
                .insert((*kind).to_string(), Arc::clone(handler));
        }
        self
    }

    pub fn get(&self, kind: &str) -> Option<Arc<dyn EventHandler>> {
        self.by_kind.get(kind).map(Arc::clone)
    }

    pub fn len(&self) -> usize {
        self.by_kind.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_kind.is_empty()
    }
}

/// Pure parse of `EMBER_DISPATCH_CONCURRENCY` (default 4): a missing,
/// unparsable, or non-positive value falls back to the default.
pub fn dispatch_concurrency_setting(value: Option<&str>) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_DISPATCH_CONCURRENCY)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatcherConfig {
    /// Max handlers running at once in one tick.
    pub concurrency: usize,
    /// Lease stamped on claimed events (`EMBER_EVENT_LEASE_SECS`).
    pub lease_secs: i64,
    /// Max events claimed per tick.
    pub claim_limit: usize,
    /// Sleep between ticks in [`Dispatcher::run`].
    pub poll_interval: Duration,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        DispatcherConfig {
            concurrency: DEFAULT_DISPATCH_CONCURRENCY,
            lease_secs: crate::store::DEFAULT_EVENT_LEASE_SECS,
            claim_limit: DEFAULT_CLAIM_LIMIT,
            poll_interval: Duration::from_millis(250),
        }
    }
}

impl DispatcherConfig {
    /// Card env config: `EMBER_DISPATCH_CONCURRENCY` (4) and
    /// `EMBER_EVENT_LEASE_SECS` (300).
    pub fn from_env() -> Self {
        DispatcherConfig {
            concurrency: dispatch_concurrency_setting(
                std::env::var("EMBER_DISPATCH_CONCURRENCY").ok().as_deref(),
            ),
            lease_secs: configured_event_lease_secs(),
            ..Self::default()
        }
    }
}

/// What one tick did. Counts only transitions that actually fired;
/// a row superseded mid-tick (e.g. its lease reclaimed by another
/// claim) counts in `claimed` but in no outcome bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DispatchReport {
    pub reclaimed: usize,
    pub claimed: usize,
    pub skipped_paused: usize,
    pub completed: usize,
    pub retried: usize,
    pub dead_lettered: usize,
    pub failed: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Applied {
    Done,
    Retried,
    Dead,
    Failed,
}

pub struct Dispatcher {
    db: Db,
    registry: HandlerRegistry,
    config: DispatcherConfig,
}

impl Dispatcher {
    /// Build a dispatcher. Zero/negative config values are clamped
    /// to sane minimums (concurrency/claim_limit/lease ≥ 1) so a
    /// misconfiguration can never stall or spin the loop.
    pub fn new(db: Db, registry: HandlerRegistry, mut config: DispatcherConfig) -> Self {
        config.concurrency = config.concurrency.max(1);
        config.claim_limit = config.claim_limit.max(1);
        config.lease_secs = config.lease_secs.max(1);
        Dispatcher {
            db,
            registry,
            config,
        }
    }

    pub fn config(&self) -> &DispatcherConfig {
        &self.config
    }

    /// One drain pass at `now` (unix epoch seconds): reclaim expired
    /// leases, short-circuit while globally paused, snapshot the
    /// paused-run set, claim due events, release run-paused ones back
    /// to `pending`, and run handlers for the rest with at most
    /// `config.concurrency` in flight. Claimed order is the store's
    /// `(available_at, id)`.
    ///
    /// The paused-run set is read **once** here and applied to the
    /// whole batch, so a `run.resume` landing mid-tick cannot split a
    /// run's claimed batch into released-now vs dispatched-now (which
    /// would rotate the resume order away from `id` order — issue #24
    /// acceptance). A run paused at snapshot time has every event
    /// released; a run resumed at snapshot time has every event
    /// dispatched. A pause that lands after the snapshot is treated
    /// as in-flight (D5 soft pause: the current tick finishes).
    pub async fn tick(&self, now: i64) -> Result<DispatchReport, SqliteStoreError> {
        let mut report = DispatchReport {
            reclaimed: self.db.reclaim_expired_leases(now)?,
            ..DispatchReport::default()
        };
        if self.db.is_global_paused()? {
            return Ok(report);
        }
        let paused_runs: HashSet<String> = self.db.paused_runs()?.into_iter().collect();
        let claimed = self
            .db
            .claim_batch(self.config.claim_limit, now, self.config.lease_secs)?;
        report.claimed = claimed.len();
        let (to_dispatch, paused_events) = partition_claimed(claimed, &paused_runs);
        for ev in &paused_events {
            if self.db.release_claimed_event(ev.id)? {
                report.skipped_paused += 1;
            }
        }
        let ctx = DaemonCtx {
            db: self.db.clone(),
        };
        let db = self.db.clone();
        let registry = &self.registry;
        let results = stream::iter(to_dispatch)
            .map(|ev| {
                let handler = registry.get(&ev.kind);
                let db = db.clone();
                let ctx = ctx.clone();
                async move { handle_and_apply(&db, handler, &ev, &ctx, now).await }
            })
            .buffer_unordered(self.config.concurrency)
            .collect::<Vec<_>>()
            .await;
        for applied in results.into_iter().flatten() {
            match applied {
                Applied::Done => report.completed += 1,
                Applied::Retried => report.retried += 1,
                Applied::Dead => report.dead_lettered += 1,
                Applied::Failed => report.failed += 1,
            }
        }
        Ok(report)
    }

    /// Poll ticks until `shutdown` flips true (or its sender drops).
    /// Store errors are swallowed and retried next poll — a
    /// transient failure must not kill the loop; the slice-4 daemon
    /// owns logging/shutdown policy around this.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }
            let _ = self.tick(crate::store::now_unix()).await;
            if self.config.poll_interval.is_zero() {
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(self.config.poll_interval) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    }
}

/// Split a claimed batch against a **single** pause snapshot: events
/// whose run is in `paused_runs` are returned as `paused_events` (to
/// be released back to `pending`), the rest as `to_dispatch` (in the
/// store's `(available_at, id)` order). Because the snapshot is read
/// once per tick, every event of a run gets the same verdict — the
/// property that keeps a mid-tick `run.resume` from rotating the
/// resume order (issue #24). Pure; no store access.
fn partition_claimed(
    claimed: Vec<EventRecord>,
    paused_runs: &HashSet<String>,
) -> (Vec<EventRecord>, Vec<EventRecord>) {
    let mut to_dispatch = Vec::with_capacity(claimed.len());
    let mut paused_events = Vec::new();
    for ev in claimed {
        let paused = ev
            .run_id
            .as_deref()
            .is_some_and(|run_id| paused_runs.contains(run_id));
        if paused {
            paused_events.push(ev);
        } else {
            to_dispatch.push(ev);
        }
    }
    (to_dispatch, paused_events)
}

/// Run one event's handler (if any) and apply the outcome.
/// `None` means the row was superseded before the transition fired.
async fn handle_and_apply(
    db: &Db,
    handler: Option<Arc<dyn EventHandler>>,
    ev: &EventRecord,
    ctx: &DaemonCtx,
    now: i64,
) -> Option<Applied> {
    let Some(handler) = handler else {
        db.fail_event(
            ev.id,
            &format!("no handler registered for kind '{}'", ev.kind),
        )
        .ok()?;
        return Some(Applied::Failed);
    };
    match handler.handle(ev, ctx).await {
        Ok(HandlerOutcome::Done) => {
            if db.complete_event(ev.id, now).ok()? {
                Some(Applied::Done)
            } else {
                None
            }
        }
        Ok(HandlerOutcome::Retry { after_secs, reason }) => {
            let available_at = if after_secs > 0 {
                now.saturating_add(after_secs as i64)
            } else {
                event_retry_available_at(now, ev.attempts + 1)
            };
            apply_retry(db, ev, &reason, available_at)
        }
        Ok(HandlerOutcome::Fail(reason)) => {
            if db.fail_event(ev.id, &reason).ok()? {
                Some(Applied::Failed)
            } else {
                None
            }
        }
        Err(e) => apply_retry(
            db,
            ev,
            &e.to_string(),
            event_retry_available_at(now, ev.attempts + 1),
        ),
    }
}

fn apply_retry(db: &Db, ev: &EventRecord, reason: &str, available_at: i64) -> Option<Applied> {
    if !db.retry_event(ev.id, reason, available_at).ok()? {
        return None;
    }
    match db.get_event(ev.id).ok()? {
        Some(row) if row.status == EVENT_STATUS_DEAD => Some(Applied::Dead),
        _ => Some(Applied::Retried),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        EnqueueResult, NewEvent, EVENT_STATUS_DEAD, EVENT_STATUS_DONE, EVENT_STATUS_FAILED,
        EVENT_STATUS_PENDING,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("t.db")).expect("open");
        (dir, db)
    }

    fn enqueue(db: &Db, run_id: Option<&str>, kind: &str, dedup: &str, now: i64) -> i64 {
        let ev = NewEvent::new(run_id.map(str::to_string), kind, "{}", dedup, now);
        match db.enqueue_event(&ev).expect("enqueue") {
            EnqueueResult::Inserted(id) => id,
            EnqueueResult::Duplicate => 0,
        }
    }

    struct RecordingHandler {
        kinds: &'static [&'static str],
        calls: Arc<std::sync::Mutex<Vec<i64>>>,
        outcome: HandlerOutcome,
    }

    impl RecordingHandler {
        fn new(kinds: &'static [&'static str], outcome: HandlerOutcome) -> Self {
            RecordingHandler {
                kinds,
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
                outcome,
            }
        }
    }

    #[async_trait]
    impl EventHandler for RecordingHandler {
        fn kinds(&self) -> &[&'static str] {
            self.kinds
        }
        async fn handle(
            &self,
            ev: &EventRecord,
            _ctx: &DaemonCtx,
        ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>> {
            self.calls.lock().expect("calls lock").push(ev.id);
            Ok(self.outcome.clone())
        }
    }

    struct ErrHandler {
        kinds: &'static [&'static str],
    }

    #[async_trait]
    impl EventHandler for ErrHandler {
        fn kinds(&self) -> &[&'static str] {
            self.kinds
        }
        async fn handle(
            &self,
            _ev: &EventRecord,
            _ctx: &DaemonCtx,
        ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>> {
            Err(std::io::Error::other("boom").into())
        }
    }

    fn dispatcher_with(
        db: Db,
        handlers: Vec<Arc<dyn EventHandler>>,
        config: DispatcherConfig,
    ) -> Dispatcher {
        let mut registry = HandlerRegistry::new();
        for handler in handlers {
            registry.register(&handler);
        }
        Dispatcher::new(db, registry, config)
    }

    #[tokio::test]
    async fn dispatcher_completes_done_events() {
        let (_dir, db) = test_db();
        let handler = Arc::new(RecordingHandler::new(
            &["node.completed"],
            HandlerOutcome::Done,
        ));
        let calls = Arc::clone(&handler.calls);
        let id1 = enqueue(&db, Some("run-1"), "node.completed", "d1", 100);
        let id2 = enqueue(&db, Some("run-1"), "node.completed", "d2", 100);
        let dispatcher = dispatcher_with(db.clone(), vec![handler], DispatcherConfig::default());
        let report = dispatcher.tick(100).await.expect("tick");
        assert_eq!(report.claimed, 2);
        assert_eq!(report.completed, 2);
        let mut seen = calls.lock().expect("calls lock").clone();
        seen.sort_unstable();
        assert_eq!(seen, [id1, id2]);
        for id in [id1, id2] {
            let row = db.get_event(id).expect("get").expect("row");
            assert_eq!(row.status, EVENT_STATUS_DONE);
            assert_eq!(row.done_at, Some(100));
        }
    }

    #[tokio::test]
    async fn global_pause_blocks_claims_then_resume_processes_in_id_order() {
        let (_dir, db) = test_db();
        let handler = Arc::new(RecordingHandler::new(
            &["node.completed"],
            HandlerOutcome::Done,
        ));
        let calls = Arc::clone(&handler.calls);
        let id1 = enqueue(&db, None, "node.completed", "g1", 100);
        let id2 = enqueue(&db, None, "node.completed", "g2", 100);
        db.set_global_paused(true).expect("pause");
        let dispatcher = dispatcher_with(db.clone(), vec![handler], DispatcherConfig::default());
        let report = dispatcher.tick(100).await.expect("tick paused");
        assert_eq!(report.claimed, 0);
        assert_eq!(report.completed, 0);
        assert!(calls.lock().expect("calls lock").is_empty());
        for id in [id1, id2] {
            assert_eq!(
                db.get_event(id).expect("get").expect("row").status,
                EVENT_STATUS_PENDING,
                "paused events stay pending"
            );
        }
        db.set_global_paused(false).expect("resume");
        let report = dispatcher.tick(100).await.expect("tick resumed");
        assert_eq!(report.completed, 2);
        assert_eq!(*calls.lock().expect("calls lock"), [id1, id2], "id order");
    }

    #[tokio::test]
    async fn run_pause_skips_only_that_run_and_stays_pending() {
        let (_dir, db) = test_db();
        let handler = Arc::new(RecordingHandler::new(
            &["node.completed"],
            HandlerOutcome::Done,
        ));
        let calls = Arc::clone(&handler.calls);
        let paused_id = enqueue(&db, Some("run-a"), "node.completed", "pa", 100);
        let other_id = enqueue(&db, Some("run-b"), "node.completed", "pb", 100);
        let global_id = enqueue(&db, None, "node.completed", "pc", 100);
        db.set_run_paused("run-a", true).expect("pause run-a");
        let dispatcher = dispatcher_with(db.clone(), vec![handler], DispatcherConfig::default());
        let report = dispatcher.tick(100).await.expect("tick");
        assert_eq!(report.claimed, 3);
        assert_eq!(report.skipped_paused, 1);
        assert_eq!(report.completed, 2);
        let mut seen = calls.lock().expect("calls lock").clone();
        seen.sort_unstable();
        assert_eq!(seen, [other_id, global_id].into_iter().collect::<Vec<_>>());
        let row = db.get_event(paused_id).expect("get").expect("row");
        assert_eq!(row.status, EVENT_STATUS_PENDING);
        assert_eq!(row.attempts, 0);
        assert_eq!(row.lease_until, None);
        db.set_run_paused("run-a", false).expect("resume run-a");
        let report = dispatcher.tick(101).await.expect("tick resumed");
        assert_eq!(report.completed, 1);
        assert_eq!(
            db.get_event(paused_id).expect("get").expect("row").status,
            EVENT_STATUS_DONE
        );
    }

    /// Regression (#24 rework): a run's claimed batch is partitioned
    /// against ONE pause snapshot, so a `run.resume` landing after the
    /// snapshot cannot split it into released-now vs dispatched-now.
    /// A paused run's whole batch is released together and, once
    /// resumed, claimed together and dispatched in `id` order — never
    /// a cyclic rotation (`3,1,2` / `2,3,1`).
    #[tokio::test]
    async fn paused_run_batch_is_released_atomically_then_resumes_in_id_order() {
        let (_dir, db) = test_db();
        let handler = Arc::new(RecordingHandler::new(
            &["node.completed"],
            HandlerOutcome::Done,
        ));
        let calls = Arc::clone(&handler.calls);
        let id1 = enqueue(&db, Some("run-a"), "node.completed", "a1", 100);
        let id2 = enqueue(&db, Some("run-a"), "node.completed", "a2", 100);
        let id3 = enqueue(&db, Some("run-a"), "node.completed", "a3", 100);
        db.set_run_paused("run-a", true).expect("pause run-a");
        let dispatcher = dispatcher_with(db.clone(), vec![handler], DispatcherConfig::default());

        // Paused tick: the whole batch is released, nothing dispatched.
        let report = dispatcher.tick(100).await.expect("paused tick");
        assert_eq!(report.claimed, 3);
        assert_eq!(
            report.skipped_paused, 3,
            "every event of the paused run is released together"
        );
        assert_eq!(report.completed, 0);
        assert!(calls.lock().expect("calls lock").is_empty());
        for id in [id1, id2, id3] {
            assert_eq!(
                db.get_event(id).expect("get").expect("row").status,
                EVENT_STATUS_PENDING
            );
        }

        // Resume: the whole batch is claimed together and dispatched in
        // `id` order.
        db.set_run_paused("run-a", false).expect("resume run-a");
        let report = dispatcher.tick(100).await.expect("resumed tick");
        assert_eq!(report.claimed, 3);
        assert_eq!(report.skipped_paused, 0);
        assert_eq!(report.completed, 3);
        assert_eq!(
            *calls.lock().expect("calls lock"),
            [id1, id2, id3],
            "resume must process in id order, never a rotation"
        );
    }

    /// `partition_claimed` applies one snapshot uniformly: the same
    /// snapshot always yields the same partition (no per-event live
    /// reads), and a run's events are all-or-nothing.
    #[test]
    fn partition_claimed_applies_one_snapshot_uniformly() {
        let (_dir, db) = test_db();
        let id1 = enqueue(&db, Some("run-a"), "node.completed", "p1", 100);
        let id2 = enqueue(&db, Some("run-a"), "node.completed", "p2", 100);
        let id3 = enqueue(&db, Some("run-b"), "node.completed", "p3", 100);
        let claimed: Vec<EventRecord> = [id1, id2, id3]
            .iter()
            .map(|id| db.get_event(*id).expect("get").expect("row"))
            .collect();

        let mut paused = HashSet::new();
        paused.insert("run-a".to_string());
        let (to_dispatch, released) = partition_claimed(claimed.clone(), &paused);
        assert_eq!(
            released.iter().map(|e| e.id).collect::<Vec<_>>(),
            [id1, id2]
        );
        assert_eq!(to_dispatch.iter().map(|e| e.id).collect::<Vec<_>>(), [id3]);

        // Re-partitioning with the same snapshot is identical: a resume
        // that lands after the snapshot cannot change the verdict.
        let (to_dispatch2, released2) = partition_claimed(claimed.clone(), &paused);
        assert_eq!(released2.len(), 2);
        assert_eq!(to_dispatch2.len(), 1);

        // Nothing paused: the whole batch dispatches in `id` order.
        let (to_dispatch, released) = partition_claimed(claimed, &HashSet::new());
        assert!(released.is_empty());
        assert_eq!(
            to_dispatch.iter().map(|e| e.id).collect::<Vec<_>>(),
            [id1, id2, id3]
        );
    }

    #[tokio::test]
    async fn retry_after_secs_delays_until_due() {
        let (_dir, db) = test_db();
        let handler = Arc::new(RecordingHandler::new(
            &["flaky"],
            HandlerOutcome::Retry {
                after_secs: 100,
                reason: "later".into(),
            },
        ));
        let calls = Arc::clone(&handler.calls);
        let id = enqueue(&db, None, "flaky", "r1", 100);
        let dispatcher = dispatcher_with(db.clone(), vec![handler], DispatcherConfig::default());
        let report = dispatcher.tick(100).await.expect("tick");
        assert_eq!(report.retried, 1);
        let row = db.get_event(id).expect("get").expect("row");
        assert_eq!(row.status, EVENT_STATUS_PENDING);
        assert_eq!(row.attempts, 1);
        assert_eq!(row.available_at, 200);
        assert_eq!(row.last_error.as_deref(), Some("later"));
        let report = dispatcher.tick(199).await.expect("tick early");
        assert_eq!(report.claimed, 0);
        assert_eq!(calls.lock().expect("calls lock").len(), 1);
        let report = dispatcher.tick(200).await.expect("tick due");
        assert_eq!(report.retried, 1);
        assert_eq!(calls.lock().expect("calls lock").len(), 2);
    }

    #[tokio::test]
    async fn retry_zero_uses_backoff_and_dead_letters_at_max_attempts() {
        let (_dir, db) = test_db();
        let handler = Arc::new(RecordingHandler::new(
            &["flaky"],
            HandlerOutcome::Retry {
                after_secs: 0,
                reason: "again".into(),
            },
        ));
        let calls = Arc::clone(&handler.calls);
        let mut ev = NewEvent::new(None, "flaky", "{}", "r2", 0);
        ev.max_attempts = Some(3);
        let id = match db.enqueue_event(&ev).expect("enqueue") {
            EnqueueResult::Inserted(id) => id,
            EnqueueResult::Duplicate => 0,
        };
        let dispatcher = dispatcher_with(db.clone(), vec![handler], DispatcherConfig::default());
        let report = dispatcher.tick(0).await.expect("tick1");
        assert_eq!(report.retried, 1);
        let row = db.get_event(id).expect("get").expect("row");
        assert_eq!(row.available_at, 10, "first backoff: 2^1*5s");
        let report = dispatcher.tick(9).await.expect("tick early1");
        assert_eq!(report.claimed, 0);
        let report = dispatcher.tick(10).await.expect("tick2");
        assert_eq!(report.retried, 1);
        let row = db.get_event(id).expect("get").expect("row");
        assert_eq!(row.available_at, 30, "second backoff: +2^2*5s");
        let report = dispatcher.tick(29).await.expect("tick early2");
        assert_eq!(report.claimed, 0);
        let report = dispatcher.tick(30).await.expect("tick3");
        assert_eq!(
            report.dead_lettered, 1,
            "third failure reaches max_attempts=3"
        );
        let row = db.get_event(id).expect("get").expect("row");
        assert_eq!(row.status, EVENT_STATUS_DEAD);
        assert_eq!(row.attempts, 3);
        assert_eq!(row.last_error.as_deref(), Some("again"));
        assert_eq!(calls.lock().expect("calls lock").len(), 3);
        let report = dispatcher.tick(10_000).await.expect("tick dead");
        assert_eq!(report.claimed, 0, "dead is never claimed again");
    }

    #[tokio::test]
    async fn fail_unhandled_and_error_outcomes() {
        let (_dir, db) = test_db();
        let fail_handler = Arc::new(RecordingHandler::new(
            &["bad"],
            HandlerOutcome::Fail("permanent".into()),
        ));
        let err_handler: Arc<dyn EventHandler> = Arc::new(ErrHandler { kinds: &["flaky"] });
        let fail_id = enqueue(&db, None, "bad", "f1", 100);
        let unknown_id = enqueue(&db, None, "mystery", "f2", 100);
        let err_id = enqueue(&db, None, "flaky", "f3", 100);
        let dispatcher = dispatcher_with(
            db.clone(),
            vec![fail_handler, err_handler],
            DispatcherConfig::default(),
        );
        let report = dispatcher.tick(100).await.expect("tick");
        assert_eq!(report.failed, 2, "Fail outcome + unhandled kind");
        assert_eq!(report.retried, 1, "handler Err retries with backoff");
        let row = db.get_event(fail_id).expect("get fail").expect("row");
        assert_eq!(row.status, EVENT_STATUS_FAILED);
        assert_eq!(row.last_error.as_deref(), Some("permanent"));
        let row = db.get_event(unknown_id).expect("get unknown").expect("row");
        assert_eq!(row.status, EVENT_STATUS_FAILED);
        assert!(
            row.last_error
                .as_deref()
                .unwrap_or_default()
                .contains("no handler registered"),
            "{:?}",
            row.last_error
        );
        let row = db.get_event(err_id).expect("get err").expect("row");
        assert_eq!(row.status, EVENT_STATUS_PENDING);
        assert_eq!(row.attempts, 1);
        assert_eq!(row.available_at, 110, "Err retry uses store backoff");
        assert!(
            row.last_error
                .as_deref()
                .unwrap_or_default()
                .contains("boom"),
            "{:?}",
            row.last_error
        );
    }

    struct SlowHandler {
        calls: Arc<AtomicUsize>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl EventHandler for SlowHandler {
        fn kinds(&self) -> &[&'static str] {
            &["slow"]
        }
        async fn handle(
            &self,
            _ev: &EventRecord,
            _ctx: &DaemonCtx,
        ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(HandlerOutcome::Done)
        }
    }

    #[tokio::test]
    async fn concurrency_is_bounded() {
        let (_dir, db) = test_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(SlowHandler {
            calls: Arc::clone(&calls),
            in_flight: Arc::clone(&in_flight),
            max_in_flight: Arc::clone(&max_in_flight),
        });
        for i in 0..10 {
            enqueue(&db, None, "slow", &format!("s{i}"), 100);
        }
        let config = DispatcherConfig {
            concurrency: 2,
            claim_limit: 20,
            ..DispatcherConfig::default()
        };
        let dispatcher = dispatcher_with(db, vec![handler], config);
        let report = dispatcher.tick(100).await.expect("tick");
        assert_eq!(report.completed, 10);
        assert_eq!(calls.load(Ordering::SeqCst), 10);
        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            2,
            "handlers run in parallel up to the bound, never past it"
        );
    }

    #[test]
    fn config_setting_and_clamping() {
        assert_eq!(dispatch_concurrency_setting(None), 4);
        assert_eq!(dispatch_concurrency_setting(Some("2")), 2);
        assert_eq!(dispatch_concurrency_setting(Some(" 3 ")), 3);
        assert_eq!(dispatch_concurrency_setting(Some("0")), 4);
        assert_eq!(dispatch_concurrency_setting(Some("-1")), 4);
        assert_eq!(dispatch_concurrency_setting(Some("x")), 4);
        assert_eq!(DispatcherConfig::default().concurrency, 4);
        assert_eq!(DispatcherConfig::default().lease_secs, 300);

        let (_dir, db) = test_db();
        let dispatcher = Dispatcher::new(
            db,
            HandlerRegistry::new(),
            DispatcherConfig {
                concurrency: 0,
                claim_limit: 0,
                lease_secs: 0,
                poll_interval: Duration::ZERO,
            },
        );
        assert_eq!(dispatcher.config().concurrency, 1);
        assert_eq!(dispatcher.config().claim_limit, 1);
        assert_eq!(dispatcher.config().lease_secs, 1);
    }

    #[tokio::test]
    async fn run_loop_processes_and_shuts_down() {
        let (_dir, db) = test_db();
        let handler = Arc::new(RecordingHandler::new(
            &["node.completed"],
            HandlerOutcome::Done,
        ));
        let id = enqueue(
            &db,
            None,
            "node.completed",
            "loop1",
            crate::store::now_unix(),
        );
        let config = DispatcherConfig {
            poll_interval: Duration::from_millis(5),
            ..DispatcherConfig::default()
        };
        let dispatcher = Arc::new(dispatcher_with(db.clone(), vec![handler], config));
        let (tx, rx) = watch::channel(false);
        let task = {
            let dispatcher = Arc::clone(&dispatcher);
            tokio::spawn(async move { dispatcher.run(rx).await })
        };
        let mut done = false;
        for _ in 0..400 {
            if db.get_event(id).expect("get").map(|r| r.status).as_deref()
                == Some(EVENT_STATUS_DONE)
            {
                done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(done, "run loop must process the enqueued event");
        tx.send(true).expect("shutdown send");
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("run loop must exit on shutdown")
            .expect("run task panicked");
    }
}
