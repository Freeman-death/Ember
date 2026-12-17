use super::*;
use ember::store::runs::RunStatus;

fn draft(cap: Option<i64>) -> WorkflowDraft {
    let mut draft = flow(&json!({"command":"true"}));
    let graph = &mut draft.graph;
    graph.nodes[1].config = NodeConfig::parse(
        "check",
        "gate",
        r#"{"prompt":"Approve?","requires":["review_pass"]}"#,
    )
    .unwrap();
    graph.nodes[3].config = NodeConfig::parse("bad", "end", r#"{"outcome":"escalated"}"#).unwrap();
    graph.edges[1].from_port = "approved".into();
    let retry = &mut graph.edges[2];
    retry.from_port = "rejected".into();
    retry.to_node = "check".into();
    retry.max_traversals = cap;
    retry.on_exhausted = Some("bad".into());
    draft
}

async fn exercise(cap: Option<i64>, limit: i64) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("src")).unwrap();
    let db = open(root);
    db.create_workflow_definition("flow", "Review", "", &draft(cap))
        .unwrap();
    db.publish_workflow_definition("flow", 1, &Default::default())
        .unwrap();
    let id = db
        .start_workflow_run(
            &NewWorkflowRun {
                run_id: KEY.run_id,
                def_id: "flow",
                def_version: 1,
                mode: RunMode::Auto,
                title: "bounded",
                input: &json!({}),
                settings: &json!({}),
                created_by: "test",
            },
            1,
        )
        .unwrap();
    db.apply_workflow_event(id, 2).unwrap();
    db.apply_workflow_event(last(&db).id, 3).unwrap();
    execute(
        &db,
        Attempt {
            node_key: "start",
            ..KEY
        },
    )
    .await;
    db.apply_workflow_event(last(&db).id, 5).unwrap();
    drop(db);
    for attempt in 1..=limit + 1 {
        let db = open(root);
        db.apply_workflow_event(last(&db).id, 6).unwrap();
        execute(&db, Attempt { attempt, ..KEY }).await;
        let result = last(&db);
        assert_eq!(
            serde_json::from_str::<Value>(&result.payload_json).unwrap()["port"],
            "rejected"
        );
        db.apply_workflow_event(result.id, 8).unwrap();
        assert_eq!(
            db.apply_workflow_event(result.id, 9).unwrap(),
            WorkflowEventApplication::Unchanged
        );
        let counters = db.list_edge_traversals(KEY.run_id).unwrap();
        assert_eq!(
            counters
                .iter()
                .find(|e| e.edge_id == "check-fail")
                .unwrap()
                .count,
            attempt.min(limit)
        );
    }
    let db = open(root);
    db.apply_workflow_event(last(&db).id, 10).unwrap();
    execute(
        &db,
        Attempt {
            node_key: "bad",
            ..KEY
        },
    )
    .await;
    db.apply_workflow_event(last(&db).id, 12).unwrap();
    assert_eq!(
        db.get_run(KEY.run_id).unwrap().unwrap().status,
        RunStatus::Escalated
    );
    assert_eq!(last(&db).kind, "run.escalated");
}

#[tokio::test]
async fn rework_guard_is_shared_with_runner() {
    if std::env::var_os("EMBER_T046_CHILD").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::rework::rework_guard_is_shared_with_runner",
            ])
            .env("EMBER_WORKFLOW_MAX_REWORK_ATTEMPTS", "2")
            .env("EMBER_T046_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return;
    }
    exercise(Some(1), 1).await;
    exercise(None, 2).await;
}

#[test]
fn draft_validation_accepts_default_rework_guard() {
    struct Roles;
    impl ember::workflow::validate::RoleCatalog for Roles {
        fn contains_role(&self, _: &str) -> bool {
            false
        }
    }
    ember::workflow::validate::validate(&draft(None).graph, &Roles).unwrap();
}
