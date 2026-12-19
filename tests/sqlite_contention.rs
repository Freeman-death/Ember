//! One-shot turns must not wait for an event that a failed commit suppresses.
use rusqlite::Connection;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn launch(dir: &TempDir) -> Child {
    launch_prompt(dir, "deny", "hello")
}

fn launch_prompt(dir: &TempDir, permission: &str, prompt: &str) -> Child {
    let root = dir.path();
    Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(["--fake", "--permission-mode", permission, "--once", prompt])
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", root)
        .env("EMBER_WORKSPACE", root)
        .env("EMBER_DATA_DIR", root.join("data"))
        .env("EMBER_DB", root.join("data/ember.db"))
        .env("EMBER_USER_SKILLS_DIR", root.join("skills"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn finish(mut child: Child, seconds: u64) -> Output {
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(seconds) {
            child.kill().unwrap();
            panic!("turn hung: {:?}", child.wait_with_output().unwrap());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

fn setup() -> (TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    assert!(finish(launch(&dir), 5).status.success());
    let db = Connection::open(dir.path().join("data/ember.db")).unwrap();
    verify(&db, 2);
    (dir, db)
}

fn verify(db: &Connection, expected: i64) {
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, expected);
    let integrity: String = db
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

fn failure(output: Output, kind: &str) {
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(kind), "{stderr}");
    assert!(!stderr.contains("private-canary"));
    assert!(!stderr.contains("[turn]"));
}

#[test]
fn failed_history_commit_exits_and_retry_is_durable() {
    let (dir, db) = setup();
    db.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON messages WHEN NEW.ord = 3 BEGIN SELECT RAISE(ABORT,'private-canary'); END").unwrap();
    failure(finish(launch(&dir), 5), "constraint violation");
    verify(&db, 2);
    db.execute_batch("DROP TRIGGER fail").unwrap();
    assert!(finish(launch(&dir), 5).status.success());
    verify(&db, 4);
}

#[test]
fn sustained_writer_is_bounded_and_retry_is_durable() {
    let (dir, db) = setup();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    failure(finish(launch(&dir), 20), "database busy");
    db.execute_batch("ROLLBACK").unwrap();
    verify(&db, 2);
    assert!(finish(launch(&dir), 5).status.success());
    verify(&db, 4);
}

#[test]
fn cancellation_and_early_release_preserve_history() {
    let (dir, db) = setup();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut cancelled = launch(&dir);
    std::thread::sleep(Duration::from_millis(300));
    cancelled.kill().unwrap();
    assert!(!cancelled.wait().unwrap().success());
    verify(&db, 2);
    let mut pending = launch(&dir);
    std::thread::sleep(Duration::from_millis(300));
    assert!(pending.try_wait().unwrap().is_none());
    db.execute_batch("ROLLBACK").unwrap();
    assert!(finish(pending, 5).status.success());
    verify(&db, 4);
}

#[test]
fn failed_history_commit_prevents_job_dispatch() {
    let (dir, db) = setup();
    db.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT,'private-canary'); END").unwrap();
    failure(
        finish(
            launch_prompt(&dir, "allow", "please run a delayed job now"),
            5,
        ),
        "constraint violation",
    );
    verify(&db, 2);
    let jobs: i64 = db
        .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(jobs, 0);
}
