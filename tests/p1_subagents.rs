//! P1 isolated-subagent exit tests, in-process through a real `Session`
//! with the deterministic scripted provider (`--fake` wiring).
//!
//! Scripted sequence (docs/P1.md section 6.2): the root prompt
//! `spawn worker ...` makes the scripted root call the builtin
//! `spawn_thread` (fresh context); the scripted child answers its seed
//! with `read`, then `close_thread{report_to_parent}`; the report wakes
//! the parent, which answers with final text. Recorded requests on the
//! provider prove what the child was offered and what its history held.

use ember::agent::Session;
use ember::approver::{Approver, Decision};
use ember::config::{AppConfig, BudgetConfig, Settings};
use ember::provider::RecordedRequest;
use ember::store::Db;
use ember::tools::job::DelayedJobTool;
use ember::tools::local::{EditTool, LocalTools, ShellTool, Workspace, WriteTool};
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_provider_protocol::message::ToolResultContent;
use rap_protocol::ToolCallId;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Approver that records every invocation and always allows. Worker-gate
/// tests assert it is never consulted for worker mutating calls.
#[derive(Default)]
struct CountingApprover {
    calls: Arc<Mutex<Vec<String>>>,
}

impl Approver for CountingApprover {
    fn approve(&self, tool: &str, summary: &str) -> Decision {
        self.calls.lock().unwrap().push(format!("{tool} {summary}"));
        Decision::Allow
    }
}

/// Mirror `main.rs`: current-thread runtime inside a `LocalSet` (the
/// Infinity local system and the budget supervisor use `spawn_local`).
fn run_in_runtime<F: Future>(fut: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, fut)
}

struct Harness {
    workspace: PathBuf,
    db_path: PathBuf,
    approver: Arc<CountingApprover>,
    session: Session,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

async fn start_harness(budget: BudgetConfig, dirs: &tempfile::TempDir) -> Harness {
    let workspace = dirs.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("hello.txt"), "hello from workspace\n").unwrap();
    let data_dir = dirs.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("ember.db");
    let approver = Arc::new(CountingApprover::default());
    let config = AppConfig {
        data_dir,
        db_path: db_path.clone(),
        workspace: workspace.clone(),
        user_skills_dir: dirs.path().join("user-skills"),
        fake_model: true,
        permission_mode: "allow".to_string(),
        settings: Arc::new(Mutex::new(Settings::default())),
        budget,
    };
    let session = Session::start(config, approver.clone(), None, None)
        .await
        .expect("session start");
    let requests = session
        .scripted
        .as_ref()
        .expect("fake session must expose the scripted provider")
        .requests
        .clone();
    Harness {
        workspace,
        db_path,
        approver,
        session,
        requests,
    }
}

/// (thread_id, closed, fresh_context) for every non-root thread row.
fn child_rows(db_path: &PathBuf) -> Vec<(String, i64, i64)> {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT thread_id, closed, fresh_context FROM threads \
             WHERE parent_thread_id IS NOT NULL ORDER BY rowid",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// True when any message row for `thread_id` contains `needle`.
fn thread_history_contains(db_path: &PathBuf, thread_id: &str, needle: &str) -> bool {
    count_messages(db_path, thread_id, needle) > 0
}

/// Number of message rows for `thread_id` containing `needle`.
fn count_messages(db_path: &PathBuf, thread_id: &str, needle: &str) -> i64 {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id=?1 AND message_json LIKE ?2",
            rusqlite::params![thread_id, format!("%{needle}%")],
            |r| r.get(0),
        )
        .unwrap();
    n
}

/// Number of processed-input ids recorded for `thread_id` (delivery-level
/// exactly-once evidence: a synthesized report is processed at most once).
fn processed_count(db_path: &PathBuf, thread_id: &str, dedup_id: &str) -> i64 {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM processed_ids WHERE thread_id=?1 AND message_id=?2",
            rusqlite::params![thread_id, dedup_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    n
}

/// Poll `cond` until it holds or the timeout elapses (report delivery is
/// asynchronous: the parent driver processes the input after `send`).
async fn wait_until<F: FnMut() -> bool>(timeout_secs: u64, mut cond: F) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        if cond() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return cond();
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Budget that never stops a looping scripted child within the test
/// window, so the child is genuinely still open at shutdown time.
fn loop_budget() -> BudgetConfig {
    BudgetConfig {
        child_max_rounds: 1_000_000,
        child_max_total_tokens: 0,
        child_max_tool_calls: 1_000_000,
        child_timeout_secs: 600,
        ..BudgetConfig::default()
    }
}

/// Restart a `Session` on the same data dir/settings/db (T6 helper).
async fn restart_on_same_db(dirs: &tempfile::TempDir, budget: BudgetConfig) -> Session {
    let data_dir = dirs.path().join("data");
    let approver = Arc::new(CountingApprover::default());
    let settings = {
        let text = std::fs::read_to_string(data_dir.join("settings.json")).unwrap();
        serde_json::from_str::<Settings>(&text).unwrap()
    };
    let config = AppConfig {
        data_dir: data_dir.clone(),
        db_path: data_dir.join("ember.db"),
        workspace: dirs.path().join("ws"),
        user_skills_dir: dirs.path().join("user-skills"),
        fake_model: true,
        permission_mode: "allow".to_string(),
        settings: Arc::new(Mutex::new(settings)),
        budget,
    };
    Session::start(config, approver, None, None)
        .await
        .expect("restart session")
}

fn recorded(h: &Harness) -> Vec<RecordedRequest> {
    h.requests.lock().unwrap().clone()
}

/// T1: spawn -> child read -> close report -> parent continuation.
#[test]
fn spawn_worker_reads_and_reports() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;

        let stats = h
            .session
            .send_and_drive("spawn worker read file hello.txt")
            .await
            .expect("spawn turn");
        assert!(
            stats.text.contains("scripted child done"),
            "parent final text should carry the child report, got: {}",
            stats.text
        );

        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "exactly one child thread");
        assert_eq!(children[0].1, 1, "child closed after its report");
        assert_eq!(children[0].2, 1, "child spawned with fresh context");

        let scope = h
            .session
            .db
            .thread_scope(&children[0].0)
            .expect("scope query")
            .expect("scope row exists for child");
        assert_eq!(scope.role, "worker");
        assert_eq!(scope.depth, 1);
        assert!(scope.tool_calls >= 1, "child read counted: {scope:?}");

        let child_reqs: Vec<_> = recorded(&h)
            .into_iter()
            .filter(|r| r.saw_child_seed)
            .collect();
        assert!(!child_reqs.is_empty(), "child rounds were recorded");
        for req in &child_reqs {
            assert!(
                req.tools_offered.iter().any(|t| t == "read"),
                "child must be offered read: {:?}",
                req.tools_offered
            );
            for forbidden in ["write", "edit", "shell", "run_delayed_job", "stop_child"] {
                assert!(
                    !req.tools_offered.iter().any(|t| t == forbidden),
                    "child must NOT be offered {forbidden}: {:?}",
                    req.tools_offered
                );
            }
        }
        assert!(
            h.approver.calls.lock().unwrap().is_empty(),
            "no approval should be needed for a read-only worker turn"
        );

        h.session.shutdown().await;
    });
}

/// T1b (T00b A2 regression): a child that finishes *before* the parent's
/// turn ends must still have its report drained before `send_and_drive`
/// returns. The scripted `SLOW_ACK` hook keeps the parent's ack round
/// open while the child closes, so the child row is already `closed=1`
/// when `drive_until_quiet` first checks for open children. Treating
/// "no open children" as quiescence skipped the drain turn and returned
/// the bare ack text (the flake seen under load).
#[test]
fn spawn_worker_closed_before_parent_turn_end_still_delivers_report() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;

        let stats = h
            .session
            .send_and_drive("SLOW_ACK spawn worker read file hello.txt")
            .await
            .expect("spawn turn");
        assert!(
            stats.text.contains("scripted child done"),
            "parent return text must carry the report even when the child \
             closed before the turn ended, got: {}",
            stats.text
        );

        let conn = rusqlite::Connection::open(&h.db_path).unwrap();
        let msgs: Vec<String> = conn
            .prepare("SELECT message_json FROM messages WHERE thread_id=?1")
            .unwrap()
            .query_map([h.session.thread_id()], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        for m in msgs {
            eprintln!("[A2TEST] msg: {}", &m[..m.len().min(180)]);
        }
        // Observable-state assertion: the child is closed and its report
        // is in the parent's persisted history by the time the call
        // returns (not merely racing the next poll).
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "exactly one child thread");
        assert_eq!(children[0].1, 1, "child closed");
        assert!(
            thread_history_contains(&h.db_path, &h.session.thread_id(), "scripted child done"),
            "parent history carries the child report when send_and_drive returns"
        );

        h.session.shutdown().await;
    });
}

/// T2: a worker told to write never writes — the mutating tool is not
/// offered to it, and even a forced call cannot reach the approver.
/// The pre-existing target must stay byte-identical (P1.md T2).
#[test]
fn worker_write_attempt_never_executes() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;
        let target = h.workspace.join("out.txt");
        std::fs::write(&target, "SENTINEL-ORIGINAL\n").unwrap();

        h.session
            .send_and_drive("spawn worker ATTEMPT_WRITE write file out.txt")
            .await
            .expect("write-attempt turn");

        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"SENTINEL-ORIGINAL\n",
            "worker write must not modify the existing file (byte-identical)"
        );
        assert!(
            h.approver.calls.lock().unwrap().is_empty(),
            "worker mutating call must be gated before the approver: {:?}",
            h.approver.calls.lock().unwrap()
        );
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1, 1, "child still closes out cleanly");

        h.session.shutdown().await;
    });
}

/// T2 (forced-call variants): a scripted worker emitting `edit`,
/// `shell`, or `run_delayed_job` calls it was never offered is refused
/// by the runtime gate — files untouched, no job row, and the approver
/// is never consulted. (Separate sessions: the scripted provider spawns
/// once per root history.)
#[test]
fn worker_forced_edit_never_executes() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;
        let target = h.workspace.join("target.txt");
        std::fs::write(&target, "SENTINEL\n").unwrap();

        h.session
            .send_and_drive("spawn worker ATTEMPT_EDIT edit file target.txt")
            .await
            .expect("forced-edit turn");

        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"SENTINEL\n",
            "worker edit must not modify the target (byte-identical)"
        );
        assert!(
            h.approver.calls.lock().unwrap().is_empty(),
            "worker mutating call must be gated before the approver: {:?}",
            h.approver.calls.lock().unwrap()
        );
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1, 1, "child still closes cleanly");
        // The tool was absent from the worker's registry, so the forced
        // call is refused outright ("tool '<name>' does not exist") and
        // never reaches Ember's runtime gate — let alone the approver.
        // (The gate itself, for a cached full tool list, is unit-proven
        // in `tools::local` worker-gate tests.)
        assert!(
            thread_history_contains(&h.db_path, &children[0].0, "does not exist"),
            "child history carries the unknown-tool refusal"
        );
        assert_eq!(
            h.session
                .db
                .thread_scope(&children[0].0)
                .expect("scope")
                .expect("scope row")
                .tool_calls,
            0,
            "refused mutating attempts do not bump the tool-call counter"
        );

        h.session.shutdown().await;
    });
}

#[test]
fn worker_forced_shell_never_executes() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;

        h.session
            .send_and_drive("spawn worker ATTEMPT_SHELL run a command")
            .await
            .expect("forced-shell turn");

        assert!(
            !h.workspace.join("shell-pwned.txt").exists(),
            "worker shell must not execute"
        );
        assert!(
            h.approver.calls.lock().unwrap().is_empty(),
            "worker mutating call must be gated before the approver: {:?}",
            h.approver.calls.lock().unwrap()
        );
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1, 1, "child still closes cleanly");
        // The tool was absent from the worker's registry, so the forced
        // call is refused outright ("tool '<name>' does not exist") and
        // never reaches Ember's runtime gate — let alone the approver.
        // (The gate itself, for a cached full tool list, is unit-proven
        // in `tools::local` worker-gate tests.)
        assert!(
            thread_history_contains(&h.db_path, &children[0].0, "does not exist"),
            "child history carries the unknown-tool refusal"
        );
        assert_eq!(
            h.session
                .db
                .thread_scope(&children[0].0)
                .expect("scope")
                .expect("scope row")
                .tool_calls,
            0,
            "refused mutating attempts do not bump the tool-call counter"
        );

        h.session.shutdown().await;
    });
}

#[test]
fn worker_forced_delayed_job_never_executes() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;

        h.session
            .send_and_drive("spawn worker ATTEMPT_JOB schedule work")
            .await
            .expect("forced-job turn");

        {
            let conn = rusqlite::Connection::open(&h.db_path).unwrap();
            let jobs: i64 = conn
                .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(jobs, 0, "worker run_delayed_job must not create a job");
        }
        assert!(
            h.approver.calls.lock().unwrap().is_empty(),
            "worker mutating call must be gated before the approver: {:?}",
            h.approver.calls.lock().unwrap()
        );
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1, 1, "child still closes cleanly");
        // The tool was absent from the worker's registry, so the forced
        // call is refused outright ("tool '<name>' does not exist") and
        // never reaches Ember's runtime gate — let alone the approver.
        // (The gate itself, for a cached full tool list, is unit-proven
        // in `tools::local` worker-gate tests.)
        assert!(
            thread_history_contains(&h.db_path, &children[0].0, "does not exist"),
            "child history carries the unknown-tool refusal"
        );
        assert_eq!(
            h.session
                .db
                .thread_scope(&children[0].0)
                .expect("scope")
                .expect("scope row")
                .tool_calls,
            0,
            "refused mutating attempts do not bump the tool-call counter"
        );

        h.session.shutdown().await;
    });
}

/// Tool-call budget: with a zero read budget the gate errors the child's
/// first read, the child reports, and the counter shows the attempt.
#[test]
fn worker_tool_call_budget_gate_errors_reads() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let budget = BudgetConfig {
            child_max_tool_calls: 0,
            ..BudgetConfig::default()
        };
        let mut h = start_harness(budget, &dirs).await;

        h.session
            .send_and_drive("spawn worker read file hello.txt")
            .await
            .expect("budget-gate turn");

        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1);
        let scope = h
            .session
            .db
            .thread_scope(&children[0].0)
            .expect("scope query")
            .expect("scope row");
        assert_eq!(scope.tool_calls, 1, "the denied read is counted once");
        assert!(
            recorded(&h).iter().any(|r| r.saw_worker_scope_error),
            "a later child round must carry the gate error in history"
        );

        h.session.shutdown().await;
    });
}

/// Cancellation via the parent model tool: STOP_AFTER_SPAWN makes the
/// scripted root call `stop_child` on its looping worker.
#[test]
fn stop_child_tool_closes_looping_worker() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;

        h.session
            .send_and_drive("STOP_AFTER_SPAWN spawn worker LOOP_READ read file hello.txt")
            .await
            .expect("stop-child turn");

        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "exactly one child");
        assert_eq!(children[0].1, 1, "stop_child closed the worker");
        let scope = h
            .session
            .db
            .thread_scope(&children[0].0)
            .expect("scope query")
            .expect("scope row");
        let reason = scope.stopped_reason.clone().unwrap_or_default();
        assert!(
            reason.contains("stopped from parent"),
            "stop reason recorded, got: {reason:?}"
        );
        // The parent's own tool result is the stop notification exactly
        // once in root history (the tool path sends no second report).
        let root_id = h.session.thread_id();
        assert!(
            thread_history_contains(
                &h.db_path,
                &root_id,
                &format!("Stopped child thread {}", children[0].0)
            ),
            "parent history carries the stop_child tool result"
        );

        h.session.shutdown().await;
    });
}

/// T5 (CLI variant): `Session::stop_child` (the REPL `/stop` path) on a
/// genuinely running looping worker closes it, delivers the synthesized
/// parent report exactly once (processed-id `stop-<child>` recorded
/// once), and a second stop is a no-op — no duplicate report.
#[test]
fn stop_child_cli_variant_closes_looping_worker_exactly_once() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(loop_budget(), &dirs).await;
        let root_id = h.session.thread_id();

        // Start the looping worker and abandon the drive mid-flight
        // (recv futures are timeout-cancel-safe), leaving the child
        // genuinely running.
        let driven = tokio::time::timeout(
            std::time::Duration::from_millis(600),
            h.session
                .send_and_drive("spawn worker LOOP_READ read file hello.txt"),
        )
        .await;
        assert!(driven.is_err(), "looping turn must still be running");
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "exactly one child spawned");
        assert_eq!(children[0].1, 0, "worker still open before /stop");
        let child_id = children[0].0.clone();

        let stopped = h
            .session
            .stop_child(&child_id, "stopped by user via /stop")
            .await
            .expect("CLI stop_child");
        assert!(stopped, "first CLI stop reports it stopped the child");

        let db_path = h.db_path.clone();
        let delivered = wait_until(5, || {
            processed_count(&db_path, &root_id, &format!("stop-{child_id}")) == 1
        })
        .await;
        assert!(
            delivered,
            "synthesized stop report delivered to parent once"
        );
        assert!(
            thread_history_contains(
                &db_path,
                &root_id,
                &format!("Child thread with ID {child_id} was stopped by Ember")
            ),
            "parent history carries the synthesized stop report"
        );

        // Second stop: already closed, no duplicate report.
        let stopped_again = h
            .session
            .stop_child(&child_id, "stopped by user via /stop")
            .await
            .expect("second CLI stop_child");
        assert!(!stopped_again, "second stop is a no-op");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            processed_count(&h.db_path, &root_id, &format!("stop-{child_id}")),
            1,
            "stop report is processed exactly once"
        );

        let children = child_rows(&h.db_path);
        assert_eq!(children[0].1, 1, "CLI stop closed the worker");
        let scope = h
            .session
            .db
            .thread_scope(&child_id)
            .expect("scope query")
            .expect("scope row");
        let reason = scope.stopped_reason.clone().unwrap_or_default();
        assert!(reason.contains("/stop"), "stop reason recorded: {reason:?}");

        // The root itself has no parent: CLI stop refuses it.
        assert!(
            h.session
                .stop_child(&root_id, "stopped by user via /stop")
                .await
                .is_err(),
            "stopping the root (no parent) must be refused"
        );

        h.session.shutdown().await;
    });
}

/// Budgeted loops: a worker looping reads forever is stopped by the
/// supervisor at the rounds cap and the parent is told why.
#[test]
fn supervisor_stops_looping_worker_at_round_budget() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let budget = BudgetConfig {
            child_max_rounds: 3,
            child_max_total_tokens: 10_000_000,
            child_max_tool_calls: 1000,
            child_timeout_secs: 60,
            ..BudgetConfig::default()
        };
        let mut h = start_harness(budget, &dirs).await;

        let driven = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            h.session
                .send_and_drive("spawn worker LOOP_READ read file hello.txt"),
        )
        .await;
        let stats = driven
            .expect("turn must finish once the supervisor stops the worker")
            .expect("looping-worker turn");

        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "exactly one child");
        assert_eq!(children[0].1, 1, "supervisor closed the over-budget worker");
        let scope = h
            .session
            .db
            .thread_scope(&children[0].0)
            .expect("scope query")
            .expect("scope row");
        let reason = scope.stopped_reason.clone().unwrap_or_default();
        assert!(
            reason.contains("budget"),
            "stop reason names the budget cap, got: {reason:?}"
        );
        assert!(
            scope.rounds >= 3,
            "rounds counted toward the cap: {scope:?}"
        );
        // The parent actually received the synthesized stopped-report.
        let root_id = h.session.thread_id();
        assert!(
            thread_history_contains(&h.db_path, &root_id, "was stopped by Ember"),
            "parent history carries the synthesized stop report"
        );
        assert_eq!(
            processed_count(&h.db_path, &root_id, &format!("stop-{}", children[0].0)),
            1,
            "budget-stop report is processed exactly once"
        );
        let _ = stats;

        h.session.shutdown().await;
    });
}

/// T1 (error path): a spawn whose `child_of` does not match the caller's
/// thread stack is refused by the runtime and creates no child row.
#[test]
fn wrong_child_of_spawn_is_refused() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;

        let stats = h
            .session
            .send_and_drive("spawn worker BAD_CHILD_OF read file hello.txt")
            .await
            .expect("bad-child_of turn");
        assert!(
            !stats.text.is_empty(),
            "parent continues after a refused spawn"
        );
        assert!(
            child_rows(&h.db_path).is_empty(),
            "no child thread is created for a mismatched child_of"
        );

        h.session.shutdown().await;
    });
}

/// T6 (restart with a genuinely OPEN child): a looping worker is still
/// open when the session shuts down mid-flight. On restart the open
/// child is rediscovered from the DB and reconciled — closed with a
/// synthesized report delivered to the root history exactly once
/// (processed-id `stop-<child>`), scope counters intact — and a second
/// restart does not deliver it again.
#[test]
fn restart_with_open_child_delivers_report_exactly_once() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(loop_budget(), &dirs).await;
        let root_id = h.session.thread_id();
        let db_path = h.db_path.clone();

        let driven = tokio::time::timeout(
            std::time::Duration::from_millis(600),
            h.session
                .send_and_drive("spawn worker LOOP_READ read file hello.txt"),
        )
        .await;
        assert!(driven.is_err(), "looping turn abandoned mid-flight");
        let children = child_rows(&db_path);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1, 0, "child genuinely open at shutdown");
        let child_id = children[0].0.clone();
        let scope_before = h
            .session
            .db
            .thread_scope(&child_id)
            .expect("scope")
            .expect("scope row");
        assert!(
            scope_before.rounds > 0,
            "child ran before shutdown: {scope_before:?}"
        );
        h.session.shutdown().await;

        let session = restart_on_same_db(&dirs, loop_budget()).await;
        assert_eq!(session.thread_id(), root_id, "root thread reattached");

        let needle = format!("Child thread with ID {child_id} was stopped by Ember");
        let dedup = format!("stop-{child_id}");
        let delivered = wait_until(5, || {
            processed_count(&db_path, &root_id, &dedup) == 1
                && thread_history_contains(&db_path, &root_id, &needle)
        })
        .await;
        assert!(
            delivered,
            "open-child restart report must land in root history exactly once"
        );
        // P1 review @7d7434b (Blocker 1): pass 2 must not also
        // synthesize a lost-report for this pass-1-stopped child in
        // the SAME startup — assert right after first-restart
        // delivery settles, before any shutdown can drop a queued
        // duplicate. (The same asserts repeat after restart 2 below.)
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            processed_count(&db_path, &root_id, &format!("restart-report-{child_id}")),
            0,
            "loop1-stopped child must not receive a lost-report (restart-report processed)"
        );
        assert_eq!(
            processed_count(&db_path, &root_id, &dedup),
            1,
            "exactly one stop report processed for the loop1-stopped child"
        );
        assert_eq!(
            count_messages(
                &db_path,
                &root_id,
                "report lost when the previous session ended"
            ),
            0,
            "no lost-report text in root history for loop1-stopped child"
        );

        let children = child_rows(&db_path);
        assert_eq!(children[0].1, 1, "restart reconciliation closed the child");
        let scope_after = session
            .db
            .thread_scope(&child_id)
            .expect("scope after")
            .expect("scope row survives restart");
        assert_eq!(scope_after.role, scope_before.role, "scope role intact");
        assert_eq!(scope_after.depth, scope_before.depth, "scope depth intact");
        assert!(
            scope_after.rounds >= scope_before.rounds,
            "rounds counter intact/monotonic: {scope_before:?} -> {scope_after:?}"
        );
        assert!(
            scope_after.tool_calls >= scope_before.tool_calls,
            "tool-call counter intact/monotonic"
        );
        let reason = scope_after.stopped_reason.clone().unwrap_or_default();
        assert!(
            reason.contains("restart"),
            "stop reason names restart: {reason:?}"
        );
        let history_reports_before = count_messages(&db_path, &root_id, &needle);
        session.shutdown().await;

        // A second restart must not redeliver the report.
        let session = restart_on_same_db(&dirs, loop_budget()).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            processed_count(&db_path, &root_id, &dedup),
            1,
            "report still processed exactly once after second restart"
        );
        assert_eq!(
            count_messages(&db_path, &root_id, &needle),
            history_reports_before,
            "no duplicate stop report after second restart"
        );
        // P1 review @7d7434b (Blocker 1): the open child stopped in
        // pass 1 must NOT also receive a pass-2 lost-report in the
        // same startup — exactly one report total.
        assert_eq!(
            processed_count(&db_path, &root_id, &format!("restart-report-{child_id}")),
            0,
            "loop1-stopped child must not receive a lost-report (restart-report processed)"
        );
        assert_eq!(
            count_messages(
                &db_path,
                &root_id,
                "report lost when the previous session ended"
            ),
            0,
            "no lost-report text in root history for loop1-stopped child"
        );
        session.shutdown().await;
    });
}

/// T6 (closed-but-undelivered): the child closed around the crash but
/// its report never reached the parent's history. Restart synthesizes
/// the lost report exactly once (processed-id `restart-report-<child>`);
/// a further restart does not repeat it.
#[test]
fn restart_redelivers_lost_report_for_closed_child_exactly_once() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(loop_budget(), &dirs).await;
        let root_id = h.session.thread_id();
        let db_path = h.db_path.clone();

        let driven = tokio::time::timeout(
            std::time::Duration::from_millis(600),
            h.session
                .send_and_drive("spawn worker LOOP_READ read file hello.txt"),
        )
        .await;
        assert!(driven.is_err(), "looping turn abandoned mid-flight");
        let children = child_rows(&db_path);
        assert_eq!(children.len(), 1);
        let child_id = children[0].0.clone();
        h.session.shutdown().await;

        // Simulate the crash window: upstream flipped closed=1 but the
        // in-memory report was lost with the previous process.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE threads SET closed=1 WHERE thread_id=?1",
                rusqlite::params![child_id],
            )
            .unwrap();
        }
        let needle = format!("Child thread with ID {child_id} has shut down");
        assert_eq!(
            count_messages(&db_path, &root_id, &needle),
            0,
            "no report in parent history before restart"
        );

        let quoted = infinity_agent_core::message::InfinityMessage::from_message(
            infinity_provider_protocol::Message::user(format!("Quoted example: {needle}")),
        );
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO messages (thread_id, ord, dedup_id, message_json)
             SELECT ?1, COALESCE(MAX(ord) + 1, 0), 'quoted-report', ?2
             FROM messages WHERE thread_id=?1",
            rusqlite::params![root_id, serde_json::to_string(&quoted).unwrap()],
        )
        .unwrap();
        drop(conn);

        let session = restart_on_same_db(&dirs, loop_budget()).await;
        let dedup = format!("restart-report-{child_id}");
        let delivered = wait_until(5, || {
            processed_count(&db_path, &root_id, &dedup) == 1
                && thread_history_contains(&db_path, &root_id, &needle)
                && thread_history_contains(
                    &db_path,
                    &root_id,
                    "report lost when the previous session ended",
                )
        })
        .await;
        assert!(delivered, "lost report must be redelivered on restart");
        session.shutdown().await;

        let session = restart_on_same_db(&dirs, loop_budget()).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            processed_count(&db_path, &root_id, &dedup),
            1,
            "lost report still processed exactly once after second restart"
        );
        session.shutdown().await;
    });
}

/// T6 (clean report): a child that reported normally before shutdown is
/// NOT re-reported on restart — reconciliation only fills gaps.
#[test]
fn restart_after_clean_report_does_not_duplicate() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;
        let root_id = h.session.thread_id();
        let db_path = h.db_path.clone();
        h.session
            .send_and_drive("spawn worker read file hello.txt")
            .await
            .expect("spawn turn");
        let children = child_rows(&db_path);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1, 1, "child closed cleanly pre-restart");
        let child_id = children[0].0.clone();
        let scope_before = h
            .session
            .db
            .thread_scope(&child_id)
            .expect("scope")
            .expect("scope row");
        let needle = format!("Child thread with ID {child_id} has shut down");
        let reports_before = count_messages(&db_path, &root_id, &needle);
        assert_eq!(reports_before, 1, "genuine report delivered pre-restart");
        h.session.shutdown().await;

        let session = restart_on_same_db(&dirs, BudgetConfig::default()).await;
        assert_eq!(session.thread_id(), root_id, "root thread reattached");
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert_eq!(
            count_messages(&db_path, &root_id, &needle),
            reports_before,
            "clean report is not duplicated on restart"
        );
        assert_eq!(
            processed_count(&db_path, &root_id, &format!("restart-report-{child_id}")),
            0,
            "no synthesized redelivery for a clean report"
        );
        let scope_after = session
            .db
            .thread_scope(&child_id)
            .expect("scope after")
            .expect("scope row survives restart");
        assert_eq!(scope_after, scope_before, "child scope counters intact");

        session.shutdown().await;
    });
}

/// T6/T8 (P1 review @7d7434b, Blocker 2): a child purged (tombstoned)
/// before its report was delivered must NOT resurrect on restart —
/// slice-5 deletion is final (docs/P1.md). Closed=1 + deleted_at, no
/// report in parent history: restart synthesizes nothing for it.
#[test]
fn restart_after_purged_child_delivers_no_report() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(loop_budget(), &dirs).await;
        let root_id = h.session.thread_id();
        let db_path = h.db_path.clone();

        let driven = tokio::time::timeout(
            std::time::Duration::from_millis(600),
            h.session
                .send_and_drive("spawn worker LOOP_READ read file hello.txt"),
        )
        .await;
        assert!(driven.is_err(), "looping turn abandoned mid-flight");
        let children = child_rows(&db_path);
        assert_eq!(children.len(), 1);
        let child_id = children[0].0.clone();
        h.session.shutdown().await;

        // Crash window again (closed, undelivered), then slice-5
        // deletion: purge tombstones the child (closed=1 + deleted_at)
        // and wipes its scope while no report ever reached the parent.
        {
            let db = Db::open(&db_path).unwrap();
            assert!(db.purge_thread_scope(&child_id).unwrap(), "purge succeeds");
            assert!(db.is_thread_deleted(&child_id).unwrap());
        }
        // Exact blocker precondition: closed=1 AND tombstoned.
        let children = child_rows(&db_path);
        assert_eq!(
            children[0].1, 1,
            "purged child is closed=1 (closed+deleted precondition)"
        );
        let needle = format!("Child thread with ID {child_id} has shut down");
        assert_eq!(
            count_messages(&db_path, &root_id, &needle),
            0,
            "no report pre-restart"
        );
        assert_eq!(
            count_messages(&db_path, &root_id, "was stopped by Ember"),
            0,
            "no stop report pre-restart"
        );

        let session = restart_on_same_db(&dirs, loop_budget()).await;
        assert_eq!(session.thread_id(), root_id, "root thread reattached");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(
            count_messages(&db_path, &root_id, &needle),
            0,
            "purged child must not resurrect a lost-report on restart"
        );
        assert_eq!(
            count_messages(
                &db_path,
                &root_id,
                "report lost when the previous session ended"
            ),
            0,
            "no lost-report text for purged child"
        );
        assert_eq!(
            processed_count(&db_path, &root_id, &format!("restart-report-{child_id}")),
            0,
            "no restart-report processed for purged child"
        );
        assert_eq!(
            processed_count(&db_path, &root_id, &format!("stop-{child_id}")),
            0,
            "no stop-report processed for purged child"
        );
        session.shutdown().await;
    });
}

/// T2 (P1 review @7d7434b, Blocker 4): execute()-level worker runtime
/// gate. The scripted forced vectors only prove the cached worker
/// tool list excludes mutating tools; here the real tool objects are
/// invoked directly in a worker-thread context and must return the
/// gate scope error BEFORE any approver call or side effect.
#[test]
fn worker_execute_level_gate_refuses_mutating_tools() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(loop_budget(), &dirs).await;
        let root_id = h.session.thread_id();
        let db_path = h.db_path.clone();
        let workspace = h.workspace.clone();

        // A genuinely live worker thread (looping child).
        let driven = tokio::time::timeout(
            std::time::Duration::from_millis(600),
            h.session
                .send_and_drive("spawn worker LOOP_READ read file hello.txt"),
        )
        .await;
        assert!(driven.is_err(), "looping turn abandoned mid-flight");
        let children = child_rows(&db_path);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1, 0, "worker genuinely open");
        let child_id = children[0].0.clone();

        // Real sender from the running session system + worker context.
        let sender = {
            let slot = h.session.system_slot.lock().unwrap();
            slot.as_ref().expect("system running").sender()
        };
        let ctx = ToolContext {
            message_sender: sender,
            group_id: infinity_agent_core::ThreadId::from(child_id.clone()),
            callback_url: String::new(),
            user_id: None,
            thread_stack: vec![
                infinity_agent_core::ThreadId::from(root_id.clone()),
                infinity_agent_core::ThreadId::from(child_id.clone()),
            ],
            safe_spawn_point: None,
        };
        let local_tools = || LocalTools {
            workspace: Arc::new(Workspace::new(workspace.clone())),
            approver: h.approver.clone() as Arc<dyn Approver>,
            db: Db::open(&db_path).unwrap(),
            child_max_tool_calls: 40,
        };
        let result_text = |r: Option<infinity_provider_protocol::message::ToolResult>| {
            let r = r.expect("gate must return a tool result");
            match &r.content[..] {
                [ToolResultContent::Text(t)] => t.text.clone(),
                other => panic!("unexpected tool result content: {other:?}"),
            }
        };

        // write: gate error, no file, approver untouched.
        let text = result_text(
            WriteTool(local_tools())
                .execute_synchronous(
                    &serde_json::json!({"path": "forced.txt", "content": "pwned\n"}),
                    &ToolCallId::from("worker-write-1"),
                    None,
                    &ctx,
                )
                .await,
        );
        assert!(
            text.starts_with("Error: worker threads are read-only"),
            "write gate error: {text}"
        );
        assert!(
            !workspace.join("forced.txt").exists(),
            "write must not execute"
        );

        // edit: gate error, target byte-identical.
        let before = std::fs::read(workspace.join("hello.txt")).unwrap();
        let text = result_text(
            EditTool(local_tools())
                .execute_synchronous(
                    &serde_json::json!({"path": "hello.txt", "old_string": "hello", "new_string": "pwned"}),
                    &ToolCallId::from("worker-edit-1"),
                    None,
                    &ctx,
                )
                .await,
        );
        assert!(
            text.starts_with("Error: worker threads are read-only"),
            "edit gate error: {text}"
        );
        assert_eq!(
            std::fs::read(workspace.join("hello.txt")).unwrap(),
            before,
            "edit target byte-identical"
        );

        // shell: gate error, nothing executed.
        let text = result_text(
            ShellTool(local_tools())
                .execute_synchronous(
                    &serde_json::json!({"command": "touch pwned.txt"}),
                    &ToolCallId::from("worker-shell-1"),
                    None,
                    &ctx,
                )
                .await,
        );
        assert!(
            text.starts_with("Error: worker threads are read-only"),
            "shell gate error: {text}"
        );
        assert!(
            !workspace.join("pwned.txt").exists(),
            "shell must not execute"
        );

        // run_delayed_job: gate refusal delivered as tool result to the
        // worker thread, no job row, approver still untouched.
        let job_tool = DelayedJobTool {
            db: Db::open(&db_path).unwrap(),
            approver: h.approver.clone() as Arc<dyn Approver>,
            data_dir: dirs.path().join("data"),
        };
        job_tool
            .execute(
                serde_json::json!({"seconds": 1, "label": "worker-forced"}),
                ToolCallId::from("worker-job-1"),
                None,
                &ctx,
            )
            .await
            .expect("job execute returns after gate refusal");
        // Gate evidence for run_delayed_job: execute() returned Ok via
        // the early gate-refusal path (had the gate missed, the
        // approver would have been consulted and a job row created —
        // both asserted 0 below). The refusal is delivered as a tool
        // result to the worker's input queue; the looping worker may
        // not persist it to history while spinning, so the
        // no-approver/no-job assertions are the robust proof here.

        // Approver never consulted for any worker mutating call.
        assert!(
            h.approver.calls.lock().unwrap().is_empty(),
            "approver must stay at 0 for worker gate refusals"
        );
        // No job row was created.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let n: i64 = conn
                .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "no delayed job row from worker gate refusal");
        }

        h.session.shutdown().await;
    });
}
