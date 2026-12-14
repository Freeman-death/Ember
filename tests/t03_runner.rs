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
    let node = &db.list_node_runs(RUN_ID).unwrap()[0];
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
