use super::*;

#[tokio::test]
async fn gate_snapshots_before_request_and_never_replaces_the_approved_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = project(root);
    let db = begin(
        root,
        json!({"snapshot":{"source":"project"}}),
        json!({"command":"true"}),
        json!({"prompt":"Approve?","snapshot":{"source":"project"}}),
    );
    advance(&db, START, "ok").await;
    let previous = revision(&db);
    advance(&db, KEY, "ok").await;
    fs::write(path.join("artifact"), "requested").unwrap();
    let (a, b) = tokio::join!(execute(&db, GATE), execute(&db, GATE));
    assert_ne!(a, b);
    let requested = revision(&db);
    assert_eq!(requested.generation, previous.generation + 1);
    assert_ne!(previous.hash, requested.hash);
    assert_eq!(last(&db).kind, "node.gate_requested");
    fs::write(path.join("artifact"), "unapproved").unwrap();
    drop(db);
    let db = open(root);
    assert_eq!(
        execute(&db, GATE).await,
        WorkflowEventApplication::Unchanged
    );
    db.decide_workflow_gate(GATE, &requested, true, "owner", 10)
        .unwrap();
    db.apply_workflow_event(last(&db).id, 11).unwrap();
    assert_eq!(revision(&db), requested);
    let artifact = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
    assert_eq!(
        fs::read(artifact.snapshot.join("artifact")).unwrap(),
        b"requested"
    );
    assert_eq!(
        graph::current_approval(&db, GATE, "gate")
            .unwrap()
            .unwrap()
            .revision,
        requested
    );
}

#[tokio::test]
async fn gate_snapshot_cannot_inherit_test_pass_from_previous_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    let db = begin(
        root,
        json!({"snapshot":{"source":"project"}}),
        json!({"command":"true","evidence":"test"}),
        json!({"prompt":"Approve?","snapshot":{"source":"project"},"requires":["test_pass"]}),
    );
    advance(&db, START, "ok").await;
    advance(&db, KEY, "ok").await;
    execute(&db, GATE).await;
    port(&db, "rejected");
    assert_eq!(revision(&db).generation, 2);
}
