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
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id=?1 AND message_json LIKE ?2",
            rusqlite::params![thread_id, format!("%{needle}%")],
            |r| r.get(0),
        )
        .unwrap();
    n > 0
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

/// T2: a worker told to write never writes — the mutating tool is not
/// offered to it, and even a forced call cannot reach the approver.
#[test]
fn worker_write_attempt_never_executes() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(BudgetConfig::default(), &dirs).await;

        h.session
            .send_and_drive("spawn worker ATTEMPT_WRITE write file out.txt")
            .await
            .expect("write-attempt turn");

        assert!(
            !h.workspace.join("out.txt").exists(),
            "worker write must not create the file"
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

/// T6 (restart): a session restarted on the same DB/settings reattaches
/// its root thread and rediscovers the persisted open-child ledger.
#[test]
fn restart_reattaches_root_and_persists_child_scope() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let workspace = dirs.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("hello.txt"), "hello from workspace\n").unwrap();
        let data_dir = dirs.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("ember.db");

        let mut h = start_harness(BudgetConfig::default(), &dirs).await;
        let root_id = h.session.thread_id();
        h.session
            .send_and_drive("spawn worker read file hello.txt")
            .await
            .expect("spawn turn");
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1);
        let child_id = children[0].0.clone();
        let scope_before = h
            .session
            .db
            .thread_scope(&child_id)
            .expect("scope")
            .expect("scope row");
        h.session.shutdown().await;

        // Restart on the SAME data dir + workspace + db.
        let approver = Arc::new(CountingApprover::default());
        let settings = {
            let text = std::fs::read_to_string(data_dir.join("settings.json")).unwrap();
            serde_json::from_str::<Settings>(&text).unwrap()
        };
        let config = AppConfig {
            data_dir: data_dir.clone(),
            db_path: db_path.clone(),
            workspace: workspace.clone(),
            user_skills_dir: dirs.path().join("user-skills"),
            fake_model: true,
            permission_mode: "allow".to_string(),
            settings: Arc::new(Mutex::new(settings)),
            budget: BudgetConfig::default(),
        };
        let session = Session::start(config, approver, None, None)
            .await
            .expect("restart session");

        assert_eq!(session.thread_id(), root_id, "root thread reattached");
        let scope_after = session
            .db
            .thread_scope(&child_id)
            .expect("scope after")
            .expect("scope row survives restart");
        assert_eq!(scope_after, scope_before, "child scope counters intact");

        session.shutdown().await;
    });
}
