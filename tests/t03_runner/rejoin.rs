use super::*;

fn rejoin_draft() -> WorkflowDraft {
    let mut flow = draft("original");
    for (key, kind, config) in [
        ("fan", "split", "{}"),
        ("join", "join", r#"{"wait_for":{"mode":"all"}}"#),
        ("worker", "command", r#"{"command":"fixture"}"#),
    ] {
        flow.graph.nodes.push(WorkflowNode {
            node_key: key.into(),
            label: key.into(),
            config: NodeConfig::parse(key, kind, config).unwrap(),
            break_before: false,
            pos_x: None,
            pos_y: None,
        });
    }
    flow.graph.edges[0].to_node = "fan".into();
    for (from, port, to) in [
        ("fan", "a", "join"),
        ("fan", "b", "join"),
        ("join", "ok", "worker"),
        ("join", "fail", "finish"),
        ("worker", "ok", "join"),
        ("worker", "fail", "finish"),
    ] {
        let guarded = from == "worker" && port == "ok";
        flow.graph.edges.push(WorkflowEdge {
            edge_id: format!("{from}-{port}"),
            from_node: from.into(),
            from_port: port.into(),
            to_node: to.into(),
            max_traversals: guarded.then_some(1),
            on_exhausted: guarded.then(|| "finish".into()),
        });
    }
    flow
}

#[test]
fn worker_cannot_reuse_a_released_group_to_forge_a_second_join() {
    let temp = tempfile::tempdir().unwrap();
    let db = Db::open(&temp.path().join("db")).unwrap();
    db.create_workflow_definition(DEF_ID, "Rejoin", "", &rejoin_draft())
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    let started = start(&db, RUN_ID, 1).unwrap();
    db.apply_workflow_event(started, 20).unwrap();
    begin_attempt(&db, "original", 1, 30);
    db.apply_workflow_event(completion(&db, "original", 1, "ok"), 40)
        .unwrap();
    begin_attempt(&db, "fan", 1, 50);
    begin_attempt(&db, "join", 1, 60);
    begin_attempt(&db, "worker", 1, 70);

    let nodes = db.list_node_runs(RUN_ID).unwrap();
    let worker = nodes.iter().find(|n| n.node_key == "worker").unwrap();
    let mut forged: Value = serde_json::from_str(worker.input_json.as_deref().unwrap()).unwrap();
    assert!(forged["group_id"].is_i64());
    forged["branches"] = json!([]);
    let event = enqueue(
        &db,
        "node.completed",
        "fixture:forged-rejoin",
        &json!({"node_key":"worker","branch_id":"main","attempt":1,"port":"ok","output":forged}),
    );
    let run = db.get_run(RUN_ID).unwrap();
    let traversals = db.list_edge_traversals(RUN_ID).unwrap();
    let queue = events(&db);
    for now in [90, 100] {
        assert!(matches!(
            db.apply_workflow_event(event, now),
            Err(WorkflowRunError::InvalidPinnedGraph | WorkflowRunError::InvalidTransition)
        ));
        assert_eq!(db.list_node_runs(RUN_ID).unwrap(), nodes);
        assert_eq!(db.get_run(RUN_ID).unwrap(), run);
        assert_eq!(db.list_edge_traversals(RUN_ID).unwrap(), traversals);
        assert_eq!(events(&db), queue);
    }
}
