use super::*;

fn add_node(flow: &mut WorkflowDraft, key: &str, kind: &str, config: &Value) {
    flow.graph.nodes.push(WorkflowNode {
        node_key: key.into(),
        label: key.into(),
        config: NodeConfig::parse(key, kind, &config.to_string()).unwrap(),
        break_before: false,
        pos_x: None,
        pos_y: None,
    });
}

fn edge(from: &str, port: &str, to: &str) -> WorkflowEdge {
    WorkflowEdge {
        edge_id: format!("{from}-{port}"),
        from_node: from.into(),
        from_port: port.into(),
        to_node: to.into(),
        max_traversals: None,
        on_exhausted: None,
    }
}

fn branching(wait_for: &Value) -> WorkflowDraft {
    let mut flow = draft("original");
    flow.graph.edges[0].to_node = "fan".into();
    add_node(&mut flow, "join", "join", &json!({"wait_for":wait_for}));
    add_node(&mut flow, "failure", "end", &json!({"outcome":"failed"}));
    flow.graph.edges.extend([
        edge("join", "ok", "finish"),
        edge("join", "fail", "failure"),
    ]);
    flow
}

pub(super) fn foreach(items: &str) -> WorkflowDraft {
    let mut flow = branching(&json!({"mode":"all"}));
    add_node(&mut flow, "fan", "foreach", &json!({"items":items}));
    add_node(&mut flow, "work", "command", &json!({"command":"fixture"}));
    flow.graph.edges.extend([
        edge("fan", "item", "work"),
        edge("fan", "done", "join"),
        edge("work", "default", "join"),
    ]);
    flow
}

pub(super) fn before_fan(
    path: &Path,
    flow: &WorkflowDraft,
    input: &Value,
    output: &Value,
    settings: &Value,
) -> Db {
    let db = Db::open(path).unwrap();
    db.create_workflow_definition(DEF_ID, "Branches", "", flow)
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    let started = db
        .start_workflow_run(
            &NewWorkflowRun {
                run_id: RUN_ID,
                def_id: DEF_ID,
                def_version: 1,
                mode: RunMode::Auto,
                title: "Branches",
                input,
                settings,
                created_by: "fixture",
            },
            10,
        )
        .unwrap();
    db.apply_workflow_event(started, 20).unwrap();
    begin_attempt(&db, "original", 1, 30);
    let completed = enqueue(
        &db,
        "node.completed",
        "original-completed",
        &json!({"node_key":"original","branch_id":"main","attempt":1,"port":"ok","output":output}),
    );
    db.apply_workflow_event(completed, 40).unwrap();
    db
}

fn ready(db: &Db, key: &str) -> Vec<i64> {
    events(db)
        .into_iter()
        .filter(|e| {
            e.kind == "node.ready"
                && serde_json::from_str::<Value>(&e.payload_json).unwrap()["node_key"] == key
        })
        .map(|e| e.id)
        .collect()
}

#[test]
fn empty_foreach_skips_work_and_releases_join_once() {
    let temp = tempfile::tempdir().unwrap();
    let db = before_fan(
        &temp.path().join("db"),
        &foreach("{{run.input.tasks}}"),
        &json!({"tasks":[]}),
        &json!({}),
        &json!({}),
    );
    begin_attempt(&db, "fan", 1, 50);
    assert!(ready(&db, "work").is_empty());
    assert_eq!(ready(&db, "join").len(), 1);
    begin_attempt(&db, "join", 1, 60);
    assert_eq!(ready(&db, "finish").len(), 1);
}

fn attempt_payload(db: &Db, id: i64) -> Value {
    let event = events(db).into_iter().find(|event| event.id == id).unwrap();
    serde_json::from_str(&event.payload_json).unwrap()
}

pub(super) fn settle_event(db: &Db, ready_id: i64, failed: bool) -> i64 {
    let mut payload = attempt_payload(db, ready_id);
    let kind = if failed {
        payload["error"] = json!("branch failed");
        "node.failed"
    } else {
        payload["port"] = json!("ok");
        payload["output"] = json!({"completed":ready_id});
        "node.completed"
    };
    enqueue(db, kind, &format!("fixture:settle:{ready_id}"), &payload)
}

fn apply(db: &Db, id: i64, now: i64) {
    assert_eq!(
        db.apply_workflow_event(id, now).unwrap(),
        WorkflowEventApplication::Applied
    );
}

fn replay(db: &Db, id: i64, now: i64) {
    let before = db.list_node_runs(RUN_ID).unwrap();
    let count = events(db).len();
    assert_eq!(
        db.apply_workflow_event(id, now).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(db.list_node_runs(RUN_ID).unwrap(), before);
    assert_eq!(events(db).len(), count);
}

fn assert_join(db: &Db, port: &str, target: &str) {
    let join = ready(db, "join");
    assert_eq!(join.len(), 1);
    assert_eq!(
        attempt_payload(db, join[0]),
        json!({"node_key":"join","branch_id":"main","attempt":1})
    );
    apply(db, join[0], 200);
    replay(db, join[0], 201);
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    let joins: Vec<_> = nodes.iter().filter(|n| n.node_key == "join").collect();
    assert_eq!(joins.len(), 1);
    assert_eq!(joins[0].status, NodeRunStatus::Succeeded);
    assert_eq!(joins[0].port.as_deref(), Some(port));
    let routed = ready(db, target);
    assert_eq!(routed.len(), 1);
    assert_eq!(attempt_payload(db, routed[0])["branch_id"], "main");
    assert_eq!(ready(db, "failure").len() + ready(db, "finish").len(), 1);
}

#[test]
fn foreach_five_items_honors_cap_and_waits_for_all_after_failure_and_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let tasks = json!(["one", {"id":2}, false, 4, ["five"]]);
    let db = before_fan(
        &path,
        &foreach("{{nodes.original.output.tasks}}"),
        &json!({"tasks":[]}),
        &json!({"tasks":tasks}),
        &json!({}),
    );
    begin_attempt(&db, "fan", 1, 50);
    let initial = ready(&db, "work");
    assert_eq!(initial.len(), 2);
    apply(&db, initial[0], 60);
    apply(&db, initial[1], 61);
    let failed = settle_event(&db, initial[1], true);
    apply(&db, failed, 70);
    assert_eq!(ready(&db, "work").len(), 3);
    assert!(ready(&db, "join").is_empty());
    drop(db);
    let db = Db::open(&path).unwrap();
    replay(&db, ready(&db, "fan")[0], 75);
    replay(&db, failed, 76);
    for index in 2..5 {
        let work = ready(&db, "work");
        assert_eq!(work.len(), index + 1);
        let now = 80 + index as i64 * 10;
        apply(&db, work[index], now);
        assert_eq!(
            db.list_node_runs(RUN_ID)
                .unwrap()
                .iter()
                .filter(|n| n.node_key == "work" && n.status == NodeRunStatus::Running)
                .count(),
            2
        );
        apply(&db, settle_event(&db, work[index], false), now + 1);
        assert!(ready(&db, "join").is_empty());
    }
    let last = settle_event(&db, initial[0], false);
    apply(&db, last, 140);
    replay(&db, last, 141);
    assert_five_results(&db, &tasks);
    assert_join(&db, "fail", "failure");
    begin_attempt(&db, "failure", 1, 210);
    apply(&db, completion(&db, "failure", 1, ""), 220);
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Failed
    );
}

fn assert_five_results(db: &Db, tasks: &Value) {
    let work: Vec<_> = db
        .list_node_runs(RUN_ID)
        .unwrap()
        .into_iter()
        .filter(|n| n.node_key == "work")
        .collect();
    assert_eq!(work.len(), 5);
    let branches: BTreeSet<_> = work.iter().map(|n| &n.branch_id).collect();
    assert_eq!(branches.len(), 5);
    assert!(work.iter().all(|n| n.branch_id != "main" && n.attempt == 1));
    assert_eq!(
        work.iter()
            .filter(|n| n.status == NodeRunStatus::Failed)
            .count(),
        1
    );
    assert_eq!(
        work.iter()
            .filter(|n| n.status == NodeRunStatus::Succeeded)
            .count(),
        4
    );
    let inputs: BTreeSet<_> = work.iter().map(|n| n.input_json.clone().unwrap()).collect();
    assert_eq!(
        inputs,
        tasks
            .as_array()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect()
    );
}

pub(super) fn split(wait_for: &Value) -> WorkflowDraft {
    let mut flow = branching(wait_for);
    add_node(&mut flow, "fan", "split", &json!({}));
    for name in ["a", "b", "c", "d"] {
        add_node(&mut flow, name, "command", &json!({"command":"fixture"}));
        flow.graph
            .edges
            .extend([edge("fan", name, name), edge(name, "default", "join")]);
    }
    flow
}

pub(super) fn split_ids(db: &Db) -> Vec<i64> {
    ["a", "b", "c", "d"]
        .into_iter()
        .flat_map(|key| ready(db, key))
        .collect()
}

#[test]
fn join_any_cancels_remaining_branches() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = before_fan(
        &path,
        &split(&json!({"mode":"any"})),
        &json!({}),
        &json!({}),
        &json!({"max_concurrency":3}),
    );
    begin_attempt(&db, "fan", 1, 50);
    let ids = split_ids(&db);
    assert_eq!(ids.len(), 3);
    apply(&db, ids[0], 60);
    apply(&db, ids[1], 61);
    let winner = settle_event(&db, ids[0], false);
    apply(&db, winner, 70);
    assert!(ready(&db, "join").is_empty());
    assert_eq!(split_ids(&db), ids);
    let requests: Vec<Value> = events(&db)
        .into_iter()
        .filter(|e| e.kind == "node.cancel_requested")
        .map(|e| serde_json::from_str(&e.payload_json).unwrap())
        .collect();
    assert_eq!(requests, [attempt_payload(&db, ids[1])]);
    drop(db);
    let db = Db::open(&path).unwrap();
    replay(&db, winner, 80);
    replay(&db, ids[2], 81);
    let status = |id| {
        let payload = attempt_payload(&db, id);
        db.list_node_runs(RUN_ID)
            .unwrap()
            .into_iter()
            .find(|n| payload["node_key"] == n.node_key && payload["branch_id"] == n.branch_id)
            .unwrap()
            .status
    };
    assert_eq!(status(ids[1]), NodeRunStatus::Running);
    assert_eq!(status(ids[2]), NodeRunStatus::Cancelled);
    let late = settle_event(&db, ids[1], true);
    apply(&db, late, 90);
    replay(&db, late, 91);
    assert_eq!(status(ids[1]), NodeRunStatus::Cancelled);
    assert_eq!(split_ids(&db), ids);
    assert_join(&db, "ok", "finish");
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    let join = nodes.iter().find(|n| n.node_key == "join").unwrap();
    let output: Value = serde_json::from_str(join.output_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        output["branches"],
        json!([
            {"status":"succeeded","output":{"completed":ids[0]}},
            {"status":"cancelled","output":null},
            {"status":"cancelled","output":null},
            {"status":"cancelled","output":null}
        ])
    );
}

#[test]
fn split_n_counts_distinct_settlements_and_preserves_failure() {
    let temp = tempfile::tempdir().unwrap();
    let db = before_fan(
        &temp.path().join("db"),
        &split(&json!({"mode":"n","count":2})),
        &json!({}),
        &json!({}),
        &json!({"max_concurrency":4}),
    );
    begin_attempt(&db, "fan", 1, 50);
    let ids = split_ids(&db);
    assert_eq!(ids.len(), 4);
    for &id in &ids[..3] {
        apply(&db, id, 60);
    }
    let failed = settle_event(&db, ids[1], true);
    apply(&db, failed, 70);
    replay(&db, failed, 71);
    assert!(ready(&db, "join").is_empty());
    assert!(!events(&db)
        .iter()
        .any(|e| e.kind == "node.cancel_requested"));
    apply(&db, settle_event(&db, ids[0], false), 80);
    assert!(ready(&db, "join").is_empty());
    let pending = events(&db)
        .into_iter()
        .filter(|e| e.kind == "node.cancel_requested")
        .map(|e| e.id)
        .collect::<Vec<_>>();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        attempt_payload(&db, pending[0]),
        attempt_payload(&db, ids[2])
    );
    apply(&db, settle_event(&db, ids[2], false), 90);
    assert_eq!(
        db.list_node_runs(RUN_ID)
            .unwrap()
            .iter()
            .filter(|n| n.status == NodeRunStatus::Cancelled)
            .count(),
        2
    );
    assert_join(&db, "fail", "failure");
}

fn reject_ready_then_replay(db: &Db, path: &Path, event: i64, now: i64) {
    let run = db.get_run(RUN_ID).unwrap();
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    let counts = db.list_edge_traversals(RUN_ID).unwrap();
    let previous = events(db);
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_branch_ready BEFORE INSERT ON events
         WHEN NEW.kind = 'node.ready' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    assert!(db.apply_workflow_event(event, now).is_err());
    assert_eq!(db.get_run(RUN_ID).unwrap(), run);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap(), nodes);
    assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), counts);
    assert_eq!(events(db), previous);
    conn.execute_batch("DROP TRIGGER reject_branch_ready")
        .unwrap();
    apply(db, event, now + 1);
    replay(db, event, now + 2);
}

#[test]
fn rejected_readiness_rolls_back_fanout_refill_and_join() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = before_fan(
        &path,
        &foreach("{{run.input.tasks}}"),
        &json!({"tasks":["same","same"]}),
        &json!({}),
        &json!({"max_concurrency":1}),
    );
    reject_ready_then_replay(&db, &path, ready(&db, "fan")[0], 50);
    assert_eq!(ready(&db, "work").len(), 1);
    for i in 0..2 {
        let id = ready(&db, "work")[i];
        let now = 60 + i as i64 * 10;
        apply(&db, id, now);
        reject_ready_then_replay(&db, &path, settle_event(&db, id, false), now + 1);
        assert_eq!(ready(&db, "work").len(), 2);
        assert_eq!(ready(&db, "join").len(), i);
    }
    assert_join(&db, "ok", "finish");
}

#[test]
fn repeated_fanout_uses_only_current_traversal_tokens() {
    let temp = tempfile::tempdir().unwrap();
    let mut flow = foreach("{{run.input.tasks}}");
    let rework = flow
        .graph
        .edges
        .iter_mut()
        .find(|e| e.edge_id == "join-ok")
        .unwrap();
    rework.to_node = "fan".into();
    rework.max_traversals = Some(1);
    rework.on_exhausted = Some("finish".into());
    let db = before_fan(
        &temp.path().join("db"),
        &flow,
        &json!({"tasks":[0,1]}),
        &json!({}),
        &json!({}),
    );
    let mut branches = BTreeSet::new();
    let mut previous = None;
    for index in 0..2 {
        let now = 50 + index as i64 * 20;
        let attempt = index as i64 + 1;
        begin_attempt(&db, "fan", attempt, now);
        let work = ready(&db, "work");
        assert_eq!(work.len(), (index + 1) * 2);
        if let Some(last) = previous {
            replay(&db, last, now + 1);
        }
        for &id in &work[index * 2..] {
            assert!(branches.insert(
                attempt_payload(&db, id)["branch_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            ));
            assert_eq!(ready(&db, "join").len(), index);
            apply(&db, id, now + 2);
            let event = settle_event(&db, id, false);
            apply(&db, event, now + 3);
            previous = Some(event);
        }
        assert_eq!(ready(&db, "join").len(), index + 1);
        begin_attempt(&db, "join", attempt, now + 4);
        assert_eq!(ready(&db, "finish").len(), index);
    }
    assert_eq!(branches.len(), 4);
}

#[test]
fn invalid_foreach_list_or_cap_cannot_partially_start_branches() {
    for (input, settings) in [
        (json!({}), json!({})),
        (json!({"tasks":"not an array"}), json!({})),
        (json!({"tasks":[1]}), json!({"max_concurrency":0})),
        (json!({"tasks":[1]}), json!({"max_concurrency":1.5})),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let db = before_fan(
            &temp.path().join("db"),
            &foreach("{{run.input.tasks}}"),
            &input,
            &json!({}),
            &settings,
        );
        let nodes = db.list_node_runs(RUN_ID).unwrap();
        let traversals = db.list_edge_traversals(RUN_ID).unwrap();
        let before = events(&db);
        assert!(matches!(
            db.apply_workflow_event(ready(&db, "fan")[0], 50),
            Err(WorkflowRunError::InvalidBranchInput)
        ));
        assert_eq!(db.list_node_runs(RUN_ID).unwrap(), nodes);
        assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), traversals);
        assert_eq!(events(&db), before);
    }
}

#[test]
fn split_direct_edges_are_distinct_tokens_in_one_join() {
    let temp = tempfile::tempdir().unwrap();
    let mut flow = branching(&json!({"mode":"all"}));
    add_node(&mut flow, "fan", "split", &json!({}));
    flow.graph
        .edges
        .extend([edge("fan", "left", "join"), edge("fan", "right", "join")]);
    let db = before_fan(
        &temp.path().join("db"),
        &flow,
        &json!({}),
        &json!({"shared":42}),
        &json!({"max_concurrency":1}),
    );
    begin_attempt(&db, "fan", 1, 50);
    replay(&db, ready(&db, "fan")[0], 51);
    assert_join(&db, "ok", "finish");
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    assert!(nodes.iter().all(|n| n.branch_id == "main"));
    let join = nodes.iter().find(|n| n.node_key == "join").unwrap();
    let output: Value = serde_json::from_str(join.output_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        output["branches"],
        json!([
            {"status":"succeeded","output":{"shared":42}},
            {"status":"succeeded","output":{"shared":42}}
        ])
    );
    let traversals = db.list_edge_traversals(RUN_ID).unwrap();
    for edge_id in ["fan-left", "fan-right"] {
        let edge = traversals.iter().find(|e| e.edge_id == edge_id).unwrap();
        assert_eq!(edge.branch_id, "main");
        assert_eq!(edge.count, 1);
    }
}

#[test]
fn omitted_limits_use_dispatcher_concurrency() {
    let temp = tempfile::tempdir().unwrap();
    let mut flow = foreach("{{run.input.tasks}}");
    flow.settings = json!({});
    let db = before_fan(
        &temp.path().join("db"),
        &flow,
        &json!({"tasks":[1,2,3,4,5,6]}),
        &json!({}),
        &json!({}),
    );
    begin_attempt(&db, "fan", 1, 50);
    let limit = ember::dispatcher::DispatcherConfig::from_env().concurrency;
    assert_eq!(ready(&db, "work").len(), limit.min(6));
}

#[test]
fn intermediate_nodes_retain_the_slot_and_failure_until_the_join() {
    let temp = tempfile::tempdir().unwrap();
    let mut flow = foreach("{{run.input.tasks}}");
    add_node(&mut flow, "record", "notify", &json!({"message":"result"}));
    flow.graph
        .edges
        .iter_mut()
        .find(|e| e.from_node == "work")
        .unwrap()
        .to_node = "record".into();
    flow.graph.edges.push(edge("record", "ok", "join"));
    let db = before_fan(
        &temp.path().join("db"),
        &flow,
        &json!({"tasks":[1,2]}),
        &json!({}),
        &json!({"max_concurrency":1}),
    );
    begin_attempt(&db, "fan", 1, 50);
    for i in 0..2 {
        let work = ready(&db, "work")[i];
        apply(&db, work, 60);
        apply(&db, settle_event(&db, work, i == 0), 61);
        assert_eq!(ready(&db, "work").len(), i + 1);
        assert!(ready(&db, "join").is_empty());
        let record = ready(&db, "record")[i];
        assert_eq!(
            attempt_payload(&db, work)["branch_id"],
            attempt_payload(&db, record)["branch_id"]
        );
        apply(&db, record, 62);
        apply(&db, settle_event(&db, record, false), 63);
    }
    assert_join(&db, "fail", "failure");
}

#[test]
fn step_continue_releases_one_branch_and_join_any_cancels_held_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let db = before_fan(
        &temp.path().join("db"),
        &split(&json!({"mode":"any"})),
        &json!({}),
        &json!({}),
        &json!({}),
    );
    let stale = ready(&db, "fan")[0];
    apply(
        &db,
        enqueue(
            &db,
            "user.command",
            "step",
            &json!({"command":"mode","mode":"step"}),
        ),
        50,
    );
    replay(&db, stale, 51);
    apply(
        &db,
        enqueue(&db, "user.command", "fan", &json!({"command":"continue"})),
        52,
    );
    let held = || {
        db.list_node_runs(RUN_ID)
            .unwrap()
            .into_iter()
            .filter(|a| a.status == NodeRunStatus::AwaitingContinue)
            .collect::<Vec<_>>()
    };
    let siblings = held();
    assert_eq!(siblings.len(), 2);
    assert!(split_ids(&db).is_empty());
    let selected = &siblings[1];
    let release = enqueue(
        &db,
        "user.command",
        "branch",
        &json!({"command":"continue",
        "node_key":selected.node_key,"branch_id":selected.branch_id}),
    );
    apply(&db, release, 53);
    replay(&db, release, 54);
    assert_eq!(held(), [siblings[0].clone()]);
    let done = enqueue(
        &db,
        "node.completed",
        "selected",
        &json!({"node_key":selected.node_key,
        "branch_id":selected.branch_id,"attempt":1,"port":"ok","output":42}),
    );
    apply(&db, done, 55);
    assert_eq!(held().len(), 1);
    assert_eq!(held()[0].node_key, "join");
    assert!(db
        .list_node_runs(RUN_ID)
        .unwrap()
        .iter()
        .any(|a| a.branch_id == siblings[0].branch_id && a.status == NodeRunStatus::Cancelled));
    apply(
        &db,
        enqueue(&db, "user.command", "join", &json!({"command":"continue"})),
        56,
    );
    assert_eq!(held()[0].node_key, "finish");
}

#[test]
fn generated_join_replays_release_once_after_reopen() {
    for count in 1..=5 {
        for failure in 0..=count {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("db");
            let mut db = before_fan(
                &path,
                &foreach("{{nodes.original.output.tasks}}"),
                &json!({}),
                &json!({"tasks":vec![1;count]}),
                &json!({}),
            );
            begin_attempt(&db, "fan", 1, 50);
            for i in 0..count {
                assert!(ready(&db, "join").is_empty());
                let id = ready(&db, "work")[i];
                let now = 60 + 10 * i as i64;
                apply(&db, id, now);
                let outcome = settle_event(&db, id, i == failure);
                apply(&db, outcome, now + 1);
                drop(db);
                db = Db::open(&path).unwrap();
                replay(&db, outcome, now + 2);
            }
            if failure == count {
                assert_join(&db, "ok", "finish")
            } else {
                assert_join(&db, "fail", "failure")
            }
        }
    }
}

#[test]
fn generated_rework_caps_survive_duplicate_failures() {
    for limit in 1..=4 {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("db");
        let mut db = Db::open(&path).unwrap();
        let mut flow = rework_draft();
        flow.graph
            .edges
            .iter_mut()
            .find(|edge| edge.edge_id == "rework")
            .unwrap()
            .max_traversals = Some(limit);
        db.create_workflow_definition(DEF_ID, "Rework", "", &flow)
            .unwrap();
        db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
            .unwrap();
        apply(&db, start(&db, RUN_ID, 1).unwrap(), 20);
        begin_attempt(&db, "original", 1, 30);
        apply(&db, completion(&db, "original", 1, "ok"), 40);
        for attempt in 1..=limit + 1 {
            let now = 50 + attempt * 10;
            begin_attempt(&db, "engineer", attempt, now);
            apply(&db, completion(&db, "engineer", attempt, "ok"), now + 1);
            begin_attempt(&db, "qa", attempt, now + 2);
            let failed = enqueue(
                &db,
                "node.failed",
                &format!("case:{attempt}"),
                &json!({"node_key":"qa","branch_id":"main","attempt":attempt,"error":"rework"}),
            );
            apply(&db, failed, now + 3);
            drop(db);
            db = Db::open(&path).unwrap();
            replay(&db, failed, now + 4);
            let edges = db.list_edge_traversals(RUN_ID).unwrap();
            let edge = edges.iter().find(|edge| edge.edge_id == "rework").unwrap();
            assert_eq!(edge.count, attempt.min(limit));
        }
    }
}
