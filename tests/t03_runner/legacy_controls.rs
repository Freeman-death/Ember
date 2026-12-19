use super::*;

// Version 0010 persisted 'ready' and queued node.ready even when mode=step
// or break_before was set. Seed those rows without today's admission logic.
fn legacy_ready(path: &Path, mode: &str, breakpoint: bool) -> (Db, i64) {
    let db = Db::open(path).unwrap();
    let mut flow = draft("original");
    flow.graph.nodes[0].break_before = breakpoint;
    db.create_workflow_definition(DEF_ID, "Legacy controls", "", &flow)
        .unwrap();
    db.publish_workflow_definition(DEF_ID, 1, &BTreeSet::new())
        .unwrap();
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "INSERT INTO runs(run_id,def_id,def_version,mode,status,created_by,created_at,updated_at)
         VALUES(?1,?2,1,?3,'running','legacy',10,10)",
        [RUN_ID, DEF_ID, mode],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status)
         VALUES(?1,?2,1,'original','main',1,'ready')",
        [RUN_ID, DEF_ID],
    )
    .unwrap();
    drop(conn);
    let ready = enqueue(
        &db,
        "node.ready",
        "legacy-ready",
        &json!({"node_key":"original","branch_id":"main","attempt":1}),
    );
    drop(db);
    (Db::open(path).unwrap(), ready)
}

fn assert_held(db: &Db) {
    assert_eq!(
        db.get_run(RUN_ID).unwrap().unwrap().status,
        RunStatus::WaitingInput
    );
    let rows = db.list_node_runs(RUN_ID).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, NodeRunStatus::AwaitingContinue);
    assert_eq!(rows[0].started_at, None);
    assert_eq!(
        events(db)
            .iter()
            .filter(|e| e.kind == "node.awaiting_continue")
            .count(),
        1
    );
}

#[test]
fn legacy_ready_cannot_bypass_step_or_breakpoint_after_reopen() {
    for (mode, breakpoint) in [("step", false), ("auto", true), ("step", true)] {
        let dir = tempfile::tempdir().unwrap();
        let (db, ready) = legacy_ready(&dir.path().join("db"), mode, breakpoint);
        assert_eq!(
            db.apply_workflow_event(ready, 20).unwrap(),
            WorkflowEventApplication::Applied
        );
        assert_held(&db);
        assert_eq!(
            db.apply_workflow_event(ready, 30).unwrap(),
            WorkflowEventApplication::Unchanged
        );
        assert_held(&db);
        let release = enqueue(
            &db,
            "user.command",
            "release",
            &json!({"command":"continue"}),
        );
        db.apply_workflow_event(release, 40).unwrap();
        assert_eq!(
            db.list_node_runs(RUN_ID).unwrap()[0].status,
            NodeRunStatus::Running
        );
    }
}

#[test]
fn legacy_breakpoint_survives_mode_changes_before_readiness() {
    let dir = tempfile::tempdir().unwrap();
    let (db, ready) = legacy_ready(&dir.path().join("db"), "auto", true);
    for mode in ["step", "auto"] {
        let command = enqueue(
            &db,
            "user.command",
            mode,
            &json!({"command":"mode","mode":mode}),
        );
        db.apply_workflow_event(command, 20).unwrap();
        assert_held(&db);
    }
    assert_eq!(
        db.apply_workflow_event(ready, 30).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_held(&db);
}
