use super::branches::{before_fan, foreach};
use super::*;

fn checks(wait: &str, held: bool) -> WorkflowDraft {
    let mut flow = foreach("{{run.input.tasks}}");
    for node in &mut flow.graph.nodes {
        let (kind, cfg) = match node.node_key.as_str() {
            "work" => ("notify", json!({"message":"item"})),
            "join" => ("join", json!({"wait_for":{"mode":wait}})),
            _ => continue,
        };
        node.config = NodeConfig::parse(&node.node_key, kind, &cfg.to_string()).unwrap();
    }
    flow.graph
        .edges
        .iter_mut()
        .find(|e| e.from_node == "work")
        .unwrap()
        .to_node = "local".into();
    for (key, target, source) in [("local", "parent", "work"), ("parent", "join", "original")] {
        let config = json!({"expression":{"op":"==","left":format!("{{{{nodes.{source}.output.flag}}}}"),"right":true}});
        flow.graph.nodes.push(WorkflowNode {
            node_key: key.into(),
            label: key.into(),
            config: NodeConfig::parse(key, "condition", &config.to_string()).unwrap(),
            break_before: held && key == "parent",
            pos_x: None,
            pos_y: None,
        });
        flow.graph.edges.push(WorkflowEdge {
            edge_id: format!("{key}-out"),
            from_node: key.into(),
            from_port: "default".into(),
            to_node: target.into(),
            max_traversals: None,
            on_exhausted: None,
        });
    }
    flow
}

fn running(db: &Db, key: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for e in events(db).iter().filter(|e| e.kind == "node.ready") {
        let a: Value = serde_json::from_str(&e.payload_json).unwrap();
        if a["node_key"] == key {
            db.apply_workflow_event(e.id, 60).unwrap();
            ids.push(a["branch_id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(ids.len(), 2);
    ids
}

async fn settle(db: &Db, key: &str, branch: &str) -> Value {
    assert_eq!(
        db.execute_workflow_node(RUN_ID, key, branch, 1, 70)
            .await
            .unwrap(),
        WorkflowEventApplication::Applied
    );
    let e = events(db).pop().unwrap();
    assert_eq!(e.kind, "node.completed");
    let v: Value = serde_json::from_str(&e.payload_json).unwrap();
    assert_eq!(v["branch_id"], branch);
    db.apply_workflow_event(e.id, 80).unwrap();
    v["output"].clone()
}

fn fork(path: &Path, wait: &str, held: bool) -> Db {
    let db = before_fan(
        path,
        &checks(wait, held),
        &json!({"tasks":[{"flag":true},{"flag":false}]}),
        &json!({"flag":true}),
        &json!({}),
    );
    begin_attempt(&db, "fan", 1, 50);
    db
}

#[tokio::test]
async fn conditions_read_only_their_own_branch_and_parent_while_siblings_wait() {
    let temp = tempfile::tempdir().unwrap();
    let db = fork(&temp.path().join("db"), "all", true);
    let ids = running(&db, "work");
    for id in &ids {
        settle(&db, "work", id).await;
    }
    assert_eq!(running(&db, "local"), ids);
    assert_eq!(settle(&db, "local", &ids[0]).await, json!(true));
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::WaitingInput
    );
    assert_eq!(settle(&db, "local", &ids[1]).await, json!(false));
    for id in ids {
        let cmd = enqueue(
            &db,
            "user.command",
            &format!("continue-{id}"),
            &json!({"command":"continue","node_key":"parent","branch_id":id}),
        );
        db.apply_workflow_event(cmd, 90).unwrap();
        assert_eq!(settle(&db, "parent", &id).await, json!(true));
    }
}

#[tokio::test]
async fn join_any_loser_cannot_execute_while_cancellation_is_pending() {
    let temp = tempfile::tempdir().unwrap();
    let db = fork(&temp.path().join("db"), "any", false);
    let ids = running(&db, "work");
    for id in &ids {
        settle(&db, "work", id).await;
    }
    running(&db, "local");
    for id in &ids {
        settle(&db, "local", id).await;
    }
    running(&db, "parent");
    settle(&db, "parent", &ids[0]).await;
    let before = events(&db);
    assert!(before.iter().any(|e| e.kind == "node.cancel_requested"));
    assert!(matches!(
        db.execute_workflow_node(RUN_ID, "parent", &ids[1], 1, 90)
            .await,
        Err(WorkflowRunError::InvalidTransition)
    ));
    assert_eq!(events(&db), before);
}

#[tokio::test]
async fn foreach_and_join_snapshots_publish_once_before_progressing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/file"), "one").unwrap();
    let mut flow = foreach("{{run.input.tasks}}");
    for node in &mut flow.graph.nodes {
        let (kind, cfg) = match node.node_key.as_str() {
            "fan" => (
                "foreach",
                json!({"items":"{{run.input.tasks}}","snapshot":{"source":"."}}),
            ),
            "join" => (
                "join",
                json!({"wait_for":{"mode":"all"},"snapshot":{"source":"."}}),
            ),
            _ => continue,
        };
        node.config = NodeConfig::parse(&node.node_key, kind, &cfg.to_string()).unwrap();
    }
    let db = before_fan(
        &root.join("db"),
        &flow,
        &json!({"tasks":[]}),
        &json!({}),
        &json!({}),
    )
    .with_command_workspace(&root.join("src"), root)
    .unwrap();
    for (generation, key) in [(1, "fan"), (2, "join")] {
        begin_attempt(&db, key, 1, 50);
        settle(&db, key, "main").await;
        let artifact = ember::workflow::graph::current_artifact(&db, RUN_ID)
            .unwrap()
            .unwrap();
        assert_eq!(artifact.node_key, key);
        assert_eq!(artifact.revision.generation, generation);
        assert_eq!(
            db.execute_workflow_node(RUN_ID, key, "main", 1, 90)
                .await
                .unwrap(),
            WorkflowEventApplication::Unchanged
        );
    }
    begin_attempt(&db, "finish", 1, 100);
}
