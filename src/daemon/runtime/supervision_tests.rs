use super::*;
use crate::daemon::lock::{InstanceLock, LockError};

#[tokio::test]
async fn late_commit_warns_before_unlock_and_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let lock = InstanceLock::acquire(dir.path(), std::process::id()).unwrap();
    let db = crate::store::Db::open(&dir.path().join("fixture.db")).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (release, wait) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        let Some(EngineCommand::Shutdown { reply }) = rx.blocking_recv() else {
            unreachable!("expected shutdown");
        };
        reply.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        db.set_daemon_state("commit", "finished").unwrap();
        assert!(rx.try_recv().is_err());
        Ok(())
    });
    let engine = EngineHandle {
        control: EngineControl { tx },
        join: Some(join),
        status: EngineStatus {
            root_thread_id: None,
        },
    };
    let mut phases = Vec::new();
    let mut warn = |phase: &'static str| {
        phases.push(phase);
        assert!(matches!(
            InstanceLock::acquire(dir.path(), std::process::id()),
            Err(LockError::AlreadyRunning { .. })
        ));
        release.send(()).unwrap();
    };
    assert!(engine
        .shutdown_supervised(Duration::from_secs(1), Duration::from_millis(20), &mut warn)
        .await
        .ack
        .acknowledged());
    assert_eq!(phases, ["cleanup"]);
    drop(lock);
    let _next = InstanceLock::acquire(dir.path(), std::process::id()).unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("fixture.db")).unwrap();
    let value: String = conn
        .query_row(
            "SELECT value FROM daemon_state WHERE key='commit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "finished");
}

#[test]
fn stalled_readiness_warns_before_waiting_for_exit() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (ready, ready_rx) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        assert!(matches!(
            rx.blocking_recv(),
            Some(EngineCommand::Shutdown { .. })
        ));
        drop(ready);
        Ok(())
    });
    let mut phases = Vec::new();
    let res = await_ready(tx, &ready_rx, join, Duration::from_millis(20), |p| {
        phases.push(p);
    });
    assert!(matches!(res, Err(EngineError::Startup(_))));
    assert_eq!(phases, ["readiness"]);
}

#[tokio::test]
async fn slow_reply_and_cleanup_emit_distinct_warnings_once() {
    use crate::daemon::logging::{JsonLogger, LogConfig};
    let dir = tempfile::tempdir().unwrap();
    let mut logger = JsonLogger::open(LogConfig::in_data_dir(dir.path(), 4096, 1)).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (release, wait) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        let Some(EngineCommand::Shutdown { reply }) = rx.blocking_recv() else {
            unreachable!("expected shutdown");
        };
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(reply.send(()).is_err());
        assert!(rx.try_recv().is_err());
        Ok(())
    });
    let engine = EngineHandle {
        control: EngineControl { tx },
        join: Some(join),
        status: EngineStatus {
            root_thread_id: None,
        },
    };
    let budget = Duration::from_millis(20);
    let ack = engine
        .shutdown_supervised(budget, budget, |phase| {
            warn_overrun(&mut logger, phase);
            if phase == "cleanup" {
                release.send(()).unwrap();
            }
        })
        .await;
    assert!(!ack.ack.acknowledged());
    let log = std::fs::read_to_string(logger.path()).unwrap();
    let records: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    assert!(records
        .iter()
        .all(|r| r["event"] == "daemon.engine.overrun" && r["level"] == "warn"));
    assert_eq!(records[0]["phase"], "reply");
    assert_eq!(records[1]["phase"], "cleanup");
}

#[tokio::test]
async fn real_engine_retains_writer_lock_if_daemon_owner_is_dropped() {
    use crate::approver::{Decision, FixedApprover};
    let dir = tempfile::tempdir().unwrap();
    let lock = Arc::new(InstanceLock::acquire(dir.path(), std::process::id()).unwrap());
    let engine = spawn_supervised(
        super::tests::test_config(dir.path()),
        Arc::new(FixedApprover(Decision::Deny)),
        Arc::new(crate::daemon::session::SessionHub::new()),
        Some(lock.clone()),
        |_| unreachable!("unexpected readiness timeout"),
    )
    .unwrap();
    drop(lock);
    assert!(matches!(
        InstanceLock::acquire(dir.path(), std::process::id()),
        Err(LockError::AlreadyRunning { .. })
    ));
    assert!(engine.shutdown(DEFAULT_ENGINE_STOP_TIMEOUT).await);
    let _next = InstanceLock::acquire(dir.path(), std::process::id()).unwrap();
}
