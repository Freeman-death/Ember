use super::{test_db, ControlState, FakeRunner};
use crate::daemon::{claim_loop, DaemonConfig, DaemonExit, JsonLogger};
use crate::dispatcher::{Dispatcher, DispatcherConfig, HandlerRegistry};
use crate::store::{now_unix, EnqueueResult, NewEvent, EVENT_STATUS_PENDING};
use futures_util::FutureExt;
use std::sync::Arc;
use tokio::signal::unix::{signal, SignalKind};

#[tokio::test]
async fn shutdown_survives_a_gap_between_receivers() {
    let (dir, db) = test_db();
    let state = ControlState::new(db, Arc::new(FakeRunner), dir.path().join("socket"), "test");
    state.shutdown();
    assert_eq!(state.wait_for_shutdown().now_or_never(), Some(()));
}

#[tokio::test]
async fn shutdown_pending_before_the_first_tick_leaves_work_unclaimed() -> Result<(), &'static str>
{
    let (dir, db) = test_db();
    let config =
        DaemonConfig::from_lookup(dir.path().to_owned(), DispatcherConfig::default(), |_| None);
    let mut logger = JsonLogger::open(config.log.clone()).unwrap();
    let state = ControlState::new(
        db.clone(),
        Arc::new(FakeRunner),
        config.control.socket_path.clone(),
        "test",
    );
    let dispatcher = Dispatcher::new(
        db.clone(),
        HandlerRegistry::new(),
        config.dispatcher.clone(),
    );
    let event = NewEvent::new(None, "startup", "{}", "early", now_unix());
    let EnqueueResult::Inserted(id) = db.enqueue_event(&event).unwrap() else {
        return Err("fresh fixture unexpectedly contained the event");
    };
    let mut term = signal(SignalKind::terminate()).unwrap();
    let mut int = signal(SignalKind::interrupt()).unwrap();
    // Model the control listener accepting shutdown during startup reclaim.
    let _listener = state.shutdown.subscribe();
    state.shutdown();
    let exit = claim_loop(
        &db,
        &config,
        &dispatcher,
        &mut logger,
        &mut term,
        &mut int,
        Some(&state),
    )
    .await
    .unwrap();
    assert!(matches!(exit, DaemonExit::Drained));
    let pending = db.get_event(id).unwrap().unwrap();
    assert_eq!(pending.status, EVENT_STATUS_PENDING);
    assert_eq!(pending.attempts, 0);
    assert_eq!(pending.claimed_at, None);
    let logs = std::fs::read_to_string(logger.path()).unwrap();
    assert!(logs.contains("daemon.signal"));
    assert!(logs.contains("control.shutdown"));
    assert!(!logs.contains("dispatch.tick"));
    Ok(())
}
