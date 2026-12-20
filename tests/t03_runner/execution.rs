use super::*;

async fn execute(
    db: &Db,
    node: &str,
    n: i64,
) -> Result<WorkflowEventApplication, WorkflowRunError> {
    db.execute_workflow_node(RUN_ID, node, "main", n, 50).await
}

#[tokio::test]
async fn start_execution_survives_reopen_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = fresh_db(&path);
    let started = start(&db, RUN_ID, 1).unwrap();
    db.apply_workflow_event(started, 20).unwrap();
    assert!(matches!(
        execute(&db, "original", 1).await,
        Err(WorkflowRunError::InvalidTransition)
    ));
    begin_attempt(&db, "original", 1, 30);
    assert_eq!(
        execute(&db, "original", 1).await.unwrap(),
        WorkflowEventApplication::Applied
    );
    let queue = events(&db);
    assert_eq!(queue.len(), 3);
    let event = &queue[2];
    assert_eq!(event.kind, "node.completed");
    assert_eq!(event.status, "pending");
    assert_eq!(
        serde_json::from_str::<Value>(&event.payload_json).unwrap(),
        json!({"node_key":"original","branch_id":"main","attempt":1,"port":"ok","output":{"file":"example"}})
    );
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(
        execute(&db, "original", 1).await.unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(events(&db), queue);
    db.apply_workflow_event(event.id, 60).unwrap();
    assert_eq!(
        execute(&db, "original", 1).await.unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(events(&db).len(), 4);
}

fn add(flow: &mut WorkflowDraft, key: &str, kind: &str, config: &Value) {
    flow.graph.nodes.push(WorkflowNode {
        node_key: key.into(),
        label: key.into(),
        config: NodeConfig::parse(key, kind, &config.to_string()).unwrap(),
        break_before: false,
        pos_x: None,
        pos_y: None,
    });
}

fn route(flow: &mut WorkflowDraft, from: &str, port: &str, to: &str) {
    flow.graph.edges.push(WorkflowEdge {
        edge_id: format!("{from}-{port}"),
        from_node: from.into(),
        from_port: port.into(),
        to_node: to.into(),
        max_traversals: None,
        on_exhausted: None,
    });
}

fn open(path: &Path, flow: &WorkflowDraft) -> Db {
    let db = Db::open(path).unwrap();
    db.create_workflow_definition(DEF_ID, "Executors", "", flow)
        .unwrap();
    db.publish_workflow_definition(
        DEF_ID,
        1,
        &BTreeSet::from([
            "developer".to_owned(),
            "architect".to_owned(),
            "engineer".to_owned(),
        ]),
    )
    .unwrap();
    let started = start(&db, RUN_ID, 1).unwrap();
    db.apply_workflow_event(started, 20).unwrap();
    db
}

async fn complete(db: &Db, key: &str, port: &str, output: &Value) {
    begin_attempt(db, key, 1, 30);
    let before = events(db).len();
    assert_eq!(
        execute(db, key, 1).await.unwrap(),
        WorkflowEventApplication::Applied
    );
    let queue = events(db);
    let created = &queue[before..];
    assert_eq!(created.len(), if key == "notify" { 2 } else { 1 });
    let event = created.iter().find(|e| e.kind == "node.completed").unwrap();
    let payload: Value = serde_json::from_str(&event.payload_json).unwrap();
    assert_eq!(payload["port"], port);
    assert_eq!(&payload["output"], output);
    assert_eq!(
        execute(db, key, 1).await.unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(events(db), queue);
    db.apply_workflow_event(event.id, 60).unwrap();
}

fn conditional() -> WorkflowDraft {
    let mut flow = draft("original");
    flow.graph.edges[0].to_node = "check".into();
    add(
        &mut flow,
        "check",
        "condition",
        &json!({"expression":{"op":"==","left":"{{nodes.original.output.file}}","right":"example"}}),
    );
    add(
        &mut flow,
        "notify",
        "notify",
        &json!({"message":"sensitive-42 {{run.input.file}}"}),
    );
    route(&mut flow, "check", "true", "notify");
    route(&mut flow, "check", "false", "finish");
    route(&mut flow, "notify", "ok", "finish");
    flow
}

#[tokio::test]
async fn real_executors_route_and_record_only_audit_identity() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db"), &conditional());
    complete(&db, "original", "ok", &json!({"file":"example"})).await;
    complete(&db, "check", "true", &json!(true)).await;
    complete(&db, "notify", "ok", &json!(true)).await;
    complete(&db, "finish", "", &json!(true)).await;
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Succeeded
    );
    let queue = events(&db);
    assert_eq!(queue.len(), 10);
    let audit = queue
        .iter()
        .find(|e| e.kind == "node.notify_audit")
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&audit.payload_json).unwrap(),
        json!({"node_key":"notify","attempt":1,"branch_id":"main"})
    );
    assert!(
        queue
            .iter()
            .all(|e| !e.payload_json.contains("sensitive-42")
                && !e.dedup_key.contains("sensitive-42"))
    );
}

#[tokio::test]
async fn notification_audit_and_completion_rollback_together() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = open(&path, &conditional());
    complete(&db, "original", "ok", &json!({"file":"example"})).await;
    complete(&db, "check", "true", &json!(true)).await;
    begin_attempt(&db, "notify", 1, 70);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let before = events(&db);
    let nodes = db.list_node_runs(RUN_ID).unwrap();
    for kind in ["node.completed", "node.notify_audit"] {
        conn.execute_batch(&format!("CREATE TRIGGER reject_event BEFORE INSERT ON events WHEN NEW.kind='{kind}' BEGIN SELECT RAISE(ABORT,'injected'); END;")).unwrap();
        assert!(execute(&db, "notify", 1).await.is_err());
        assert_eq!(events(&db), before);
        assert_eq!(db.list_node_runs(RUN_ID).unwrap(), nodes);
        conn.execute_batch("DROP TRIGGER reject_event").unwrap();
    }
    assert_eq!(
        execute(&db, "notify", 1).await.unwrap(),
        WorkflowEventApplication::Applied
    );
    assert_eq!(events(&db).len(), before.len() + 2);
}

#[tokio::test]
async fn unsupported_nodes_fail_without_side_effects_or_configuration_leaks() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("sensitive-42");
    for (kind, cfg) in [
        (
            "command",
            json!({"command":format!("touch '{}'",marker.display())}),
        ),
        (
            "agent",
            json!({"role":"developer","brief_template":"sensitive-42"}),
        ),
        ("gate", json!({"prompt":"sensitive-42"})),
    ] {
        let mut flow = draft("original");
        flow.graph.edges[0].to_node = "unsupported".into();
        add(&mut flow, "unsupported", kind, &cfg);
        route(&mut flow, "unsupported", "default", "finish");
        let db = open(&dir.path().join(kind), &flow);
        complete(&db, "original", "ok", &json!({"file":"example"})).await;
        begin_attempt(&db, "unsupported", 1, 70);
        let before = events(&db).len();
        assert_eq!(
            execute(&db, "unsupported", 1).await.unwrap(),
            WorkflowEventApplication::Applied
        );
        assert!(!marker.exists());
        assert_eq!(
            execute(&db, "unsupported", 1).await.unwrap(),
            WorkflowEventApplication::Unchanged
        );
        let queue = events(&db);
        assert_eq!(queue.len(), before + 1);
        let failed = &queue[before];
        assert_eq!(failed.kind, "node.failed");
        let payload: Value = serde_json::from_str(&failed.payload_json).unwrap();
        assert!(!payload["error"].as_str().unwrap().is_empty());
        assert!(!failed.payload_json.contains("sensitive-42"));
        assert!(!failed.dedup_key.contains("sensitive-42"));
        db.apply_workflow_event(failed.id, 90).unwrap();
        let nodes = db.list_node_runs(RUN_ID).unwrap();
        let row = nodes.iter().find(|n| n.node_key == "unsupported").unwrap();
        assert_eq!(row.status, NodeRunStatus::Failed);
        assert!(row.thread_id.is_none());
        if kind == "gate" {
            assert_eq!(
                db.get_run(RUN_ID).unwrap().unwrap().status,
                RunStatus::Failed
            );
        }
    }
}

#[tokio::test]
async fn conflicting_result_is_not_acknowledged_as_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = open(&path, &conditional());
    begin_attempt(&db, "original", 1, 30);
    execute(&db, "original", 1).await.unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE events SET payload_json='{}' WHERE kind='node.completed'",
        [],
    )
    .unwrap();
    assert!(matches!(
        execute(&db, "original", 1).await,
        Err(WorkflowRunError::EventNotInserted)
    ));
}

#[tokio::test]
async fn controls_gate_execution_and_reruns_have_independent_results() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db"), &conditional());
    let command = |key: &str, payload: Value| {
        let id = enqueue(&db, "user.command", key, &payload);
        db.apply_workflow_event(id, 40).unwrap();
    };
    command("step", json!({"command":"mode","mode":"step"}));
    assert!(matches!(
        execute(&db, "original", 1).await,
        Err(WorkflowRunError::InvalidTransition)
    ));
    command("continue", json!({"command":"continue"}));
    command("pause", json!({"command":"pause"}));
    assert!(matches!(
        execute(&db, "original", 1).await,
        Err(WorkflowRunError::InvalidTransition)
    ));
    command("resume", json!({"command":"resume"}));
    execute(&db, "original", 1).await.unwrap();
    let first = events(&db).pop().unwrap();
    db.apply_workflow_event(first.id, 60).unwrap();
    command("rerun", json!({"command":"rerun","node_key":"original"}));
    execute(&db, "original", 2).await.unwrap();
    let second = events(&db).pop().unwrap();
    assert_eq!(second.kind, "node.completed");
    assert_ne!(first.dedup_key, second.dedup_key);
    assert_eq!(
        serde_json::from_str::<Value>(&second.payload_json).unwrap()["attempt"],
        2
    );
    db.apply_workflow_event(second.id, 65).unwrap();
    command("check", json!({"command":"continue"}));
    command("cancel", json!({"command":"cancel"}));
    let before = events(&db);
    assert!(matches!(
        execute(&db, "check", 2).await,
        Err(WorkflowRunError::InvalidTransition)
    ));
    assert_eq!(events(&db), before);
}

#[path = "agent_execution.rs"]
mod agent_execution;
