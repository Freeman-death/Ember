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

fn failure_flow(review: bool) -> WorkflowDraft {
    let mut draft = flow(&json!({"command":"exit 7","evidence":"test"}));
    let graph = &mut draft.graph;
    let agent = |key: &str, role: &str, brief: &str, snapshot: bool| {
        let mut config = json!({"role":role,"brief_template":brief});
        if snapshot {
            config["snapshot"] = json!({"source":"project"});
        }
        NodeConfig::parse(key, "agent", &config.to_string()).unwrap()
    };
    if review {
        graph.nodes[1].config = agent("check", "reviewer", "T05_REVIEW_FAIL", false);
    }
    graph.nodes[3].config = NodeConfig::parse("bad", "end", r#"{"outcome":"escalated"}"#).unwrap();
    graph.edges[0].to_node = "produce".into();
    let retry = &mut graph.edges[2];
    retry.to_node = "check".into();
    retry.max_traversals = Some(1);
    retry.on_exhausted = Some("notify".into());
    for (name, config, target, port) in [
        (
            "produce",
            agent("produce", "engineer", "T05_COMPLETE", true),
            "check",
            "default",
        ),
        (
            "notify",
            NodeConfig::parse("notify", "notify", r#"{"message":"Rework exhausted"}"#).unwrap(),
            "bad",
            "ok",
        ),
    ] {
        graph.nodes.push(WorkflowNode {
            node_key: name.into(),
            label: name.into(),
            config,
            break_before: false,
            pos_x: None,
            pos_y: None,
        });
        graph.edges.push(WorkflowEdge {
            edge_id: format!("{name}-next"),
            from_node: name.into(),
            from_port: port.into(),
            to_node: target.into(),
            max_traversals: None,
            on_exhausted: None,
        });
    }
    draft
}

async fn drive(root: &Path, key: Attempt<'_>, agent: bool, port: &str) {
    let db = open(root);
    let ready = last(&db);
    assert_eq!(ready.kind, "node.ready");
    db.apply_workflow_event(ready.id, ember::store::now_unix())
        .unwrap();
    db.execute_workflow_node(
        key.run_id,
        key.node_key,
        key.branch_id,
        key.attempt,
        ember::store::now_unix(),
    )
    .await
    .unwrap();
    let result = if agent {
        super::gates::reviewer::run_agent(root, &db).await
    } else {
        last(&db)
    };
    assert_eq!(result.kind, "node.completed", "{result:?}");
    let payload: Value = serde_json::from_str(&result.payload_json).unwrap();
    assert_eq!(payload["port"], port);
    db.apply_workflow_event(result.id, ember::store::now_unix())
        .unwrap();
    assert_eq!(
        db.apply_workflow_event(result.id, ember::store::now_unix())
            .unwrap(),
        WorkflowEventApplication::Unchanged
    );
}

async fn failed_attempts(review: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("src/project")).unwrap();
    fs::write(root.join("src/project/artifact"), "candidate").unwrap();
    let db = open(root);
    db.create_workflow_definition("flow", "Failures", "", &failure_flow(review))
        .unwrap();
    db.publish_workflow_definition(
        "flow",
        1,
        &std::collections::BTreeSet::from(["engineer".into(), "reviewer".into()]),
    )
    .unwrap();
    let id = db
        .start_workflow_run(
            &NewWorkflowRun {
                run_id: KEY.run_id,
                def_id: "flow",
                def_version: 1,
                mode: RunMode::Auto,
                title: "failure",
                input: &json!({}),
                settings: &json!({}),
                created_by: "test",
            },
            1,
        )
        .unwrap();
    db.apply_workflow_event(id, 2).unwrap();
    let key = |node_key: &'static str| Attempt { node_key, ..KEY };
    drive(root, key("start"), false, "ok").await;
    drive(root, key("produce"), true, "ok").await;
    let artifact = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
    assert_eq!(artifact.role.as_deref(), Some("engineer"));
    for attempt in 1..=2 {
        drive(root, Attempt { attempt, ..KEY }, review, "fail").await;
    }
    drive(root, key("notify"), false, "ok").await;
    drive(root, key("bad"), false, "").await;
    let rows = db.list_node_runs(KEY.run_id).unwrap();
    let evidence = db.list_workflow_evidence(KEY.run_id).unwrap();
    assert_eq!(evidence.len(), 2);
    for attempt in 1..=2 {
        let row = rows
            .iter()
            .find(|n| n.node_key == "check" && n.attempt == attempt)
            .unwrap();
        let ev = &evidence[(attempt - 1) as usize];
        assert_eq!(ev.revision_hash, artifact.revision.hash);
        assert_eq!(ev.status, "fail");
        if review {
            assert_eq!(ev.kind, "review");
            let conn = rusqlite::Connection::open(root.join("db")).unwrap();
            let role: String = conn
                .query_row(
                    "SELECT role FROM workflow_evidence
                 WHERE id=?1 AND attempt=?2 AND node_key='check' AND run_id=?3",
                    rusqlite::params![ev.id, attempt, KEY.run_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(role, "reviewer");
            assert_eq!(row.thread_id.as_deref(), Some(ev.actor.as_str()));
        } else {
            assert_eq!(ev.kind, "test");
            assert_eq!(ev.exit_code, Some(7));
            assert_eq!(ev.log_path, Some(format!("runs/run1/check/{attempt}.log")));
        }
    }
    assert_eq!(
        db.get_run(KEY.run_id).unwrap().unwrap().status,
        RunStatus::Escalated
    );
    let events = db.list_events(Some(KEY.run_id), 100).unwrap();
    for kind in ["node.notify_audit", "run.escalated"] {
        assert_eq!(events.iter().filter(|e| e.kind == kind).count(), 1);
    }
}

#[tokio::test]
async fn failed_test_retries_then_notifies_and_escalates() {
    failed_attempts(false).await;
}

#[tokio::test]
async fn failed_reviewer_retries_then_notifies_and_escalates() {
    failed_attempts(true).await;
}
