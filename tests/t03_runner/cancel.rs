use super::*;

fn command(db: &Db) -> i64 {
    enqueue(
        db,
        "user.command",
        "cancel-request",
        &json!({"command":"cancel"}),
    )
}

fn requests(db: &Db) -> Vec<Value> {
    events(db)
        .into_iter()
        .filter(|e| e.kind == "node.cancel_requested")
        .map(|e| serde_json::from_str(&e.payload_json).unwrap())
        .collect()
}

fn apply(db: &Db, event: i64, now: i64) {
    assert_eq!(
        db.apply_workflow_event(event, now).unwrap(),
        WorkflowEventApplication::Applied
    );
}

fn replay(db: &Db, event: i64, now: i64) {
    let run = db.get_run(RUN_ID).unwrap();
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    let queued = events(db);
    assert_eq!(
        db.apply_workflow_event(event, now).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(db.get_run(RUN_ID).unwrap(), run);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap(), nodes);
    assert_eq!(events(db), queued);
}

#[test]
fn cancel_waits_for_executor_settlement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = fresh_db(&path);
    apply(&db, start(&db, RUN_ID, 1).unwrap(), 20);
    begin_attempt(&db, "original", 1, 30);
    let cancel = command(&db);
    apply(&db, cancel, 40);
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Cancelling);
    assert_eq!(run.finished_at, None);
    assert_eq!(
        db.list_node_runs(RUN_ID).unwrap()[0].status,
        NodeRunStatus::Running
    );
    let expected = json!({"node_key":"original","branch_id":"main","attempt":1});
    assert_eq!(requests(&db), std::slice::from_ref(&expected));
    drop(db);

    let db = Db::open(&path).unwrap();
    replay(&db, cancel, 50);
    let done = completion(&db, "original", 1, "ok");
    apply(&db, done, 60);
    replay(&db, done, 70);
    replay(&db, cancel, 80);
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Cancelled);
    assert_eq!(run.finished_at, Some(60));
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].status, NodeRunStatus::Cancelled);
    assert_eq!(nodes[0].finished_at, Some(60));
    assert!(nodes[0].output_json.is_none());
    assert!(db.list_edge_traversals(RUN_ID).unwrap().is_empty());
    assert_eq!(requests(&db), [expected]);
}

#[test]
fn cancelling_pending_or_held_work_does_not_interrupt_or_start_it() {
    for state in [
        RunStatus::Pending,
        RunStatus::WaitingInput,
        RunStatus::Paused,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Db::open(&path).unwrap();
        let mut flow = draft("original");
        flow.graph.nodes[0].break_before = state == RunStatus::WaitingInput;
        db.create_workflow_definition(DEF_ID, "Test", "", &flow)
            .unwrap();
        db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
            .unwrap();
        let started = start(&db, RUN_ID, 1).unwrap();
        if state != RunStatus::Pending {
            apply(&db, started, 20);
        }
        if state == RunStatus::Paused {
            apply(
                &db,
                enqueue(&db, "user.command", "pause", &json!({"command":"pause"})),
                30,
            );
        }
        assert_eq!(db.get_run(RUN_ID).unwrap().unwrap().status, state);
        apply(&db, command(&db), 40);
        replay(&db, started, 50);
        for e in events(&db).into_iter().filter(|e| e.kind == "node.ready") {
            replay(&db, e.id, 60);
        }
        let run = db.get_run(RUN_ID).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Cancelled);
        assert_eq!(run.finished_at, Some(40));
        assert!(requests(&db).is_empty());
        let nodes = db.list_node_runs(RUN_ID).unwrap();
        assert_eq!(nodes.len(), usize::from(state != RunStatus::Pending));
        assert!(nodes
            .iter()
            .all(|n| n.status == NodeRunStatus::Cancelled && n.started_at.is_none()));
        let conn = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM workflow_holds WHERE run_id=?1",
                [RUN_ID],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
}

fn running_pair(path: &Path, mode: &str) -> (Db, Vec<i64>) {
    let db = branches::before_fan(
        path,
        &branches::split(&json!({"mode":mode})),
        &json!({}),
        &json!({}),
        &json!({"max_concurrency":3}),
    );
    begin_attempt(&db, "fan", 1, 50);
    let ids = branches::split_ids(&db);
    assert_eq!(ids.len(), 3);
    apply(&db, ids[0], 60);
    apply(&db, ids[1], 61);
    (db, ids)
}

#[test]
fn cancelling_a_split_is_atomic_and_drains_all_executors_without_refill() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let (db, ids) = running_pair(&path, "all");
    let cancel = command(&db);
    let run = db.get_run(RUN_ID).unwrap();
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    let queue = events(&db);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_second_interrupt BEFORE INSERT ON events
        WHEN NEW.kind='node.cancel_requested' AND EXISTS(SELECT 1 FROM events WHERE kind='node.cancel_requested')
        BEGIN SELECT RAISE(ABORT,'reject interrupt'); END;").unwrap();
    assert!(db.apply_workflow_event(cancel, 70).is_err());
    assert_eq!(db.get_run(RUN_ID).unwrap(), run);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap(), nodes);
    assert_eq!(events(&db), queue);
    conn.execute_batch("DROP TRIGGER reject_second_interrupt")
        .unwrap();
    apply(&db, cancel, 80);
    replay(&db, ids[2], 81);
    assert_eq!(requests(&db).len(), 2);
    let first = branches::settle_event(&db, ids[1], true);
    apply(&db, first, 90);
    replay(&db, first, 91);
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Cancelling
    );
    apply(&db, branches::settle_event(&db, ids[0], false), 100);
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Cancelled);
    assert_eq!(run.finished_at, Some(100));
    assert_eq!(branches::split_ids(&db), ids);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM branch_tokens WHERE run_id=?1 AND status='cancelled'",
            [RUN_ID],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        4
    );
    assert!(db
        .list_node_runs(RUN_ID)
        .unwrap()
        .iter()
        .all(|n| n.node_key != "join"));
}

#[test]
fn run_cancel_reuses_inflight_join_interrupt_without_releasing_join() {
    let dir = tempfile::tempdir().unwrap();
    let (db, ids) = running_pair(&dir.path().join("db"), "any");
    apply(&db, branches::settle_event(&db, ids[0], false), 70);
    let outstanding = requests(&db);
    assert_eq!(outstanding.len(), 1);
    apply(&db, command(&db), 80);
    assert_eq!(requests(&db), outstanding);
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Cancelling
    );
    apply(&db, branches::settle_event(&db, ids[1], true), 90);
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Cancelled
    );
    assert!(db
        .list_node_runs(RUN_ID)
        .unwrap()
        .iter()
        .all(|n| n.node_key != "join"));
}
