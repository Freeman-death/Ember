use super::*;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server(Child);

impl Server {
    fn launch(dir: &Path) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_ember"))
                .args(["daemon", "--foreground"])
                .env("EMBER_DATA_DIR", dir)
                .env("EMBER_DB", dir.join("ember.db"))
                .env("EMBER_FAKE_MODEL", "1")
                .env("EMBER_EVENT_LEASE_SECS", "2")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn wait(&mut self, db: &Db, probe: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !probe() {
            assert!(self.0.try_wait().unwrap().is_none(), "daemon exited");
            let queued = events(db);
            assert!(
                Instant::now() < deadline
                    && queued
                        .iter()
                        .all(|e| e.status != "failed" && e.status != "dead"),
                "unexpected workflow queue: {queued:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(db: &Db, action: &str) -> i64 {
    enqueue(db, "user.command", action, &json!({"command":action}))
}

fn status(db: &Db) -> RunStatus {
    db.get_run(RUN_ID).unwrap().unwrap().status
}

#[test]
fn daemon_restart_preserves_completed_node_and_dispatches_continue() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("ember.db")).unwrap();
    let mut flow = draft("original");
    flow.graph.nodes[1].break_before = true;
    db.create_workflow_definition(DEF_ID, "Restart", "", &flow)
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    start(&db, RUN_ID, 1).unwrap();
    let mut daemon = Server::launch(dir.path());
    daemon.wait(&db, || status(&db) == RunStatus::WaitingInput);
    drop(daemon); // SIGKILL the shipping daemon while the successor waits.
    let original = || {
        db.list_node_runs(RUN_ID)
            .unwrap()
            .into_iter()
            .find(|a| a.node_key == "original")
            .unwrap()
    };
    let completed = original();
    assert_eq!(completed.status, NodeRunStatus::Succeeded);
    command(&db, "continue");
    let mut restarted = Server::launch(dir.path());
    restarted.wait(&db, || {
        status(&db) == RunStatus::Succeeded && events(&db).iter().all(|e| e.status == "done")
    });
    assert_eq!(original(), completed);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap().len(), 2);
    assert_eq!(
        events(&db)
            .iter()
            .filter(|e| e.kind == "node.completed")
            .count(),
        2
    );
}

fn acknowledge_fixture_events(db: &Db) {
    for event in db.claim_batch(100, 100, 10).unwrap() {
        assert!(db.complete_event(event.claim(), 100).unwrap());
    }
}

#[tokio::test]
async fn paused_branches_settle_but_only_resume_starts_remaining_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut flow = branches::foreach("{{run.input.tasks}}");
    let work = flow
        .graph
        .nodes
        .iter_mut()
        .find(|n| n.node_key == "work")
        .unwrap();
    work.config = NodeConfig::parse("work", "notify", r#"{"message":"item"}"#).unwrap();
    let db = branches::before_fan(
        &dir.path().join("ember.db"),
        &flow,
        &json!({"tasks":[1,2,3]}),
        &json!({}),
        &json!({"max_concurrency":2}),
    );
    begin_attempt(&db, "fan", 1, 50);
    for event in events(&db).iter().filter(|e| {
        e.kind == "node.ready"
            && serde_json::from_str::<Value>(&e.payload_json).unwrap()["node_key"] == "work"
    }) {
        db.apply_workflow_event(event.id, 60).unwrap();
    }
    let workers = || {
        db.list_node_runs(RUN_ID)
            .unwrap()
            .into_iter()
            .filter(|a| a.node_key == "work")
            .collect::<Vec<_>>()
    };
    let running: Vec<_> = workers()
        .into_iter()
        .filter(|a| a.status == NodeRunStatus::Running)
        .collect();
    assert_eq!(running.len(), 2);
    acknowledge_fixture_events(&db);
    for worker in running {
        db.execute_workflow_node(RUN_ID, "work", &worker.branch_id, 1, 110)
            .await
            .unwrap();
    }
    db.apply_workflow_event(command(&db, "pause"), 120).unwrap();
    let mut daemon = Server::launch(dir.path());
    let settled = || {
        workers()
            .iter()
            .filter(|a| a.status == NodeRunStatus::Succeeded)
            .count()
    };
    daemon.wait(&db, || settled() == 2);
    assert_eq!(status(&db), RunStatus::Paused);
    let audits = || {
        events(&db)
            .iter()
            .filter(|e| e.kind == "node.notify_audit")
            .count()
    };
    assert_eq!(audits(), 2);
    command(&db, "resume");
    daemon.wait(&db, || {
        status(&db) == RunStatus::Succeeded && events(&db).iter().all(|e| e.status == "done")
    });
    assert_eq!(settled(), 3);
    assert_eq!(audits(), 3);
}

#[test]
fn daemon_settles_cancel_request_after_executor_interruption() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(&dir.path().join("ember.db"));
    db.apply_workflow_event(start(&db, RUN_ID, 1).unwrap(), 20)
        .unwrap();
    begin_attempt(&db, "original", 1, 30);
    acknowledge_fixture_events(&db);
    command(&db, "cancel");
    let mut daemon = Server::launch(dir.path());
    daemon.wait(&db, || {
        status(&db) == RunStatus::Cancelled && events(&db).iter().all(|e| e.status == "done")
    });
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].status, NodeRunStatus::Cancelled);
    assert!(db.list_edge_traversals(RUN_ID).unwrap().is_empty());
}

#[test]
fn daemon_auto_completes_linear_run_with_one_event_per_transition() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(&dir.path().join("ember.db"));
    start(&db, RUN_ID, 1).unwrap();
    let mut daemon = Server::launch(dir.path());
    daemon.wait(&db, || {
        status(&db) == RunStatus::Succeeded && events(&db).iter().all(|e| e.status == "done")
    });
    let rows = events(&db);
    assert_eq!(
        rows.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        [
            "run.started",
            "node.ready",
            "node.completed",
            "node.ready",
            "node.completed",
        ]
    );
    assert!(rows.iter().all(|e| e.attempts == 0));
}

#[test]
fn daemon_enforces_idle_budget_and_allows_cancel_while_paused() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("ember.db")).unwrap();
    let mut flow = draft("original");
    flow.graph.nodes[0].break_before = true;
    flow.settings = json!({"max_wall_clock":60});
    db.create_workflow_definition(DEF_ID, "Idle budget", "", &flow)
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    db.apply_workflow_event(start(&db, RUN_ID, 1).unwrap(), 20)
        .unwrap();
    assert_eq!(status(&db), RunStatus::WaitingInput);
    acknowledge_fixture_events(&db);
    assert!(events(&db).iter().all(|e| e.status == "done"));

    // Nothing is due. Only the daemon's periodic budget check can pause this run.
    let mut daemon = Server::launch(dir.path());
    daemon.wait(&db, || {
        status(&db) == RunStatus::Paused
            && events(&db)
                .iter()
                .any(|e| e.kind == "run.budget_paused" && e.status == "done")
    });
    command(&db, "cancel");
    daemon.wait(&db, || {
        status(&db) == RunStatus::Cancelled && events(&db).iter().all(|e| e.status == "done")
    });
    assert!(db
        .list_node_runs(RUN_ID)
        .unwrap()
        .iter()
        .all(|a| a.started_at.is_none()));
}
