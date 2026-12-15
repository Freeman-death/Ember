use super::*;

fn with_limits(db: &Db, settings: Value) -> Result<i64, WorkflowRunError> {
    db.start_workflow_run(
        &NewWorkflowRun {
            run_id: RUN_ID,
            def_id: DEF_ID,
            def_version: 1,
            mode: RunMode::Auto,
            title: "Budget",
            input: &json!({}),
            settings: &settings,
            created_by: "fixture",
        },
        10,
    )
}

#[test]
fn budget_limit_pauses_run() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = fresh_db(&path);
    let start = with_limits(&db, json!({"max_cost_usd": 0.75})).unwrap();
    db.apply_workflow_event(start, 11).unwrap();
    assert_eq!(db.get_run(RUN_ID).unwrap().unwrap().cost_usd, None);
    let ready = events(&db)[1].id;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "UPDATE node_runs SET thread_id='child';
         INSERT INTO message_usage(thread_id,ord,input_tokens,output_tokens,cost_usd,created_at)
         VALUES ('child',1,10,2,0.25,11),('child',2,NULL,3,0.50,12),
                ('child',3,2,NULL,NULL,12),('other',1,99,99,9,12);",
        )
        .unwrap();
    db.apply_workflow_event(ready, 13).unwrap();
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Paused);
    assert_eq!(run.cost_usd, Some(0.75));
    assert_eq!(run.tokens, 17);
    assert_eq!(
        db.list_node_runs(RUN_ID).unwrap()[0].status,
        NodeRunStatus::Ready
    );
    let resume = enqueue(&db, "user.command", "resume", &json!({"command":"resume"}));
    db.apply_workflow_event(resume, 14).unwrap();
    db.apply_workflow_event(resume, 15).unwrap();
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Paused
    );
    assert_eq!(
        events(&db)
            .iter()
            .filter(|e| e.kind == "run.budget_paused")
            .count(),
        2
    );
}

#[test]
fn malformed_limits_rejected_before_enqueue() {
    let temp = tempfile::tempdir().unwrap();
    let db = fresh_db(&temp.path().join("db"));
    for settings in [
        json!({"max_cost_usd":-1}),
        json!({"max_wall_clock":"1"}),
        json!({"max_wall_clock":0.5}),
    ] {
        assert!(with_limits(&db, settings).is_err());
    }
    assert!(events(&db).is_empty());
}

#[test]
fn idle_run_obeys_pinned_wall_clock_and_notifies_once() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = Db::open(&path).unwrap();
    let mut flow = draft("original");
    flow.settings = json!({"max_wall_clock": 5});
    db.create_workflow_definition(DEF_ID, "Budget", "", &flow)
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    let start = with_limits(&db, json!({})).unwrap();
    db.apply_workflow_event(start, 11).unwrap();
    db.refresh_workflow_budgets(14).unwrap();
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::Running
    );
    db.refresh_workflow_budgets(15).unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    db.refresh_workflow_budgets(16).unwrap();
    let run = db.get_run(RUN_ID).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Paused);
    assert_eq!(run.updated_at, 15);
    let notices = events(&db)
        .into_iter()
        .filter(|e| e.kind == "run.budget_paused")
        .collect::<Vec<_>>();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&notices[0].payload_json).unwrap()["reason"],
        "max_wall_clock"
    );
}

#[test]
fn malformed_legacy_budget_does_not_starve_idle_runs() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = fresh_db(&path);
    let first = start(&db, "bad", 1).unwrap();
    db.apply_workflow_event(first, 11).unwrap();
    let good = with_limits(&db, json!({"max_wall_clock": 5})).unwrap();
    db.apply_workflow_event(good, 11).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            r#"UPDATE runs SET settings_json='{"max_cost_usd":"invalid"}' WHERE run_id='bad'"#,
            [],
        )
        .unwrap();
    db.refresh_workflow_budgets(15).unwrap();
    for id in ["bad", RUN_ID] {
        assert_eq!(db.get_run(id).unwrap().unwrap().status, RunStatus::Paused);
    }
}

#[test]
fn command_replay_after_deadline_preserves_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let db = fresh_db(&temp.path().join("db"));
    let start = with_limits(&db, json!({"max_wall_clock": 5})).unwrap();
    db.apply_workflow_event(start, 11).unwrap();
    let mode = enqueue(
        &db,
        "user.command",
        "step",
        &json!({"command":"mode","mode":"step"}),
    );
    db.apply_workflow_event(mode, 12).unwrap();
    let before = events(&db);
    assert_eq!(
        db.apply_workflow_event(mode, 15).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(events(&db), before);
}
