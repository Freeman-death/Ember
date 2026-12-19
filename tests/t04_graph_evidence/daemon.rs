use super::{start, Db, KEY};
use ember::store::{runs::RunStatus, NewEvent};
use ember::sys::process::{kill_group, probe_pid, GroupSignal};
use serde_json::json;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Running {
    daemon: Child,
    pid: Option<i32>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.filter(|p| probe_pid(*p)) {
            kill_group(pid, GroupSignal::Kill);
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

fn daemon(root: &std::path::Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(["daemon", "--foreground"])
        .current_dir(root)
        .env("EMBER_DATA_DIR", root)
        .env("EMBER_WORKSPACE", root)
        .env("EMBER_DB", root.join("db"))
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_WORKFLOW_COMMANDS", "1")
        .env("EMBER_WORKFLOW_TEST_TIMEOUT_SECS", "180")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

fn launch(root: &std::path::Path) -> (Running, Db) {
    let db = Db::open(&root.join("db")).unwrap();
    start(
        &db,
        &json!({"command":"echo $$ > marker; exec sleep 120","timeout_secs":180}),
    );
    let daemon = daemon(root);
    let mut running = Running { daemon, pid: None };
    let before = Instant::now();
    while running.pid.is_none() {
        assert!(running.daemon.try_wait().unwrap().is_none());
        assert!(
            before.elapsed() < Duration::from_secs(30),
            "command never started"
        );
        running.pid = std::fs::read_to_string(root.join("marker"))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(probe_pid(running.pid.unwrap()));
    (running, db)
}

#[test]
fn cancellation_interrupts_inflight_command() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut running, db) = launch(tmp.path());
    let before = Instant::now();
    db.enqueue_event(&NewEvent::new(
        Some(KEY.run_id.into()),
        "user.command",
        r#"{"command":"cancel"}"#,
        "cancel",
        10,
    ))
    .unwrap();
    while db.get_run(KEY.run_id).unwrap().unwrap().status != RunStatus::Cancelled
        || probe_pid(running.pid.unwrap())
    {
        assert!(running.daemon.try_wait().unwrap().is_none());
        assert!(
            before.elapsed() < Duration::from_secs(15),
            "cancellation did not stop command"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn sigterm_reaps_inflight_command_before_daemon_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut running, _db) = launch(tmp.path());
    let before = Instant::now();
    assert!(Command::new("kill")
        .arg("-TERM")
        .arg(running.daemon.id().to_string())
        .status()
        .unwrap()
        .success());
    loop {
        if let Some(status) = running.daemon.try_wait().unwrap() {
            assert!(status.success());
            assert!(
                !probe_pid(running.pid.unwrap()),
                "command survived shutdown"
            );
            break;
        }
        assert!(
            before.elapsed() < Duration::from_secs(30),
            "daemon missed shutdown deadline"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn command_intent_store_failure_uses_dispatcher_retry_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = Db::open(&root.join("db")).unwrap();
    start(&db, &json!({"command":"touch ran"}));
    rusqlite::Connection::open(root.join("db")).unwrap().execute_batch(
        "CREATE TRIGGER deny_intent BEFORE INSERT ON events WHEN NEW.kind='node.command_started'
         BEGIN SELECT RAISE(ABORT,'intent unavailable'); END;"
    ).unwrap();
    let daemon = Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(["daemon", "--foreground"])
        .current_dir(root)
        .env("EMBER_DATA_DIR", root)
        .env("EMBER_WORKSPACE", root)
        .env("EMBER_DB", root.join("db"))
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_WORKFLOW_COMMANDS", "1")
        .env("EMBER_EVENT_MAX_ATTEMPTS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut running = Running { daemon, pid: None };
    let before = Instant::now();
    loop {
        let event = super::last(&db);
        if event.status == "dead" {
            assert_eq!(event.kind, "node.ready");
            assert_eq!(event.attempts, 1);
            assert!(!root.join("ran").exists());
            break;
        }
        assert!(running.daemon.try_wait().unwrap().is_none());
        assert!(before.elapsed() < Duration::from_secs(12), "{event:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
}
