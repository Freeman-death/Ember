use super::*;
use ember::store::runs::NodeRunRecord;

fn open_run(path: &Path, flow: &WorkflowDraft, mode: RunMode) -> Db {
    let db = Db::open(path).unwrap();
    db.create_workflow_definition(DEF_ID, "Controls", "", flow)
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    let started = db
        .start_workflow_run(
            &NewWorkflowRun {
                run_id: RUN_ID,
                def_id: DEF_ID,
                def_version: 1,
                mode,
                title: "Controls",
                input: &json!({"file":"example"}),
                settings: &json!({}),
                created_by: "fixture",
            },
            10,
        )
        .unwrap();
    apply(&db, started, 20);
    db
}

fn apply(db: &Db, id: i64, now: i64) {
    assert_eq!(
        db.apply_workflow_event(id, now).unwrap(),
        WorkflowEventApplication::Applied
    );
}

fn command(db: &Db, now: i64, payload: &Value) -> i64 {
    let id = enqueue(db, "user.command", &format!("control:{now}"), payload);
    apply(db, id, now);
    id
}

fn attempt(db: &Db, key: &str, n: i64) -> NodeRunRecord {
    db.list_node_runs(RUN_ID)
        .unwrap()
        .into_iter()
        .find(|row| row.node_key == key && row.attempt == n && row.branch_id == "main")
        .unwrap()
}

fn waiting(db: &Db, key: &str, n: i64) {
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::WaitingInput
    );
    let node = attempt(db, key, n);
    assert_eq!(node.status, NodeRunStatus::AwaitingContinue);
    assert!(node.started_at.is_none());
    let notices = events(db)
        .into_iter()
        .filter(|e| {
            e.kind == "node.awaiting_continue"
                && serde_json::from_str::<Value>(&e.payload_json).unwrap()
                    == json!({"node_key":key,"branch_id":"main","attempt":n})
        })
        .count();
    assert_eq!(notices, 1);
}

#[test]
fn step_mode_stops_before_every_node() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_run(&dir.path().join("db"), &draft("original"), RunMode::Step);
    waiting(&db, "original", 1);
    command(&db, 30, &json!({"command":"continue"}));
    assert_eq!(attempt(&db, "original", 1).status, NodeRunStatus::Running);
    apply(&db, completion(&db, "original", 1, "ok"), 40);
    waiting(&db, "finish", 1);
    command(&db, 50, &json!({"command":"continue", "node_key":"finish"}));
    apply(&db, completion(&db, "finish", 1, ""), 60);
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Succeeded
    );
}

fn replay(db: &Db, id: i64) {
    let run = db.get_run(RUN_ID).unwrap();
    let rows = db.list_node_runs(RUN_ID).unwrap();
    let counters = db.list_edge_traversals(RUN_ID).unwrap();
    let queue = events(db);
    assert_eq!(
        db.apply_workflow_event(id, 990).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(db.get_run(RUN_ID).unwrap(), run);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap(), rows);
    assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), counters);
    assert_eq!(events(db), queue);
}

fn breaking_at(path: &Path, key: &str) -> Db {
    let mut flow = rework_draft();
    flow.graph
        .nodes
        .iter_mut()
        .find(|n| n.node_key == key)
        .unwrap()
        .break_before = true;
    let db = open_run(path, &flow, RunMode::Auto);
    begin_attempt(&db, "original", 1, 30);
    apply(&db, completion(&db, "original", 1, "ok"), 40);
    db
}

#[test]
fn breakpoint_auto_continues_one_node() {
    let dir = tempfile::tempdir().unwrap();
    let db = breaking_at(&dir.path().join("db"), "engineer");
    waiting(&db, "engineer", 1);
    let release = command(
        &db,
        50,
        &json!({"command":"continue","branch_id":"main","node_key":"engineer"}),
    );
    assert_eq!(attempt(&db, "engineer", 1).status, NodeRunStatus::Running);
    assert_eq!(db.get_run(RUN_ID).unwrap().unwrap().mode, RunMode::Auto);
    apply(&db, completion(&db, "engineer", 1, "ok"), 60);
    assert_eq!(attempt(&db, "qa", 1).status, NodeRunStatus::Ready);
    begin_attempt(&db, "qa", 1, 70);
    apply(&db, completion(&db, "qa", 1, "fail"), 80);
    waiting(&db, "engineer", 2);
    replay(&db, release);
}

#[test]
fn switch_modes_releases_step_holds_and_preserves_breakpoints() {
    let dir = tempfile::tempdir().unwrap();
    let mut flow = rework_draft();
    flow.graph
        .nodes
        .iter_mut()
        .find(|n| n.node_key == "engineer")
        .unwrap()
        .break_before = true;
    let db = open_run(&dir.path().join("db"), &flow, RunMode::Step);
    waiting(&db, "original", 1);
    let automatic = command(&db, 30, &json!({"command":"mode","mode":"auto"}));
    assert_eq!(attempt(&db, "original", 1).status, NodeRunStatus::Ready);
    begin_attempt(&db, "original", 1, 40);
    apply(&db, completion(&db, "original", 1, "ok"), 50);
    waiting(&db, "engineer", 1);
    command(&db, 60, &json!({"command":"mode","mode":"step"}));
    command(&db, 70, &json!({"command":"mode","mode":"auto"}));
    waiting(&db, "engineer", 1);
    command(&db, 80, &json!({"command":"continue"}));
    command(&db, 90, &json!({"command":"mode","mode":"step"}));
    replay(&db, automatic);
    assert_eq!(db.get_run(RUN_ID).unwrap().unwrap().mode, RunMode::Step);
    apply(&db, completion(&db, "engineer", 1, "ok"), 100);
    waiting(&db, "qa", 1);
}

#[test]
fn rerun_appends_overrides_without_executing_downstream() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = breaking_at(&path, "qa");
    begin_attempt(&db, "engineer", 1, 50);
    // Executors will set this before reporting completion. Exercise a
    // populated thread binding even before step 6 wires them in.
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE node_runs SET thread_id='original-thread' WHERE run_id=?1
             AND node_key='engineer' AND attempt=1 AND status='running'",
            [RUN_ID],
        )
        .unwrap(),
        1
    );
    drop(conn);
    let first_done = completion(&db, "engineer", 1, "ok");
    apply(&db, first_done, 60);
    let first = attempt(&db, "engineer", 1);
    waiting(&db, "qa", 1);
    let rerun = command(
        &db,
        70,
        &json!({"command":"rerun","node_key":"engineer","branch_id":"main",
        "prompt_override":"review café\nnext","role_version":7}),
    );
    let second = attempt(&db, "engineer", 2);
    assert_eq!(second.status, NodeRunStatus::Running);
    assert_eq!(second.input_json, first.input_json);
    assert_eq!(second.prompt_override.as_deref(), Some("review café\nnext"));
    assert_eq!(second.role_version, Some(7));
    assert!(second.output_json.is_none());
    assert!(second.thread_id.is_none());
    assert_eq!(attempt(&db, "engineer", 1), first);
    drop(db);

    let db = Db::open(&path).unwrap();
    replay(&db, rerun);
    replay(&db, first_done);
    apply(&db, completion(&db, "engineer", 2, "ok"), 80);
    assert_eq!(attempt(&db, "engineer", 1), first);
    assert_eq!(attempt(&db, "qa", 1).status, NodeRunStatus::Cancelled);
    waiting(&db, "qa", 2);
    assert_eq!(
        attempt(&db, "qa", 2).input_json,
        attempt(&db, "engineer", 2).output_json
    );
    replay(&db, rerun);
    command(&db, 90, &json!({"command":"continue"}));
    assert_eq!(attempt(&db, "qa", 2).status, NodeRunStatus::Running);
}

#[test]
fn skip_validates_port_and_rolls_back_receipt_when_enqueue_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = breaking_at(&path, "engineer");
    let invalid = enqueue(
        &db,
        "user.command",
        "bad-port",
        &json!({"command":"skip","node_key":"engineer","port":"invented"}),
    );
    let skip = enqueue(
        &db,
        "user.command",
        "skip",
        &json!({"command":"skip","node_key":"engineer","port":"ok"}),
    );
    let run = db.get_run(RUN_ID).unwrap();
    let attempts = db.list_node_runs(RUN_ID).unwrap();
    let counters = db.list_edge_traversals(RUN_ID).unwrap();
    let before = events(&db);
    assert!(matches!(
        db.apply_workflow_event(invalid, 50),
        Err(WorkflowRunError::InvalidOutputPort)
    ));
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER block_ready BEFORE INSERT ON events
        WHEN NEW.kind='node.ready' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    assert!(db.apply_workflow_event(skip, 60).is_err());
    assert_eq!(db.get_run(RUN_ID).unwrap(), run);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap(), attempts);
    assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), counters);
    assert_eq!(events(&db), before);
    conn.execute_batch("DROP TRIGGER block_ready").unwrap();
    apply(&db, skip, 70);
    let node = attempt(&db, "engineer", 1);
    assert_eq!(node.status, NodeRunStatus::Skipped);
    assert_eq!(node.port.as_deref(), Some("ok"));
    assert_eq!(attempt(&db, "qa", 1).status, NodeRunStatus::Ready);
    replay(&db, skip);
}

#[test]
fn paused_ready_node_rejects_start_and_resumes_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = open_run(&path, &draft("original"), RunMode::Auto);
    let ready = events(&db).pop().unwrap();
    let pause = command(&db, 30, &json!({"command":"pause"}));
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Paused
    );
    drop(db);
    let db = Db::open(&path).unwrap();
    assert!(matches!(
        db.apply_workflow_event(ready.id, 40),
        Err(WorkflowRunError::InvalidTransition)
    ));
    assert_eq!(attempt(&db, "original", 1).status, NodeRunStatus::Ready);
    command(&db, 50, &json!({"command":"resume"}));
    replay(&db, pause);
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Running
    );
    apply(&db, ready.id, 60);
    assert_eq!(attempt(&db, "original", 1).status, NodeRunStatus::Running);
}

#[test]
fn resume_recovers_breakpoint_from_persisted_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = breaking_at(&path, "engineer");
    command(&db, 50, &json!({"command":"pause"}));
    drop(db);
    let db = Db::open(&path).unwrap();
    command(&db, 60, &json!({"command":"resume"}));
    waiting(&db, "engineer", 1);
    assert_eq!(db.get_run(RUN_ID).unwrap().unwrap().mode, RunMode::Auto);
}

#[test]
fn pause_allows_two_branches_to_settle_but_prevents_new_starts() {
    use super::branches::{before_fan, settle_event, split, split_ids};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = before_fan(
        &path,
        &split(&json!({"mode":"all"})),
        &json!({}),
        &json!({}),
        &json!({"max_concurrency":2}),
    );
    begin_attempt(&db, "fan", 1, 50);
    let initial = split_ids(&db);
    assert_eq!(initial.len(), 2);
    for id in &initial {
        apply(&db, *id, 60);
    }
    command(&db, 70, &json!({"command":"pause"}));
    for id in &initial {
        apply(&db, settle_event(&db, *id, false), 80);
    }
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Paused
    );
    let rows = db.list_node_runs(RUN_ID).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|n| n.branch_id != "main" && n.status == NodeRunStatus::Succeeded)
            .count(),
        2
    );
    assert!(rows.iter().all(|n| n.status != NodeRunStatus::Running));
    for id in split_ids(&db).into_iter().skip(2) {
        assert!(matches!(
            db.apply_workflow_event(id, 85),
            Err(WorkflowRunError::InvalidTransition)
        ));
    }
    drop(db);

    let db = Db::open(&path).unwrap();
    command(&db, 90, &json!({"command":"resume"}));
    let ids = split_ids(&db);
    assert_eq!(ids.len(), 4);
    for id in ids.into_iter().skip(2) {
        apply(&db, id, 100);
        apply(&db, settle_event(&db, id, false), 110);
    }
    begin_attempt(&db, "join", 1, 120);
    assert_eq!(attempt(&db, "join", 1).port.as_deref(), Some("ok"));
    assert_eq!(attempt(&db, "finish", 1).status, NodeRunStatus::Ready);
}

#[test]
fn malformed_and_misdirected_commands_cannot_release_a_hold() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_run(&dir.path().join("db"), &draft("original"), RunMode::Step);
    for (i, payload) in [
        json!({"command":"continue","node_key":"missing"}),
        json!({"command":"continue","node_key":"original","branch_id":"unrelated"}),
        json!({"command":"mode","mode":"unsafe"}),
        json!({"command":"skip","node_key":"original"}),
        json!({"command":"rerun","node_key":"original","role_version":0}),
        json!({"command":"unknown"}),
    ]
    .iter()
    .enumerate()
    {
        let id = enqueue(&db, "user.command", &format!("invalid:{i}"), payload);
        let before = events(&db);
        let run = db.get_run(RUN_ID).unwrap();
        assert!(db.apply_workflow_event(id, 50).is_err(), "{payload}");
        assert_eq!(events(&db), before);
        assert_eq!(db.get_run(RUN_ID).unwrap(), run);
        waiting(&db, "original", 1);
    }
}

#[test]
fn rerun_changed_route_still_waits_before_downstream_in_auto() {
    let dir = tempfile::tempdir().unwrap();
    let db = breaking_at(&dir.path().join("db"), "qa");
    begin_attempt(&db, "engineer", 1, 50);
    apply(&db, completion(&db, "engineer", 1, "ok"), 60);
    waiting(&db, "qa", 1);
    command(&db, 70, &json!({"command":"rerun","node_key":"engineer"}));
    apply(&db, completion(&db, "engineer", 2, "fail"), 80);
    assert_eq!(attempt(&db, "qa", 1).status, NodeRunStatus::Cancelled);
    // This target has no break_before. Only the rerun boundary can stop it.
    assert_eq!(db.get_run(RUN_ID).unwrap().unwrap().mode, RunMode::Auto);
    waiting(&db, "finish", 1);
    command(&db, 90, &json!({"command":"continue"}));
    assert_eq!(attempt(&db, "finish", 1).status, NodeRunStatus::Running);
}

#[test]
fn switching_back_to_auto_requeues_each_unstarted_attempt_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_run(&dir.path().join("db"), &draft("original"), RunMode::Auto);
    let mut ready = events(&db).pop().unwrap();
    let mut keys = BTreeSet::from([ready.dedup_key.clone()]);
    for now in [30, 50] {
        command(&db, now, &json!({"command":"mode","mode":"step"}));
        replay(&db, ready.id);
        assert_eq!(
            attempt(&db, "original", 1).status,
            NodeRunStatus::AwaitingContinue
        );
        let auto = command(&db, now + 10, &json!({"command":"mode","mode":"auto"}));
        replay(&db, auto);
        let next = events(&db).pop().unwrap();
        assert_eq!(next.kind, "node.ready");
        assert_eq!(next.payload_json, ready.payload_json);
        assert!(keys.insert(next.dedup_key.clone()));
        ready = next;
    }
    apply(&db, ready.id, 70);
    replay(&db, ready.id);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap().len(), 1);
    assert_eq!(attempt(&db, "original", 1).status, NodeRunStatus::Running);
}

#[test]
fn invalid_role_version_does_not_cancel_the_waiting_successor() {
    let dir = tempfile::tempdir().unwrap();
    let db = breaking_at(&dir.path().join("db"), "qa");
    begin_attempt(&db, "engineer", 1, 50);
    apply(&db, completion(&db, "engineer", 1, "ok"), 60);
    let original = db.list_node_runs(RUN_ID).unwrap();
    for version in [0, -1] {
        let rerun = enqueue(
            &db,
            "user.command",
            &format!("bad-version:{version}"),
            &json!({"command":"rerun","node_key":"engineer","role_version":version}),
        );
        assert!(db.apply_workflow_event(rerun, 70).is_err());
        assert_eq!(db.list_node_runs(RUN_ID).unwrap(), original);
        waiting(&db, "qa", 1);
    }
}

#[test]
fn ambiguous_foreach_requires_a_branch_before_named_continue() {
    use super::branches::{before_fan, foreach};

    let dir = tempfile::tempdir().unwrap();
    let db = before_fan(
        &dir.path().join("db"),
        &foreach("{{run.input.tasks}}"),
        &json!({"tasks":["a","b"]}),
        &json!({}),
        &json!({}),
    );
    command(&db, 50, &json!({"command":"mode","mode":"step"}));
    command(&db, 60, &json!({"command":"continue","node_key":"fan"}));
    let held = || {
        db.list_node_runs(RUN_ID)
            .unwrap()
            .into_iter()
            .filter(|n| n.node_key == "work" && n.status == NodeRunStatus::AwaitingContinue)
            .collect::<Vec<_>>()
    };
    let siblings = held();
    assert_eq!(siblings.len(), 2);
    let ambiguous = enqueue(
        &db,
        "user.command",
        "ambiguous",
        &json!({"command":"continue","node_key":"work"}),
    );
    assert!(matches!(
        db.apply_workflow_event(ambiguous, 70),
        Err(WorkflowRunError::InvalidTransition)
    ));
    assert_eq!(held(), siblings);
    command(
        &db,
        80,
        &json!({"command":"continue","node_key":"work","branch_id":siblings[1].branch_id}),
    );
    assert_eq!(held(), [siblings[0].clone()]);
}

fn reject_skip(db: &Db, node: &str, port: &str) {
    let id = enqueue(
        db,
        "user.command",
        "unsafe-skip",
        &json!({"command":"skip","node_key":node,"port":port}),
    );
    let run = db.get_run(RUN_ID).unwrap();
    let rows = db.list_node_runs(RUN_ID).unwrap();
    let counters = db.list_edge_traversals(RUN_ID).unwrap();
    let queue = events(db);
    assert!(
        db.apply_workflow_event(id, 180).is_err(),
        "skipped {node} via {port}"
    );
    assert_eq!(db.get_run(RUN_ID).unwrap(), run);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap(), rows);
    assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), counters);
    assert_eq!(events(db), queue);
}

#[test]
fn skip_cannot_approve_a_gate() {
    let dir = tempfile::tempdir().unwrap();
    let mut flow = rework_draft();
    let gate = flow
        .graph
        .nodes
        .iter_mut()
        .find(|n| n.node_key == "engineer")
        .unwrap();
    gate.config = NodeConfig::parse("engineer", "gate", r#"{"prompt":"Approve plan?"}"#).unwrap();
    gate.break_before = true;
    flow.graph
        .edges
        .iter_mut()
        .find(|e| e.edge_id == "engineered")
        .unwrap()
        .from_port = "approved".into();
    let db = open_run(&dir.path().join("db"), &flow, RunMode::Auto);
    begin_attempt(&db, "original", 1, 30);
    apply(&db, completion(&db, "original", 1, "ok"), 40);
    waiting(&db, "engineer", 1);
    reject_skip(&db, "engineer", "approved");
}

#[test]
fn skip_cannot_bypass_foreach_tokens() {
    use super::branches::{before_fan, foreach};
    let dir = tempfile::tempdir().unwrap();
    let db = before_fan(
        &dir.path().join("db"),
        &foreach("{{run.input.tasks}}"),
        &json!({"tasks":[1,2]}),
        &json!({}),
        &json!({}),
    );
    reject_skip(&db, "fan", "item");
}

#[test]
fn skip_cannot_reverse_a_failed_join() {
    use super::branches::{before_fan, settle_event, split, split_ids};
    let dir = tempfile::tempdir().unwrap();
    let db = before_fan(
        &dir.path().join("db"),
        &split(&json!({"mode":"all"})),
        &json!({}),
        &json!({}),
        &json!({"max_concurrency":4}),
    );
    begin_attempt(&db, "fan", 1, 50);
    for (i, id) in split_ids(&db).into_iter().enumerate() {
        apply(&db, id, 60);
        apply(&db, settle_event(&db, id, i == 0), 70);
    }
    assert_eq!(attempt(&db, "join", 1).status, NodeRunStatus::Ready);
    let join = events(&db).pop().unwrap();
    assert_eq!(join.kind, "node.ready");
    assert_eq!(
        serde_json::from_str::<Value>(&join.payload_json).unwrap()["node_key"],
        "join"
    );
    reject_skip(&db, "join", "ok");
    apply(&db, join.id, 190);
    assert_eq!(attempt(&db, "join", 1).port.as_deref(), Some("fail"));
}

#[test]
fn direct_join_after_branch_rerun_waits_even_when_siblings_finish_later() {
    use super::branches::{before_fan, settle_event, split, split_ids};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let mut flow = split(&json!({"mode":"all"}));
    flow.graph.nodes.push(WorkflowNode {
        node_key: "review".into(),
        label: "Review".into(),
        break_before: true,
        config: NodeConfig::parse("review", "notify", r#"{"message":"review"}"#).unwrap(),
        pos_x: None,
        pos_y: None,
    });
    for (from, to) in [("a", "review"), ("review", "join")] {
        flow.graph.edges.push(WorkflowEdge {
            edge_id: format!("{from}-ok"),
            from_node: from.into(),
            from_port: "ok".into(),
            to_node: to.into(),
            max_traversals: None,
            on_exhausted: None,
        });
    }
    let db = before_fan(
        &path,
        &flow,
        &json!({}),
        &json!({}),
        &json!({"max_concurrency":4}),
    );
    begin_attempt(&db, "fan", 1, 50);
    let ids = split_ids(&db);
    assert_eq!(ids.len(), 4);
    for id in &ids {
        apply(&db, *id, 60);
    }
    apply(&db, settle_event(&db, ids[0], false), 70);
    let review = db
        .list_node_runs(RUN_ID)
        .unwrap()
        .into_iter()
        .find(|n| n.node_key == "review")
        .unwrap();
    assert_eq!(review.status, NodeRunStatus::AwaitingContinue);
    command(
        &db,
        80,
        &json!({"command":"rerun","node_key":"a","branch_id":review.branch_id}),
    );
    let done = enqueue(
        &db,
        "node.completed",
        "rerun-done",
        &json!({"node_key":"a","branch_id":review.branch_id,"attempt":2,"port":"fail","output":null}),
    );
    apply(&db, done, 90);
    drop(db);
    let db = Db::open(&path).unwrap();
    for id in &ids[1..] {
        apply(&db, settle_event(&db, *id, false), 100);
    }
    waiting(&db, "join", 1);
    command(&db, 110, &json!({"command":"continue","node_key":"join"}));
    assert_eq!(attempt(&db, "join", 1).port.as_deref(), Some("fail"));
}

#[test]
fn rerun_commits_exactly_one_executor_wakeup() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_run(&dir.path().join("db"), &draft("original"), RunMode::Step);
    command(&db, 30, &json!({"command":"continue"}));
    apply(&db, completion(&db, "original", 1, "ok"), 40);
    let id = command(&db, 50, &json!({"command":"rerun","node_key":"original"}));
    replay(&db, id);
    assert_eq!(
        events(&db)
            .iter()
            .filter(|e| e.kind == "node.ready"
                && serde_json::from_str::<Value>(&e.payload_json).unwrap()
                    == json!({"node_key":"original","branch_id":"main","attempt":2}))
            .count(),
        1
    );
}
