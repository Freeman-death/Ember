//! One-shot turns must not wait for an event that a failed commit suppresses.
use rusqlite::Connection;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn launch(dir: &TempDir) -> Child {
    launch_prompt(dir, "deny", "hello")
}

fn launch_prompt(dir: &TempDir, permission: &str, prompt: &str) -> Child {
    launch_fake(dir, permission, &["--once", prompt])
}

fn resume(dir: &TempDir) -> Child {
    launch_fake(dir, "deny", &["--resume"])
}

fn launch_fake(dir: &TempDir, permission: &str, args: &[&str]) -> Child {
    ember(dir)
        .args(["--fake", "--permission-mode", permission])
        .args(args)
        .spawn()
        .unwrap()
}

fn ember(dir: &TempDir) -> Command {
    let root = dir.path();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ember"));
    cmd.stdin(Stdio::null())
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
        .stderr(Stdio::piped());
    cmd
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

fn await_job(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "job barrier timed out"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn running_job() -> (TempDir, Connection, std::path::PathBuf) {
    let (dir, db) = setup();
    let mut parent = launch_prompt(&dir, "allow", "please run a delayed job now");
    await_job(|| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE status='running' AND executions=1 AND worker_pid IS NOT NULL)",
            [], |r| r.get(0),
        ).unwrap()
    });
    // Pin the ledger before cancelling the agent. Only the detached worker survives.
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    parent.kill().unwrap();
    assert!(!parent.wait().unwrap().success());
    let id: String = db
        .query_row(
            "SELECT tool_call_id FROM jobs WHERE status='running' AND delivered_at IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    verify(&db, 4);
    let log = dir
        .path()
        .join("data/jobs")
        .join(format!("{}.log", id.replace('/', "_")));
    (dir, db, log)
}

fn check_delivery(dir: &TempDir, db: &Connection, log: &std::path::Path, output: Output) {
    assert!(output.status.success(), "{output:?}");
    let receipt = std::fs::read_to_string(log).unwrap();
    assert_eq!(receipt.lines().count(), 1);
    assert!(receipt.starts_with("delayed job 'proof' completed"));
    let reply = format!("Scripted continuation after tool result: {receipt}");
    assert_eq!(output.stdout, reply.as_bytes());
    for pass in 0..2 {
        if pass == 1 {
            let again = finish(resume(dir), 5);
            assert!(again.status.success());
            assert!(again.stdout.starts_with(b"Nothing to resume:"));
        }
        verify(db, 6);
        let valid: bool = db.query_row(
            "SELECT (SELECT COUNT(*) FROM jobs)=1 AND EXISTS(
                SELECT 1 FROM jobs j JOIN messages t USING(thread_id) JOIN messages a USING(thread_id)
                WHERE j.status='done' AND j.executions=1 AND j.delivered_at IS NOT NULL
                AND j.result_text=?1 AND t.ord=4 AND a.ord=5
                AND json_extract(t.message_json,'$.kind')='tool_result'
                AND json_extract(t.message_json,'$.result.id')=j.tool_call_id
                AND json_extract(t.message_json,'$.result.content[0].text')=?1
                AND json_extract(a.message_json,'$.kind')='assistant'
                AND json_extract(a.message_json,'$.content.text')=?2)",
            [receipt.trim_end(), reply.trim_end()], |r| r.get(0),
        ).unwrap();
        assert!(valid);
        assert_eq!(std::fs::read_to_string(log).unwrap(), receipt);
    }
}

#[test]
fn running_job_resumes_once_after_early_unlock() {
    let (dir, db, log) = running_job();
    let mut child = resume(&dir);
    // The worker prints its receipt just before complete_job needs the writer.
    await_job(|| std::fs::read_to_string(&log).unwrap().ends_with('\n'));
    assert!(child.try_wait().unwrap().is_none());
    db.execute_batch("ROLLBACK").unwrap();
    check_delivery(&dir, &db, &log, finish(child, 5));
}

#[test]
fn done_job_resume_is_bounded_and_retry_delivers_once() {
    busy_delivery(resume);
}

#[test]
fn done_job_blocks_new_prompt_on_resume_failure() {
    let (dir, db) = busy_delivery(|dir| launch_prompt(dir, "deny", "private-canary"));
    let retry = finish(launch_prompt(&dir, "deny", "private-canary"), 5);
    assert!(retry.status.success());
    assert_eq!(retry.stdout, b"Scripted reply to: private-canary\n");
    verify(&db, 8);
    let prompts: i64 = db.query_row(
        "SELECT COUNT(*) FROM messages WHERE json_extract(message_json,'$.content.text')='private-canary'",
        [], |r| r.get(0),
    ).unwrap();
    assert_eq!(prompts, 1);
}

fn busy_delivery(start: impl FnOnce(&TempDir) -> Child) -> (TempDir, Connection) {
    let (dir, db, log) = running_job();
    db.execute_batch("ROLLBACK").unwrap();
    await_job(|| {
        db.query_row("SELECT status='done' FROM jobs", [], |r| r.get(0))
            .unwrap()
    });
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let output = finish(start(&dir), 20);
    assert!(output.stdout.is_empty());
    failure(
        output,
        "resume failed: sqlite store: database operation failed (database busy)",
    );
    db.execute_batch("ROLLBACK").unwrap();
    verify(&db, 4);
    let pending: bool = db
        .query_row(
            "SELECT status='done' AND executions=1 AND delivered_at IS NULL FROM jobs",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(pending);
    check_delivery(&dir, &db, &log, finish(resume(&dir), 5));
    (dir, db)
}

#[test]
fn healthy_worker_finishes_while_resume_waits() {
    let (dir, db, log) = running_job();
    db.execute_batch("ROLLBACK").unwrap();
    check_delivery(&dir, &db, &log, finish(resume(&dir), 5));
}

#[cfg(unix)]
fn uncertain_job(dir: &TempDir, db: &Connection, status: &str, executions: i64) {
    for attempt in 0..3 {
        let output = match attempt {
            0 => {
                let output = finish(resume(dir), 20);
                db.execute_batch("ROLLBACK").unwrap();
                output
            }
            1 => finish(resume(dir), 5),
            _ => finish(launch_prompt(dir, "deny", "private-canary"), 5),
        };
        assert!(output.stdout.is_empty());
        failure(output, "resume failed: pending job outcome uncertain");
        verify(db, 4);
        let unchanged: bool = db
            .query_row(
                "SELECT COUNT(*)=1 AND status=?1 AND executions=?2 AND result_text IS NULL
                 AND error_text IS NULL AND delivered_at IS NULL FROM jobs",
                rusqlite::params![status, executions],
                |r| r.get(0),
            )
            .unwrap();
        assert!(unchanged);
    }
}

#[cfg(unix)]
#[test]
fn worker_result_blocked_by_writer_is_not_replayed() {
    let (dir, db, log) = dispatched_job();
    let (thread, call): (String, String) = db
        .query_row("SELECT thread_id, tool_call_id FROM jobs", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    db.execute_batch("ROLLBACK").unwrap();
    // Own the real worker so its exit is observable even without a reaping PID 1.
    let file = std::fs::File::create(&log).unwrap();
    let worker = ember(&dir)
        .args([
            "__job-worker",
            "--db",
            "data/ember.db",
            "--thread-id",
            &thread,
            "--job-id",
            &call,
            "--seconds",
            "2",
            "--label",
            "proof",
        ])
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .spawn()
        .unwrap();
    let pid = worker.id();
    std::thread::scope(|scope| {
        let reaper = scope.spawn(move || finish(worker, 20));
        await_job(|| {
            db.query_row(
            "SELECT status='running' AND executions=1 AND worker_pid=?1 AND delivered_at IS NULL FROM jobs",
            [pid], |r| r.get(0),
        ).unwrap()
        });
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        verify(&db, 4);
        uncertain_job(&dir, &db, "running", 1);
        assert_eq!(reaper.join().unwrap().status.code(), Some(1));
    });
    let receipt = std::fs::read_to_string(log).unwrap();
    assert_eq!(receipt.matches("delayed job 'proof' completed").count(), 1);
    assert_eq!(receipt.matches("cannot write result").count(), 1);
    assert!(receipt.contains("database busy"));
}

#[cfg(unix)]
fn dispatched_job() -> (TempDir, Connection, std::path::PathBuf) {
    let (dir, db) = setup();
    // Opening the append-only worker log blocks between durable intent and spawn.
    let jobs = dir.path().join("data/jobs");
    std::fs::create_dir_all(&jobs).unwrap();
    let log = jobs.join("scripted-call-1.log");
    assert!(Command::new("mkfifo")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg(&log)
        .status()
        .unwrap()
        .success());
    let mut parent = launch_prompt(&dir, "allow", "please run a delayed job now");
    await_job(|| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE status='dispatched' AND worker_pid IS NULL)",
            [],
            |r| r.get(0),
        )
        .unwrap()
    });
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    parent.kill().unwrap();
    assert!(!parent.wait().unwrap().success());
    std::fs::remove_file(&log).unwrap();
    (dir, db, log)
}

#[cfg(unix)]
#[test]
fn cancelled_before_spawn_is_not_replayed() {
    let (dir, db, log) = dispatched_job();
    uncertain_job(&dir, &db, "dispatched", 0);
    assert!(!log.exists());
}
