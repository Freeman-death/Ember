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
async fn paused_prefix_cannot_starve_other_runs_or_global_work() {
    let (_dir, db) = test_db();
    let handler = Arc::new(RecordingHandler::new(&["test"], HandlerOutcome::Done));
    let calls = Arc::clone(&handler.calls);
    let paused: Vec<_> = (0..65)
        .map(|i| enqueue(&db, Some("a"), "test", &format!("a{i}"), 100))
        .collect();
    let global = enqueue(&db, None, "test", "global", 100);
    let active = enqueue(&db, Some("b"), "test", "active", 100);
    db.set_run_paused("a", true).unwrap();
    let rows = || {
        paused
            .iter()
            .map(|&id| db.get_event(id).unwrap().unwrap())
            .collect::<Vec<_>>()
    };
    let before = rows();
    let dispatcher = dispatcher_with(
        db.clone(),
        vec![handler],
        DispatcherConfig {
            concurrency: 1,
            ..Default::default()
        },
    );
    assert_eq!(dispatcher.tick(100).await.unwrap().completed, 2);
    assert_eq!(*calls.lock().unwrap(), [global, active]);
    assert_eq!(dispatcher.tick(101).await.unwrap().completed, 0);
    assert_eq!(rows(), before);
    db.set_run_paused("a", false).unwrap();
    for n in [32, 32, 1, 0] {
        assert_eq!(dispatcher.tick(102).await.unwrap().completed, n);
    }
    assert_eq!(calls.lock().unwrap()[2..], paused);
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
async fn failed_completion_transition_is_reported_separately_from_superseded_claim() {
    let (_dir, db) = test_db();
    let id = enqueue(&db, None, "node.completed", "transition-failure", 100);
    db.lock()
        .expect("store connection")
        .execute_batch(
            "CREATE TRIGGER reject_done BEFORE UPDATE OF status ON events
             WHEN NEW.status = 'done' BEGIN SELECT RAISE(ABORT, 'synthetic fault'); END;",
        )
        .expect("install synthetic transition failure");
    let handler = Arc::new(RecordingHandler::new(
        &["node.completed"],
        HandlerOutcome::Done,
    ));
    let dispatcher = dispatcher_with(db.clone(), vec![handler], DispatcherConfig::default());

    let report = dispatcher
        .tick(100)
        .await
        .expect("tick reports per-event failure");

    assert_eq!(report.claimed, 1);
    assert_eq!(report.completed, 0);
    assert_eq!(report.transition_errors, 1);
    assert_eq!(report.superseded, 0);
    let row = db.get_event(id).expect("get").expect("row");
    assert_eq!(row.status, "claimed");
    assert_eq!(row.last_error, None);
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

/// The production claim path applies the pause snapshot captured before
/// a concurrent resume, and releases skipped rows without leasing them.
#[test]
fn claim_eligible_uses_captured_pause_snapshot() {
    let (_dir, db) = test_db();
    let id1 = enqueue(&db, Some("run-a"), "node.completed", "p1", 100);
    let id2 = enqueue(&db, Some("run-a"), "node.completed", "p2", 100);
    let id3 = enqueue(&db, Some("run-b"), "node.completed", "p3", 100);
    db.set_run_paused("run-a", true).expect("pause run-a");
    let paused_snapshot: HashSet<String> = db
        .paused_runs()
        .expect("capture pause snapshot")
        .into_iter()
        .collect();

    // A resume after the snapshot applies to the next claim batch only.
    db.set_run_paused("run-a", false).expect("resume run-a");
    let (claimed, skipped) = db
        .claim_eligible(2, 100, 30, |run| run_paused(run, &paused_snapshot))
        .expect("claim eligible events");

    assert_eq!(skipped, 2, "both snapshotted paused rows are skipped");
    assert_eq!(
        claimed.iter().map(|event| event.id).collect::<Vec<_>>(),
        [id3]
    );
    for id in [id1, id2] {
        let row = db.get_event(id).expect("get skipped row").expect("row");
        assert_eq!(row.status, EVENT_STATUS_PENDING);
        assert_eq!(row.attempts, 0);
        assert_eq!(row.lease_until, None);
    }
    let claimed_row = db.get_event(id3).expect("get claimed row").expect("row");
    assert_eq!(claimed_row.status, "claimed");
    assert_eq!(claimed_row.lease_until, Some(130));

    // The next snapshot sees the resume, so the remaining rows are
    // claimed together in id order and respect the batch limit.
    let resumed_snapshot: HashSet<String> = db
        .paused_runs()
        .expect("capture resumed snapshot")
        .into_iter()
        .collect();
    let (resumed, skipped) = db
        .claim_eligible(2, 101, 30, |run| run_paused(run, &resumed_snapshot))
        .expect("claim resumed events");
    assert_eq!(skipped, 0);
    assert_eq!(
        resumed.iter().map(|event| event.id).collect::<Vec<_>>(),
        [id1, id2]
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
        if db.get_event(id).expect("get").map(|r| r.status).as_deref() == Some(EVENT_STATUS_DONE) {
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
