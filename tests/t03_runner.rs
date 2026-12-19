use ember::store::runs::{
    NewWorkflowRun, NodeRunStatus, RunMode, RunStatus, WorkflowEventApplication, WorkflowRunError,
};
use ember::store::{Db, EnqueueResult, EventRecord, NewEvent};
use ember::workflow::def::{NodeConfig, WorkflowDraft, WorkflowEdge, WorkflowGraph, WorkflowNode};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

const RUN_ID: &str = "test/run:1";
const DEF_ID: &str = "test-flow";

fn draft(start: &str) -> WorkflowDraft {
    let node = |key: &str, kind: &str, config: &str| WorkflowNode {
        node_key: key.into(),
        label: key.into(),
        config: NodeConfig::parse(key, kind, config).unwrap(),
        break_before: false,
        pos_x: None,
        pos_y: None,
    };
    WorkflowDraft {
        input_schema: None,
        settings: json!({"max_concurrency": 2}),
        graph: WorkflowGraph {
            nodes: vec![
                node(start, "start", "{}"),
                node("finish", "end", r#"{"outcome":"succeeded"}"#),
            ],
            edges: vec![WorkflowEdge {
                edge_id: "begin".into(),
                from_node: start.into(),
                from_port: "ok".into(),
                to_node: "finish".into(),
                max_traversals: None,
                on_exhausted: None,
            }],
        },
    }
}

fn fresh_db(path: &Path) -> Db {
    let db = Db::open(path).unwrap();
    db.create_workflow_definition(DEF_ID, "Test workflow", "", &draft("original"))
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    db
}

fn start(db: &Db, run_id: &str, def_version: i64) -> Result<i64, WorkflowRunError> {
    db.start_workflow_run(
        &NewWorkflowRun {
            run_id,
            def_id: DEF_ID,
            def_version,
            mode: RunMode::Auto,
            title: "Runner acceptance",
            input: &json!({"file":"example"}),
            settings: &json!({}),
            created_by: "fixture",
        },
        10,
    )
}

fn events(db: &Db) -> Vec<EventRecord> {
    db.list_events(Some(RUN_ID), 100).unwrap()
}

fn enqueue(db: &Db, kind: &str, key: &str, payload: &Value) -> i64 {
    let event = NewEvent::new(Some(RUN_ID.into()), kind, payload.to_string(), key, 80);
    match db.enqueue_event(&event).unwrap() {
        EnqueueResult::Inserted(id) => id,
        EnqueueResult::Duplicate => panic!("fixture unexpectedly deduplicated"),
    }
}

#[test]
fn one_event_per_transition_is_deduped_across_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = fresh_db(&path);
    let started = start(&db, RUN_ID, 1).unwrap();
    assert_eq!(events(&db).len(), 1);
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Pending
    );
    assert!(matches!(
        start(&db, RUN_ID, 1),
        Err(WorkflowRunError::RunAlreadyExists)
    ));
    assert_eq!(events(&db).len(), 1);
    assert_eq!(
        db.apply_workflow_event(started, 20).unwrap(),
        WorkflowEventApplication::Applied
    );
    let rows = events(&db);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].kind, "run.started");
    assert_eq!(rows[1].kind, "node.ready");
    let ready = rows[1].id;
    assert_eq!(
        db.list_node_runs(RUN_ID).unwrap()[0].status,
        NodeRunStatus::Ready
    );
    drop(db);

    let db = Db::open(&path).unwrap();
    assert_eq!(
        db.apply_workflow_event(started, 30).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    let other_id = enqueue(&db, "run.started", "fixture:start-duplicate", &json!({}));
    assert_eq!(
        db.apply_workflow_event(other_id, 40).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(
        db.apply_workflow_event(ready, 50).unwrap(),
        WorkflowEventApplication::Applied
    );
    let duplicate_ready_payload: Value = serde_json::from_str(&rows[1].payload_json).unwrap();
    let other_ready = enqueue(
        &db,
        "node.ready",
        "fixture:ready-duplicate",
        &duplicate_ready_payload,
    );
    assert_eq!(
        db.apply_workflow_event(other_ready, 60).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].started_at, Some(50));
    assert_eq!(nodes[0].status, NodeRunStatus::Running);
    assert_eq!(events(&db).len(), 4);
    assert_eq!(
        events(&db).iter().filter(|event| event.id == ready).count(),
        1
    );
}

#[test]
fn start_requires_published_version_and_uses_pin_after_archival() {
    let temp = tempfile::tempdir().unwrap();
    let db = fresh_db(&temp.path().join("db"));
    let version = db
        .edit_workflow_definition(DEF_ID, 1, &draft("newest"))
        .unwrap();
    assert_eq!(version.version, 2);
    assert!(matches!(
        start(&db, "draft", 2),
        Err(WorkflowRunError::DefinitionNotPublished)
    ));
    assert!(db.get_run("draft").unwrap().is_none());
    assert!(db.list_events(None, 100).unwrap().is_empty());

    let started = start(&db, RUN_ID, 1).unwrap();
    db.publish_workflow_definition(DEF_ID, 2, &BTreeSet::new())
        .unwrap();
    db.archive_workflow_definition(DEF_ID, 1).unwrap();
    assert!(matches!(
        start(&db, "archived", 1),
        Err(WorkflowRunError::DefinitionNotPublished)
    ));
    assert_eq!(
        db.apply_workflow_event(started, 20).unwrap(),
        WorkflowEventApplication::Applied
    );
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    assert_eq!(run.def_version, 1);
    assert_eq!(run.status, RunStatus::Running);
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].def_version, 1);
    assert_eq!(nodes[0].node_key, "original");
    assert_eq!(nodes[0].branch_id, "main");
    assert_eq!(nodes[0].attempt, 1);
    let input: Value = serde_json::from_str(nodes[0].input_json.as_deref().unwrap()).unwrap();
    assert_eq!(input, json!({"file":"example"}));
    assert_eq!(events(&db).len(), 2);
}

#[test]
fn settlement_is_exact_and_preserves_first_result() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = fresh_db(&path);
    let started = start(&db, RUN_ID, 1).unwrap();
    db.apply_workflow_event(started, 20).unwrap();
    let input = json!({"node_key":"original","branch_id":"main","attempt":1,"port":"ok","output":{"seen":1}});
    let complete = enqueue(&db, "node.completed", "fixture:complete", &input);
    assert!(matches!(
        db.apply_workflow_event(complete, 21),
        Err(WorkflowRunError::InvalidTransition)
    ));
    db.apply_workflow_event(events(&db)[1].id, 30).unwrap();

    for (key, field, value) in [
        ("fixture:wrong-branch", "branch_id", json!("other")),
        ("fixture:wrong-attempt", "attempt", json!(2)),
    ] {
        let mut wrong = input.clone();
        wrong[field] = value;
        let id = enqueue(&db, "node.completed", key, &wrong);
        assert!(matches!(
            db.apply_workflow_event(id, 40),
            Err(WorkflowRunError::NodeAttemptMissing)
        ));
    }
    assert_eq!(
        db.apply_workflow_event(complete, 50).unwrap(),
        WorkflowEventApplication::Applied
    );
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(
        db.apply_workflow_event(complete, 51).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    let failure = enqueue(
        &db,
        "node.failed",
        "fixture:competing-failure",
        &json!({"node_key":"original","branch_id":"main","attempt":1,"error":"late"}),
    );
    assert_eq!(
        db.apply_workflow_event(failure, 52).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    let node = db
        .list_node_runs(RUN_ID)
        .unwrap()
        .into_iter()
        .find(|node| node.node_key == "original" && node.branch_id == "main" && node.attempt == 1)
        .unwrap();
    assert_eq!(node.status, NodeRunStatus::Succeeded);
    assert_eq!(node.port.as_deref(), Some("ok"));
    assert_eq!(node.output_json.as_deref(), Some(r#"{"seen":1}"#));
    assert_eq!(node.error, None);
    assert_eq!(node.finished_at, Some(50));
}

#[test]
fn queue_write_failure_rolls_back_state_and_allows_replay() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = fresh_db(&path);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let started = start(&db, RUN_ID, 1).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_ready BEFORE INSERT ON events
         WHEN NEW.kind = 'node.ready' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();

    assert!(db.apply_workflow_event(started, 20).is_err());
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Pending
    );
    assert!(db.list_node_runs(RUN_ID).unwrap().is_empty());
    assert_eq!(events(&db).len(), 1);

    conn.execute_batch("DROP TRIGGER reject_ready").unwrap();
    assert_eq!(
        db.apply_workflow_event(started, 30).unwrap(),
        WorkflowEventApplication::Applied
    );
    assert_eq!(db.get_run(RUN_ID).unwrap().unwrap().updated_at, 30);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap().len(), 1);
    assert_eq!(events(&db).len(), 2);
}

#[test]
fn a_new_follow_up_dedup_collision_aborts_the_transition() {
    let temp = tempfile::tempdir().unwrap();
    let peer = fresh_db(&temp.path().join("first"));
    let started = start(&peer, RUN_ID, 1).unwrap();
    peer.apply_workflow_event(started, 20).unwrap();
    let peer_events = events(&peer);

    let db = fresh_db(&temp.path().join("second"));
    let conn = rusqlite::Connection::open(temp.path().join("second")).unwrap();
    let seed_collision = |index: usize| {
        db.enqueue_event(&NewEvent::new(
            None,
            "fixture.collision",
            "{}",
            &peer_events[index].dedup_key,
            10,
        ))
        .unwrap()
    };
    let EnqueueResult::Inserted(collision) = seed_collision(0) else {
        panic!("fixture collision row must be inserted");
    };
    assert!(matches!(
        start(&db, RUN_ID, 1),
        Err(WorkflowRunError::EventNotInserted)
    ));
    assert!(db.get_run(RUN_ID).unwrap().is_none());
    assert!(events(&db).is_empty());
    conn.execute("DELETE FROM events WHERE id = ?1", [collision])
        .unwrap();

    let started = start(&db, RUN_ID, 1).unwrap();
    assert_eq!(events(&db)[0].dedup_key, peer_events[0].dedup_key);
    assert!(matches!(seed_collision(1), EnqueueResult::Inserted(_)));
    assert!(matches!(
        db.apply_workflow_event(started, 20),
        Err(WorkflowRunError::EventNotInserted)
    ));
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Pending
    );
    assert!(db.list_node_runs(RUN_ID).unwrap().is_empty());
    assert_eq!(events(&db).len(), 1);
}

#[test]
fn a_failed_node_sets_failure_once_on_its_exact_attempt() {
    let temp = tempfile::tempdir().unwrap();
    let db = fresh_db(&temp.path().join("db"));
    let started = start(&db, RUN_ID, 1).unwrap();
    db.apply_workflow_event(started, 20).unwrap();
    db.apply_workflow_event(events(&db)[1].id, 30).unwrap();
    let payload =
        |error: &str| json!({"node_key":"original","branch_id":"main","attempt":1,"error":error});
    let failed = enqueue(&db, "node.failed", "fixture:failed", &payload("first"));
    let duplicate = enqueue(&db, "node.failed", "fixture:duplicate", &payload("second"));
    assert_eq!(
        db.apply_workflow_event(failed, 40).unwrap(),
        WorkflowEventApplication::Applied
    );
    assert_eq!(
        db.apply_workflow_event(duplicate, 50).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].status, NodeRunStatus::Failed);
    assert_eq!(nodes[0].port.as_deref(), Some("fail"));
    assert_eq!(nodes[0].error.as_deref(), Some("first"));
    assert_eq!(nodes[0].output_json, None);
    assert_eq!(nodes[0].finished_at, Some(40));
    assert_eq!(events(&db).len(), 4);
}

#[test]
fn linear_run_routes_output_and_finishes_after_end_completion() {
    let temp = tempfile::tempdir().unwrap();
    let db = fresh_db(&temp.path().join("db"));
    let started = start(&db, RUN_ID, 1).unwrap();
    db.apply_workflow_event(started, 20).unwrap();
    db.apply_workflow_event(events(&db)[1].id, 30).unwrap();

    let completed = enqueue(
        &db,
        "node.completed",
        "fixture:original-completed",
        &json!({"node_key":"original","branch_id":"main","attempt":1,"port":"ok","output":{"seen":1}}),
    );
    db.apply_workflow_event(completed, 40).unwrap();
    let traversals = db.list_edge_traversals(RUN_ID).unwrap();
    assert_eq!(traversals.len(), 1);
    assert_eq!(traversals[0].edge_id, "begin");
    assert_eq!(traversals[0].count, 1);
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0].node_key, "finish");
    assert_eq!(nodes[0].input_json.as_deref(), Some(r#"{"seen":1}"#));
    assert_eq!(nodes[0].status, NodeRunStatus::Ready);
    assert_eq!(events(&db).len(), 4);
    let ready = events(&db)[3].clone();
    assert_eq!(ready.kind, "node.ready");
    db.apply_workflow_event(ready.id, 50).unwrap();

    let ended = enqueue(
        &db,
        "node.completed",
        "fixture:finish-completed",
        &json!({"node_key":"finish","branch_id":"main","attempt":1,"port":"","output":null}),
    );
    db.apply_workflow_event(ended, 60).unwrap();
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Succeeded);
    assert_eq!(run.finished_at, Some(60));
    assert_eq!(events(&db).len(), 5);
    assert_eq!(
        db.apply_workflow_event(ended, 70).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(db.get_run(RUN_ID).unwrap().unwrap(), run);
}

fn rework_draft() -> WorkflowDraft {
    let mut workflow = draft("original");
    for (key, kind, config) in [
        ("engineer", "command", r#"{"command":"fixture"}"#),
        ("qa", "command", r#"{"command":"fixture"}"#),
        ("escalate", "end", r#"{"outcome":"escalated"}"#),
    ] {
        workflow.graph.nodes.push(WorkflowNode {
            node_key: key.into(),
            label: key.into(),
            config: NodeConfig::parse(key, kind, config).unwrap(),
            break_before: false,
            pos_x: None,
            pos_y: None,
        });
    }
    workflow.graph.edges[0].to_node = "engineer".into();
    workflow.graph.edges.extend(
        [
            ("engineered", "engineer", "ok", "qa", None),
            ("engineer-fallback", "engineer", "default", "finish", None),
            ("accepted", "qa", "default", "finish", None),
            ("rework", "qa", "fail", "engineer", Some(3)),
        ]
        .map(|(id, from, port, to, limit)| WorkflowEdge {
            edge_id: id.into(),
            from_node: from.into(),
            from_port: port.into(),
            to_node: to.into(),
            max_traversals: limit,
            on_exhausted: limit.map(|_| "escalate".into()),
        }),
    );
    workflow
}

fn start_rework_workflow(path: &Path) -> Db {
    let db = Db::open(path).unwrap();
    db.create_workflow_definition(DEF_ID, "Test workflow", "", &rework_draft())
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    let started = start(&db, RUN_ID, 1).unwrap();
    db.apply_workflow_event(started, 20).unwrap();
    begin_attempt(&db, "original", 1, 30);
    let completed = completion(&db, "original", 1, "ok");
    db.apply_workflow_event(completed, 40).unwrap();
    db
}

fn begin_attempt(db: &Db, node_key: &str, attempt: i64, now: i64) {
    let ready = events(db).pop().unwrap();
    assert_eq!(ready.kind, "node.ready");
    assert_eq!(
        serde_json::from_str::<Value>(&ready.payload_json).unwrap(),
        json!({"node_key":node_key,"branch_id":"main","attempt":attempt})
    );
    assert_eq!(
        db.apply_workflow_event(ready.id, now).unwrap(),
        WorkflowEventApplication::Applied
    );
}

fn completion(db: &Db, node_key: &str, attempt: i64, port: &str) -> i64 {
    enqueue(
        db,
        "node.completed",
        &format!("fixture:completed:{node_key}:{attempt}:{port}"),
        &json!({
            "node_key":node_key,"branch_id":"main","attempt":attempt,"port":port,
            "output":{"attempt":attempt}
        }),
    )
}

#[test]
fn exact_route_precedes_default_and_default_only_accepts_declared_ports() {
    let temp = tempfile::tempdir().unwrap();
    let db = start_rework_workflow(&temp.path().join("db"));
    begin_attempt(&db, "engineer", 1, 50);
    let before = db.list_node_runs(RUN_ID).unwrap();
    let traversals = db.list_edge_traversals(RUN_ID).unwrap();
    for port in ["", "OK", "default", "unknown"] {
        let invalid = completion(&db, "engineer", 1, port);
        let event_count = events(&db).len();
        assert!(matches!(
            db.apply_workflow_event(invalid, 60),
            Err(WorkflowRunError::InvalidOutputPort)
        ));
        assert_eq!(db.list_node_runs(RUN_ID).unwrap(), before);
        assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), traversals);
        assert_eq!(events(&db).len(), event_count);
    }

    let engineered = completion(&db, "engineer", 1, "ok");
    db.apply_workflow_event(engineered, 70).unwrap();
    begin_attempt(&db, "qa", 1, 80);

    let accepted = completion(&db, "qa", 1, "ok");
    db.apply_workflow_event(accepted, 90).unwrap();
    begin_attempt(&db, "finish", 1, 100);
    let traversals = db.list_edge_traversals(RUN_ID).unwrap();
    assert_eq!(
        traversals
            .iter()
            .map(|edge| edge.edge_id.as_str())
            .collect::<Vec<_>>(),
        ["accepted", "begin", "engineered"]
    );
}

#[test]
fn declared_failure_routes_and_exhausts_only_after_three_traversals() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let mut db = start_rework_workflow(&path);
    let latest = db
        .edit_workflow_definition(DEF_ID, 1, &draft("replacement"))
        .unwrap();
    db.publish_workflow_definition(DEF_ID, latest.version, &BTreeSet::new())
        .unwrap();
    db.archive_workflow_definition(DEF_ID, 1).unwrap();

    for attempt in 1..=4 {
        let now = 50 + attempt * 10;
        begin_attempt(&db, "engineer", attempt, now);
        let done = completion(&db, "engineer", attempt, "ok");
        db.apply_workflow_event(done, now + 1).unwrap();
        begin_attempt(&db, "qa", attempt, now + 2);
        let failed = enqueue(
            &db,
            "node.failed",
            &format!("fixture:qa-failed:{attempt}"),
            &json!({"node_key":"qa","branch_id":"main","attempt":attempt,"error":"rework"}),
        );
        db.apply_workflow_event(failed, now + 3).unwrap();

        let traversals = db.list_edge_traversals(RUN_ID).unwrap();
        let rework = traversals
            .iter()
            .find(|edge| edge.edge_id == "rework")
            .unwrap();
        assert_eq!(rework.count, attempt.min(3));
        assert_eq!(rework.branch_id, "main");
        assert_eq!(rework.def_version, 1);
        let event_count = events(&db).len();
        drop(db);
        db = Db::open(&path).unwrap();
        assert_eq!(
            db.apply_workflow_event(failed, now + 4).unwrap(),
            WorkflowEventApplication::Unchanged
        );
        assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), traversals);
        assert_eq!(events(&db).len(), event_count);
    }

    let nodes = db.list_node_runs(RUN_ID).unwrap();
    for attempt in 1..=4 {
        let qa = nodes
            .iter()
            .find(|node| node.node_key == "qa" && node.attempt == attempt)
            .unwrap();
        assert_eq!(qa.status, NodeRunStatus::Failed);
        assert_eq!(qa.finished_at, Some(53 + attempt * 10));
        assert_eq!(qa.error.as_deref(), Some("rework"));
    }
    assert_eq!(
        nodes
            .iter()
            .filter(|node| node.node_key == "engineer")
            .count(),
        4
    );
    assert!(!nodes.iter().any(|node| node.node_key == "finish"));
    begin_attempt(&db, "escalate", 1, 100);
    let escalated = completion(&db, "escalate", 1, "");

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_escalation BEFORE INSERT ON events
         WHEN NEW.kind = 'run.escalated' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    assert!(db.apply_workflow_event(escalated, 110).is_err());
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Running
    );
    assert_eq!(
        db.list_node_runs(RUN_ID)
            .unwrap()
            .iter()
            .find(|node| node.node_key == "escalate")
            .unwrap()
            .status,
        NodeRunStatus::Running
    );
    conn.execute_batch("DROP TRIGGER reject_escalation")
        .unwrap();

    db.apply_workflow_event(escalated, 120).unwrap();
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Escalated);
    assert_eq!(run.finished_at, Some(120));
    assert_eq!(
        db.apply_workflow_event(escalated, 130).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    let notices = events(&db)
        .into_iter()
        .filter(|event| event.kind == "run.escalated")
        .collect::<Vec<_>>();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&notices[0].payload_json).unwrap(),
        json!({"node_key":"escalate","branch_id":"main","attempt":1})
    );
}

#[test]
fn routed_readiness_failure_rolls_back_settlement_count_and_next_attempt() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = start_rework_workflow(&path);
    begin_attempt(&db, "engineer", 1, 50);
    let completed = completion(&db, "engineer", 1, "ok");
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    let attempts = db.list_node_runs(RUN_ID).unwrap();
    let traversals = db.list_edge_traversals(RUN_ID).unwrap();
    let before = events(&db).len();

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_routed_ready BEFORE INSERT ON events
         WHEN NEW.kind = 'node.ready' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    assert!(db.apply_workflow_event(completed, 60).is_err());
    assert_eq!(db.get_run(RUN_ID).unwrap().unwrap(), run);
    assert_eq!(db.list_node_runs(RUN_ID).unwrap(), attempts);
    assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), traversals);
    assert_eq!(events(&db).len(), before);
    conn.execute_batch("DROP TRIGGER reject_routed_ready")
        .unwrap();

    assert_eq!(
        db.apply_workflow_event(completed, 70).unwrap(),
        WorkflowEventApplication::Applied
    );
    assert_eq!(
        db.list_edge_traversals(RUN_ID).unwrap().len(),
        traversals.len() + 1
    );
    assert_eq!(db.list_node_runs(RUN_ID).unwrap().len(), attempts.len() + 1);
    assert_eq!(events(&db).len(), before + 1);
    begin_attempt(&db, "qa", 1, 80);
}

#[path = "t03_runner/branches.rs"]
mod branches;

#[path = "t03_runner/rejoin.rs"]
mod rejoin;

#[path = "t03_runner/cancel.rs"]
mod cancel;

#[path = "t03_runner/controls.rs"]
mod controls;

#[path = "t03_runner/legacy_controls.rs"]
mod legacy_controls;

#[path = "t03_runner/execution.rs"]
mod execution;

#[path = "t03_runner/execution_branches.rs"]
mod execution_branches;

#[path = "t03_runner/budget.rs"]
mod budget;

#[cfg(unix)]
#[path = "t03_runner/daemon.rs"]
mod daemon;
