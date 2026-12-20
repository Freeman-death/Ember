//! T01 slice 4 acceptance tests — real subprocesses only.
//!
//! Each test spawns either the shipped `ember daemon` CLI
//! (`CARGO_BIN_EXE_ember`) or the auxiliary `t01_daemon_child` binary
//! that runs the same `ember::daemon::Daemon` with a test handler, sends
//! real signals (SIGTERM/SIGKILL), and inspects the on-disk database and
//! JSON log afterwards. Nothing is mocked: the flock, the two runtimes,
//! the dispatcher tick, lease reclaim and log rotation are the shipping
//! code.
//!
//! Proving tests (issue #23 acceptance):
//! * `second_daemon_refused_by_flock`
//! * `sigkill_claim_is_reclaimed_and_effect_runs_once`
//! * `sigterm_drains_inflight_within_30s`
//! * `sigterm_timeout_leaves_claim_recoverable`
//! * `startup_reclaim_runs_before_new_claim`
//! * `logs_rotate_without_secret_payloads`

#[path = "t01_daemon/drain.rs"]
mod drain;

use ember::approver::{Approver, PolicyApprover};
use ember::config::{AppConfig, BudgetConfig};
use ember::daemon::{Daemon, DaemonConfig};
use ember::dispatcher::{
    DaemonCtx, DispatcherConfig, EventHandler, HandlerOutcome, HandlerRegistry,
};
use ember::store::{
    now_unix, Db, EnqueueResult, EventRecord, NewEvent, EVENT_STATUS_CLAIMED, EVENT_STATUS_DONE,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- helpers

fn ember_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ember"))
}

/// The daemon-under-test subprocess is *this* freshly built test binary
/// re-entered through the `daemon_child_process` entry point (see the
/// bottom of the file). Using `current_exe` means `cargo test --test
/// t01_daemon` is always self-sufficient — no auxiliary cargo target to
/// go stale — while the child still runs the shipping
/// `ember::daemon::Daemon` in its own OS process.
fn test_exe() -> PathBuf {
    std::env::current_exe().expect("current test exe")
}

fn open_db(dir: &Path) -> Db {
    Db::open(&dir.join("ember.db")).expect("open daemon database")
}

fn enqueue(dir: &Path, kind: &str, payload: &str, dedup: &str) -> i64 {
    let db = open_db(dir);
    let event = NewEvent::new(None, kind, payload, dedup, now_unix());
    match db.enqueue_event(&event).expect("enqueue event") {
        EnqueueResult::Inserted(id) => id,
        EnqueueResult::Duplicate => panic!("duplicate dedup key {dedup}"),
    }
}

fn wait_until<F: FnMut() -> bool>(what: &str, timeout: Duration, mut probe: F) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if probe() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out after {timeout:?} waiting for {what}");
}

fn wait_until_with_db<F: FnMut(&Db) -> bool>(
    dir: &Path,
    what: &str,
    timeout: Duration,
    mut probe: F,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        {
            let db = open_db(dir);
            if probe(&db) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "timed out after {timeout:?} waiting for {what}; log:\n{}",
        read_logs(dir)
    );
}

/// All `daemon.log*` files concatenated (rotated ones included).
fn read_logs(dir: &Path) -> String {
    let log_dir = dir.join("logs");
    let mut out = String::new();
    let Ok(entries) = std::fs::read_dir(&log_dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        out.push_str(&text);
    }
    out
}

fn wait_for_log(dir: &Path, needle: &str, timeout: Duration) {
    wait_until(&format!("log line containing {needle:?}"), timeout, || {
        read_logs(dir).contains(needle)
    });
}

/// Command that re-enters this test binary as the daemon subprocess.
fn child_command(dir: &Path, mode: &str, lease_secs: &str) -> Command {
    let mut cmd = Command::new(test_exe());
    cmd.arg("--exact")
        .arg("daemon_child_process")
        .arg("--ignored")
        .arg("--nocapture")
        .env("T01_DAEMON_CHILD", "1")
        .env("T01_DAEMON_CHILD_MODE", mode)
        .env("T01_DAEMON_CHILD_DATA_DIR", dir)
        .env("T01_DAEMON_CHILD_SLEEP_MS", "800")
        .env("EMBER_DATA_DIR", dir)
        .env("EMBER_DB", dir.join("ember.db"))
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_EVENT_LEASE_SECS", lease_secs)
        .env("EMBER_DISPATCH_CONCURRENCY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn spawn(cmd: &mut Command) -> Child {
    cmd.spawn().expect("spawn daemon subprocess")
}

fn send_sigterm(child: &Child) {
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .expect("run kill -TERM");
    assert!(status.success(), "kill -TERM failed: {status:?}");
}

fn wait_exit(child: Child, timeout: Duration) -> std::process::Output {
    let deadline = Instant::now() + timeout;
    let mut child = child;
    loop {
        if let Some(_status) = child.try_wait().expect("try_wait") {
            let output = child.wait_with_output().expect("collect output");
            return output;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("daemon subprocess did not exit within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn short_data_dir(name: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("t01-{name}-"))
        .tempdir()
        .expect("data dir")
}

/// Claim the event inside the test process so it is `claimed` with a
/// lease in the past, simulating a daemon that died before finishing.
fn claim_with_expired_lease(dir: &Path, id: i64) {
    let db = open_db(dir);
    let claimed = db.claim_batch(8, now_unix(), 5).expect("pre-claim");
    assert!(
        claimed.iter().any(|ev| ev.id == id),
        "the seed event must be the claimed one"
    );
    let now = now_unix();
    let conn = rusqlite::Connection::open(dir.join("ember.db")).expect("raw open");
    conn.execute(
        "UPDATE events SET lease_until = ?1 WHERE id = ?2",
        rusqlite::params![now - 1, id],
    )
    .expect("expire the lease");
}

// ------------------------------------------------------------------ tests

/// Card acceptance: "Two `ember daemon` instances → second exits with a
/// clear error". Uses the shipped CLI, not the test harness.
#[test]
fn second_daemon_refused_by_flock() {
    let dir = short_data_dir("flock");
    let mut first_cmd = Command::new(ember_bin());
    first_cmd
        .arg("daemon")
        .arg("--foreground")
        .env("EMBER_DATA_DIR", dir.path())
        .env("EMBER_DB", dir.path().join("ember.db"))
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_DAEMON_DRAIN_SECS", "5")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let first = spawn(&mut first_cmd);
    wait_for_log(dir.path(), "daemon.start", Duration::from_secs(60));
    let pid_in_state = open_db(dir.path())
        .get_daemon_state("instance_pid")
        .expect("read instance_pid")
        .expect("instance_pid is set");
    assert_eq!(pid_in_state, first.id().to_string());
    assert!(dir.path().join("ember.lock").exists());

    // Second instance: same data dir, must fail fast with a clear error.
    let second = Command::new(ember_bin())
        .arg("daemon")
        .env("EMBER_DATA_DIR", dir.path())
        .env("EMBER_DB", dir.path().join("ember.db"))
        .env("EMBER_FAKE_MODEL", "1")
        .stdin(Stdio::null())
        .output()
        .expect("second daemon");
    assert!(
        !second.status.success(),
        "second daemon must exit non-zero, stdout={}",
        String::from_utf8_lossy(&second.stdout)
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("already running"),
        "clear error expected, got: {stderr}"
    );
    assert!(
        stderr.contains(&first.id().to_string()),
        "error should name the holding pid, got: {stderr}"
    );

    // The first daemon is untouched and still draining normally.
    send_sigterm(&first);
    let output = wait_exit(first, Duration::from_secs(30));
    assert!(output.status.success(), "SIGTERM exit: {:?}", output.status);
    assert!(read_logs(dir.path()).contains("\"event\":\"daemon.exit\""));
}

/// QA regression (C2 review t_1a3fb302): argument validation must fail
/// fast *before* any side effect — an unknown argument or `--help` must
/// not take the instance lock, open/create the database, or start the
/// log. A lock taken here would wrongly refuse (or, if never released,
/// block) a subsequent real daemon start.
#[test]
fn daemon_bad_args_take_no_lock_or_open_db() {
    let dir = short_data_dir("badargs");
    let run = |args: &[&str]| {
        Command::new(ember_bin())
            .arg("daemon")
            .args(args)
            .env("EMBER_DATA_DIR", dir.path())
            .env("EMBER_DB", dir.path().join("ember.db"))
            .env("EMBER_FAKE_MODEL", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run ember daemon with bad args")
    };
    let bad = run(&["--bogus"]);
    assert_eq!(
        bad.status.code(),
        Some(2),
        "unknown argument must exit 2, stderr={}",
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("unknown argument"),
        "clear error expected, got: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0), "--help must exit 0");
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("Usage: ember daemon"),
        "usage expected, got: {}",
        String::from_utf8_lossy(&help.stdout)
    );
    assert!(
        !dir.path().join("ember.lock").exists(),
        "bad args/help must not take the instance lock"
    );
    assert!(
        !dir.path().join("ember.db").exists(),
        "bad args/help must not create/open the database"
    );
    assert!(
        !dir.path().join("logs").join("daemon.log").exists(),
        "bad args/help must not start the daemon log"
    );
}

/// Card acceptance: "Kill -9 while an event is claimed → on restart the
/// lease expires, the event is reprocessed once, handler idempotence
/// prevents double effect."
#[test]
fn sigkill_claim_is_reclaimed_and_effect_runs_once() {
    let dir = short_data_dir("sigkill");
    enqueue(dir.path(), "test.slice4", r#"{"step":"kill9"}"#, "kill9");
    // Short lease so the crashed claim expires quickly.
    let mut cmd = child_command(dir.path(), "effect-then-hang", "1");
    let mut child = spawn(&mut cmd);
    // Effect applied and the handler is now hanging with the claim held.
    wait_until_with_db(
        dir.path(),
        "effect applied before the kill",
        Duration::from_secs(60),
        |db| {
            db.get_daemon_state("effect.runs:kill9")
                .expect("read effect counter")
                .as_deref()
                == Some("1")
        },
    );
    child.kill().expect("SIGKILL");
    let status = child.wait().expect("reap killed child");
    assert!(!status.success(), "SIGKILL must not look like a clean exit");

    // The claim survives the crash: still `claimed`, lease in the future.
    let db = open_db(dir.path());
    let row = db
        .get_event(1)
        .expect("read event")
        .expect("event row exists");
    assert_eq!(
        row.status, EVENT_STATUS_CLAIMED,
        "crashed claim stays claimed"
    );

    // Restart after the lease expires: reclaimed, reprocessed once, and
    // the idempotent handler does not repeat the effect.
    std::thread::sleep(Duration::from_millis(1500));
    let mut cmd = child_command(dir.path(), "effect", "1");
    let restarted = spawn(&mut cmd);
    wait_until_with_db(
        dir.path(),
        "event completed after restart",
        Duration::from_secs(60),
        |db| {
            db.get_event(1)
                .expect("read event")
                .map(|ev| ev.status == EVENT_STATUS_DONE)
                .unwrap_or(false)
        },
    );
    send_sigterm(&restarted);
    let output = wait_exit(restarted, Duration::from_secs(30));
    assert!(output.status.success(), "restart exit: {:?}", output.status);

    let db = open_db(dir.path());
    assert_eq!(
        db.get_daemon_state("effect.runs:kill9")
            .expect("effect counter")
            .as_deref(),
        Some("1"),
        "the effect ran exactly once across the crash"
    );
    assert_eq!(
        db.get_daemon_state("handler.runs:kill9")
            .expect("handler counter")
            .as_deref(),
        Some("2"),
        "the handler really was delivered twice (at-least-once)"
    );
    let logs = read_logs(dir.path());
    assert!(
        logs.contains("\"event\":\"startup.reclaim\"") && logs.contains("\"reclaimed\":1"),
        "restart must log the startup reclaim, log:\n{logs}"
    );
}

/// Card acceptance: "SIGTERM drains in-flight work (<=30 s) and exits
/// cleanly."
#[test]
fn sigterm_drains_inflight_within_30s() {
    let dir = short_data_dir("drain");
    enqueue(dir.path(), "test.slice4", r#"{"step":"drain"}"#, "drain");
    let mut cmd = child_command(dir.path(), "slow", "30");
    // Handler sleeps 800 ms; a 30 s drain budget must be more than enough.
    cmd.env("EMBER_DAEMON_DRAIN_SECS", "30");
    let child = spawn(&mut cmd);
    wait_until_with_db(
        dir.path(),
        "handler started",
        Duration::from_secs(60),
        |db| {
            db.get_daemon_state("handler.start:drain")
                .expect("state read")
                .is_some()
        },
    );
    let signalled_at = Instant::now();
    send_sigterm(&child);
    let output = wait_exit(child, Duration::from_secs(30));
    let elapsed = signalled_at.elapsed();
    assert!(output.status.success(), "drain exit: {:?}", output.status);
    assert!(
        elapsed <= Duration::from_secs(30),
        "drain must finish inside 30 s, took {elapsed:?}"
    );
    let db = open_db(dir.path());
    assert_eq!(
        db.get_event(1).expect("event").map(|ev| ev.status),
        Some(EVENT_STATUS_DONE.to_string()),
        "in-flight event must be completed by the drain"
    );
    let logs = read_logs(dir.path());
    assert!(
        logs.contains("\"event\":\"daemon.drain.done\""),
        "drain.done must be logged, log:\n{logs}"
    );
    assert!(
        !logs.contains("\"event\":\"daemon.drain.timeout\""),
        "no timeout on a fast handler, log:\n{logs}"
    );
}

/// Card acceptance: abandoned in-flight work keeps its claim and is
/// recoverable by the next daemon.
#[test]
fn sigterm_timeout_leaves_claim_recoverable() {
    let dir = short_data_dir("timeout");
    enqueue(
        dir.path(),
        "test.slice4",
        r#"{"step":"timeout"}"#,
        "timeout",
    );
    let mut cmd = child_command(dir.path(), "hang", "1");
    cmd.env("EMBER_DAEMON_DRAIN_SECS", "1");
    let child = spawn(&mut cmd);
    wait_until_with_db(
        dir.path(),
        "handler started",
        Duration::from_secs(60),
        |db| {
            db.get_daemon_state("handler.start:timeout")
                .expect("state read")
                .is_some()
        },
    );
    let signalled_at = Instant::now();
    send_sigterm(&child);
    let output = wait_exit(child, Duration::from_secs(20));
    let elapsed = signalled_at.elapsed();
    assert_eq!(
        output.status.code(),
        Some(10),
        "drain timeout is reported distinctly: {:?}",
        output.status
    );
    assert!(
        elapsed <= Duration::from_secs(15),
        "a 1 s budget must not wait much longer, took {elapsed:?}"
    );
    let db = open_db(dir.path());
    let row = db.get_event(1).expect("event").expect("row");
    assert_eq!(
        row.status, EVENT_STATUS_CLAIMED,
        "abandoned work stays claimed (not marked done, not retried)"
    );
    assert_eq!(row.attempts, 0, "abandoning a claim is not a failure");
    assert!(
        row.lease_until.unwrap_or(0) > now_unix() - 5,
        "the claim keeps a lease the next daemon can expire"
    );
    assert!(
        read_logs(dir.path()).contains("\"event\":\"daemon.drain.timeout\""),
        "the timeout must be logged"
    );

    // The next daemon recovers it after the lease expires.
    std::thread::sleep(Duration::from_millis(1500));
    let mut cmd = child_command(dir.path(), "effect", "1");
    let restarted = spawn(&mut cmd);
    wait_until_with_db(
        dir.path(),
        "recovered event done",
        Duration::from_secs(60),
        |db| {
            db.get_event(1)
                .expect("event")
                .map(|ev| ev.status == EVENT_STATUS_DONE)
                .unwrap_or(false)
        },
    );
    send_sigterm(&restarted);
    let output = wait_exit(restarted, Duration::from_secs(30));
    assert!(
        output.status.success(),
        "recovery exit: {:?}",
        output.status
    );
}

/// The startup reclaim runs before the first claim: an expired claim
/// left by a dead daemon is redone in the same startup window.
#[test]
fn startup_reclaim_runs_before_new_claim() {
    let dir = short_data_dir("reclaim");
    let stale = enqueue(dir.path(), "test.slice4", r#"{"step":"stale"}"#, "stale");
    claim_with_expired_lease(dir.path(), stale);
    // Only after the stale claim exists: a fresh due event for the first
    // normal claim of the restarted daemon.
    let fresh = enqueue(dir.path(), "test.slice4", r#"{"step":"fresh"}"#, "fresh");
    let db = open_db(dir.path());
    assert_eq!(
        db.get_event(stale).expect("stale").map(|e| e.status),
        Some(EVENT_STATUS_CLAIMED.to_string())
    );

    let mut cmd = child_command(dir.path(), "effect", "30");
    let child = spawn(&mut cmd);
    wait_until_with_db(
        dir.path(),
        "both events completed",
        Duration::from_secs(60),
        |db| {
            let stale_done = db
                .get_event(stale)
                .expect("stale")
                .map(|e| e.status == EVENT_STATUS_DONE)
                .unwrap_or(false);
            let fresh_done = db
                .get_event(fresh)
                .expect("fresh")
                .map(|e| e.status == EVENT_STATUS_DONE)
                .unwrap_or(false);
            stale_done && fresh_done
        },
    );
    send_sigterm(&child);
    let output = wait_exit(child, Duration::from_secs(30));
    assert!(output.status.success(), "exit: {:?}", output.status);

    // Ordering evidence: the reclaim record precedes the first tick.
    let logs = read_logs(dir.path());
    let reclaim_at = logs
        .find("\"event\":\"startup.reclaim\"")
        .unwrap_or_else(|| panic!("no startup.reclaim in log:\n{logs}"));
    let first_tick_at = logs
        .find("\"event\":\"dispatch.tick\"")
        .unwrap_or_else(|| panic!("no dispatch.tick in log:\n{logs}"));
    assert!(
        reclaim_at < first_tick_at,
        "startup reclaim must be logged before any claim tick"
    );
    assert!(
        logs.contains("\"reclaimed\":1"),
        "one lease reclaimed:\n{logs}"
    );
}

/// Card requirement: JSON-line logs rotate, and never contain event
/// payloads, prompts or credentials.
#[test]
fn logs_rotate_without_secret_payloads() {
    let dir = short_data_dir("logs");
    let secret = "sk-live-DO-NOT-LOG-0123456789";
    let prompt = "PROMPT-SENTINEL do not persist me to logs";
    for i in 0..12 {
        enqueue(
            dir.path(),
            "test.slice4",
            &format!(r#"{{"api_key":"{secret}","prompt":"{prompt}","n":{i}}}"#),
            &format!("log-{i}"),
        );
    }
    let mut cmd = child_command(dir.path(), "effect", "30");
    cmd.env("EMBER_DAEMON_LOG_MAX_BYTES", "600")
        .env("EMBER_DAEMON_LOG_BACKUPS", "2");
    let child = spawn(&mut cmd);
    // Wait until every event is done and enough ticks were logged.
    wait_until_with_db(
        dir.path(),
        "all events completed",
        Duration::from_secs(60),
        |db| {
            (1..=12).all(|id| db.get_event(id).expect("event").is_some())
                && (1..=12).all(|id| {
                    db.get_event(id)
                        .expect("event")
                        .map(|e| e.status == EVENT_STATUS_DONE)
                        .unwrap_or(false)
                })
        },
    );
    send_sigterm(&child);
    let output = wait_exit(child, Duration::from_secs(30));
    assert!(output.status.success(), "exit: {:?}", output.status);

    let log_dir = dir.path().join("logs");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&log_dir)
        .expect("log dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    files.sort();
    assert!(
        files.len() >= 2,
        "a 600-byte cap with 2 backups must rotate, got {files:?}"
    );
    assert!(files.len() <= 3, "current + 2 backups only, got {files:?}");
    for path in &files {
        let text = std::fs::read_to_string(path).expect("read log");
        assert!(
            !text.contains(secret),
            "{} leaked the credential",
            path.display()
        );
        assert!(
            !text.contains(prompt),
            "{} leaked the prompt body",
            path.display()
        );
        for line in text.lines() {
            let value: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("non-JSON log line {line:?}: {e}"));
            assert!(value.get("ts").is_some() && value.get("event").is_some());
            assert!(value.get("level").is_some());
        }
    }
}

// ---------------------------------------------------- daemon subprocess

/// Running modes for the re-entered child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildMode {
    /// Sleep `T01_DAEMON_CHILD_SLEEP_MS`, then `Done` (drain test).
    Slow,
    /// Idempotent effect, then `Done`.
    Effect,
    /// Apply the effect, then hang (SIGKILL test).
    EffectThenHang,
    /// Hang before any effect (drain-timeout test).
    Hang,
}

/// Handler used only by the acceptance tests. It records its own progress
/// in `daemon_state` (`handler.runs:<key>`, `effect:<key>`,
/// `effect.runs:<key>`) so the parent test can observe delivery and
/// idempotence through the database, and it is idempotent per T01 D3
/// (check "already done" before acting).
struct TestHandler {
    mode: ChildMode,
    sleep: Duration,
}

#[async_trait::async_trait]
impl EventHandler for TestHandler {
    fn kinds(&self) -> &[&'static str] {
        &["test.slice4"]
    }

    async fn handle(
        &self,
        ev: &EventRecord,
        ctx: &DaemonCtx,
    ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>> {
        ctx.db
            .set_daemon_state(&format!("handler.start:{}", ev.dedup_key), "1")?;
        bump(&ctx.db, &format!("handler.runs:{}", ev.dedup_key))?;
        let effect_key = format!("effect:{}", ev.dedup_key);
        match self.mode {
            ChildMode::Slow => {
                drain::wait_if_gated().await;
                tokio::time::sleep(self.sleep).await;
                Ok(HandlerOutcome::Done)
            }
            ChildMode::Effect => {
                apply_effect(ctx, &effect_key, &ev.dedup_key)?;
                Ok(HandlerOutcome::Done)
            }
            ChildMode::EffectThenHang => {
                apply_effect(ctx, &effect_key, &ev.dedup_key)?;
                hang().await;
                Ok(HandlerOutcome::Done)
            }
            ChildMode::Hang => {
                hang().await;
                Ok(HandlerOutcome::Done)
            }
        }
    }
}

fn apply_effect(
    ctx: &DaemonCtx,
    key: &str,
    dedup_key: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if ctx.db.get_daemon_state(key)?.is_none() {
        ctx.db.set_daemon_state(key, "1")?;
        bump(&ctx.db, &format!("effect.runs:{dedup_key}"))?;
    }
    Ok(())
}

fn bump(db: &Db, key: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let current: u64 = db
        .get_daemon_state(key)?
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    db.set_daemon_state(key, &(current + 1).to_string())?;
    Ok(())
}

async fn hang() {
    tokio::time::sleep(Duration::from_secs(3600)).await;
}

fn child_app_config(data_dir: PathBuf) -> AppConfig {
    AppConfig {
        db_path: data_dir.join("ember.db"),
        workspace: data_dir.join("workspace"),
        user_skills_dir: data_dir.join("skills"),
        data_dir,
        fake_model: true,
        permission_mode: "deny".to_string(),
        settings: Arc::new(std::sync::Mutex::new(Default::default())),
        budget: BudgetConfig::default(),
    }
}

fn run_child_daemon(data_dir: PathBuf, mode: ChildMode, sleep: Duration) -> i32 {
    let app = child_app_config(data_dir);
    let dispatcher = DispatcherConfig {
        poll_interval: Duration::from_millis(25),
        ..DispatcherConfig::from_env()
    };
    let config = DaemonConfig::from_env(app.data_dir.clone(), dispatcher);
    let approver: Arc<dyn Approver> = Arc::new(PolicyApprover {
        mode: "deny".to_string(),
        audit_path: Some(app.data_dir.join("approvals.log")),
    });
    let mut registry = HandlerRegistry::new();
    let handler: Arc<dyn EventHandler> = Arc::new(TestHandler { mode, sleep });
    registry.register(&handler);
    let daemon = match Daemon::open(config, app, registry, approver) {
        Ok(daemon) => daemon,
        Err(e) => {
            eprintln!("daemon child: {e}");
            return 1;
        }
    };
    match daemon.run() {
        Ok(exit) => {
            if exit.as_str() == "drain_timeout" {
                10
            } else {
                0
            }
        }
        Err(e) => {
            eprintln!("daemon child: {e}");
            1
        }
    }
}

/// Subprocess entry point for the acceptance tests above. Inert (and
/// therefore ignored by a normal `cargo test` run) unless the parent set
/// `T01_DAEMON_CHILD=1`; when spawned it runs the shipping daemon in its
/// own process and exits 0 (clean drain) or 10 (drain timeout).
#[test]
#[ignore = "subprocess entry point for the acceptance tests above"]
fn daemon_child_process() {
    if std::env::var("T01_DAEMON_CHILD").is_err() {
        return;
    }
    let dir = std::env::var("T01_DAEMON_CHILD_DATA_DIR").expect("child data dir");
    let mode = match std::env::var("T01_DAEMON_CHILD_MODE").as_deref() {
        Ok("slow") => ChildMode::Slow,
        Ok("effect") => ChildMode::Effect,
        Ok("effect-then-hang") => ChildMode::EffectThenHang,
        Ok("hang") => ChildMode::Hang,
        other => panic!("bad child mode {other:?}"),
    };
    let sleep_ms = std::env::var("T01_DAEMON_CHILD_SLEEP_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(800);
    let code = run_child_daemon(PathBuf::from(dir), mode, Duration::from_millis(sleep_ms));
    std::process::exit(code);
}
