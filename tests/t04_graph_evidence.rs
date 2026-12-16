//! Preserve run isolation while extracting the legacy evidence API for T04.

use ember::config::WorkflowConfig;
use ember::store::Db;
use ember::workflow::{self, WorkflowError};

#[test]
fn identical_revision_does_not_share_evidence_or_approvals_across_runs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db = Db::open(&tmp.path().join("ember.db")).expect("db");
    let app = tmp.path().join("app");
    let store = tmp.path().join("workflow");
    std::fs::create_dir(&app).expect("app directory");
    std::fs::write(app.join("artifact"), "shared content").expect("artifact");
    let cfg = WorkflowConfig::default();
    let snapshot = |name: &str| {
        let run = workflow::create_run(&db, "app", name, "builder").expect("run");
        let revision = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
        (run, revision)
    };
    let (first, revision) = snapshot("first");
    let (second, other_revision) = snapshot("second");
    assert_ne!(first, second);
    assert_eq!(revision, other_revision);

    let test = |run: &str| {
        let evidence = workflow::run_test_evidence(
            &db,
            run,
            "test -f artifact",
            &app,
            &store.join("evidence"),
            &cfg,
        )
        .expect("test evidence");
        assert_eq!(evidence.status, "pass");
    };
    let review = |run: &str| {
        workflow::record_review_evidence(&db, run, "reviewer", "pass", "verified", &cfg)
    };
    let approve = |run: &str| workflow::approve(&db, run, "staging_deploy", "owner", &revision);
    test(&first);
    review(&first).expect("first review");
    approve(&first).expect("first approval");

    assert!(matches!(
        review(&second),
        Err(WorkflowError::ReviewPassNoTestEvidence { .. })
    ));
    test(&second);
    assert!(matches!(
        approve(&second),
        Err(WorkflowError::GateNoEvidence { kind, .. }) if kind == "review"
    ));
    review(&second).expect("second review");
    let approval = |run: &str| {
        workflow::approval_for(&db, run, "staging_deploy", &revision).expect("approval lookup")
    };
    assert!(approval(&first).is_some());
    assert!(approval(&second).is_none());
    approve(&second).expect("second approval");
    assert!(approval(&second).is_some());
}

#[test]
fn legacy_run_is_visible_but_cannot_be_resumed_by_the_graph_runner() {
    use ember::store::{runs::RunStatus, EnqueueResult, NewEvent};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Db::open(&path).unwrap();
    let id = workflow::create_run(&db, "service", "preview", "builder").unwrap();
    let run = db
        .get_run(&id)
        .unwrap()
        .expect("new P2 run has a graph projection");
    assert_eq!(run.def_id, "legacy-service");
    assert_eq!(run.status, RunStatus::Paused);
    let attempts = db.list_node_runs(&id).unwrap();
    assert_eq!(attempts.len(), 6);
    assert!(db.list_events(Some(&id), 100).unwrap().is_empty());
    let event = NewEvent::new(
        Some(id.clone()),
        "user.command",
        r#"{"command":"resume"}"#,
        "unexpected-resume",
        100,
    );
    let EnqueueResult::Inserted(event_id) = db.enqueue_event(&event).unwrap() else {
        panic!("duplicate fixture")
    };
    assert!(matches!(
        db.apply_workflow_event(event_id, 101),
        Err(ember::store::runs::WorkflowRunError::LegacyRun)
    ));
    assert!(db.set_run_paused(&id, false).is_err());
    drop(db);
    let reopened = Db::open(&path).unwrap();
    assert_eq!(reopened.get_run(&id).unwrap(), Some(run));
    assert_eq!(reopened.list_node_runs(&id).unwrap(), attempts);
    assert_eq!(reopened.list_events(Some(&id), 100).unwrap().len(), 1);
}
