//! T04 evidence isolation and snapshot invalidation for graph and legacy runs.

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

#[test]
fn reverted_legacy_snapshot_requires_fresh_evidence_and_approval() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("db")).unwrap();
    let app = tmp.path().join("app");
    let root = tmp.path().join("workflow");
    std::fs::create_dir(&app).unwrap();
    let run = workflow::create_run(&db, "app", "revert", "builder").unwrap();
    let snapshot = |content: &str| {
        std::fs::write(app.join("artifact"), content).unwrap();
        workflow::snapshot_artifact(&db, &run, &app, &root).unwrap()
    };
    let cfg = WorkflowConfig::default();
    let review =
        || workflow::record_review_evidence(&db, &run, "reviewer", "pass", "verified", &cfg);
    let pass = || {
        workflow::run_test_evidence(
            &db,
            &run,
            "test -f artifact",
            &app,
            &root.join("logs"),
            &cfg,
        )
        .unwrap();
        review().unwrap();
    };
    let first = snapshot("A");
    pass();
    workflow::approve(&db, &run, "staging_deploy", "owner", &first).unwrap();
    let legacy = Attempt {
        run_id: &run,
        ..KEY
    };
    assert!(graph::current_artifact(&db, &run).unwrap().is_none());
    assert!(graph::current_evidence(&db, legacy, "review")
        .unwrap()
        .is_none());
    let gate = Attempt {
        node_key: "approve",
        ..legacy
    };
    assert!(graph::current_approval(&db, gate, "staging_deploy")
        .unwrap()
        .is_none());
    assert_eq!(first, snapshot("A"));
    assert!(matches!(
        review(),
        Err(WorkflowError::ReviewPassNoTestEvidence { .. })
    ));
    assert_ne!(first, snapshot("B"));
    assert_eq!(first, snapshot("A"));
    assert!(
        matches!(workflow::approve(&db, &run, "staging_deploy", "owner", &first),
        Err(WorkflowError::GateNoEvidence { kind, .. }) if kind == "test")
    );
    pass();
    assert!(workflow::promote_to_staging(&db, &run, &root.join("stage"))
        .unwrap_err()
        .to_string()
        .contains("no staging_deploy approval"));
    assert_eq!(db.list_workflow_evidence(&run).unwrap().len(), 4);
    assert_eq!(db.list_workflow_approvals(&run).unwrap().len(), 1);
}

use ember::workflow::graph::{self, Attempt, Revision};

const KEY: Attempt<'static> = Attempt {
    run_id: "first",
    node_key: "review",
    branch_id: "main",
    attempt: 1,
};

fn graph_db(dir: &std::path::Path) -> Db {
    let path = dir.join("db");
    let db = Db::open(&path).unwrap();
    std::fs::create_dir(dir.join("src")).unwrap();
    let conn = rusqlite::Connection::open(path).unwrap();
    for run in ["first", "second"] {
        conn.execute(
            "INSERT INTO runs(run_id,def_id,def_version,status,created_by,created_at,updated_at)
            VALUES(?1,'legacy-app',1,'running','fixture',1,1)",
            [run],
        )
        .unwrap();
        conn.execute("INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status,role,role_version)
            VALUES(?1,'legacy-app',1,'review','main',1,'running','reviewer',1),
                  (?1,'legacy-app',1,'review','other',1,'running','qa',1),
                  (?1,'legacy-app',1,'test','main',1,'running','qa',1)",[run]).unwrap();
    }
    db
}

fn snapshot(
    db: &Db,
    dir: &std::path::Path,
    key: Attempt,
    generation: i64,
    content: &str,
) -> Revision {
    std::fs::write(dir.join("src/artifact"), content).unwrap();
    graph::snapshot(db, key, generation, &dir.join("src"), &dir.join("store")).unwrap()
}

fn assert_empty(db: &Db, key: Attempt) {
    assert!(graph::current_evidence(db, key, "review")
        .unwrap()
        .is_none());
    assert!(graph::current_approval(db, key, "publish")
        .unwrap()
        .is_none());
}

#[test]
fn graph_records_are_scoped_to_exact_attempt_and_pinned_role() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = graph_db(dir);
    let second = Attempt {
        run_id: "second",
        ..KEY
    };
    let rev = snapshot(&db, dir, KEY, 0, "A");
    assert_eq!(rev, snapshot(&db, dir, second, 0, "A"));
    let id = graph::record_review(&db, KEY, &rev, "engineer", true, "ok").unwrap();
    let approval = graph::approve(&db, KEY, &rev, "publish", "owner").unwrap();
    let evidence = graph::current_evidence(&db, KEY, "review")
        .unwrap()
        .unwrap();
    assert_eq!(evidence.id, id);
    assert_eq!(evidence.status, "pass");
    assert_eq!(evidence.role.as_deref(), Some("reviewer"));
    assert_eq!(evidence.revision, rev);
    let decision = graph::current_approval(&db, KEY, "publish")
        .unwrap()
        .unwrap();
    assert_eq!(decision.id, approval);
    assert_eq!(decision.role.as_deref(), Some("reviewer"));
    assert_eq!(decision.revision, rev);
    assert!(graph::current_approval(&db, KEY, "send").unwrap().is_none());
    assert!(graph::current_evidence(&db, KEY, "test").unwrap().is_none());
    assert_empty(&db, second);
    assert_empty(
        &db,
        Attempt {
            node_key: "test",
            ..KEY
        },
    );
    assert_empty(
        &db,
        Attempt {
            branch_id: "other",
            ..KEY
        },
    );
    let conn = rusqlite::Connection::open(dir.join("db")).unwrap();
    conn.execute_batch("UPDATE node_runs SET status='succeeded' WHERE run_id='first' AND node_key='review' AND branch_id='main';
        INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status,role,role_version)
        VALUES('first','legacy-app',1,'review','main',2,'running','qa',1);").unwrap();
    let next = Attempt { attempt: 2, ..KEY };
    assert_empty(&db, next);
    assert_empty(&db, KEY);
    assert!(graph::record_review(&db, KEY, &rev, "reviewer", true, "late").is_err());
    assert!(graph::approve(&db, KEY, &rev, "publish", "owner").is_err());
    graph::record_review(&db, next, &rev, "reviewer", false, "needs changes").unwrap();
    let failed = graph::current_evidence(&db, next, "review")
        .unwrap()
        .unwrap();
    assert_eq!(failed.role.as_deref(), Some("qa"));
    assert_eq!(failed.status, "fail");
}

#[test]
fn graph_revert_preserves_history_without_reviving_decisions() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = graph_db(dir);
    let first = snapshot(&db, dir, KEY, 0, "A");
    let id = graph::record_review(&db, KEY, &first, "reviewer", true, "ok").unwrap();
    let approval = graph::approve(&db, KEY, &first, "publish", "owner").unwrap();
    let changed = snapshot(&db, dir, KEY, first.generation, "B");
    assert_ne!(first.hash, changed.hash);
    assert_empty(&db, KEY);
    assert!(graph::snapshot(
        &db,
        KEY,
        first.generation,
        &dir.join("src"),
        &dir.join("store")
    )
    .is_err());
    let reverted = snapshot(&db, dir, KEY, changed.generation, "A");
    assert_eq!(first.hash, reverted.hash);
    assert!(first.generation < changed.generation && changed.generation < reverted.generation);
    drop(db);
    let db = Db::open(&dir.join("db")).unwrap();
    assert_empty(&db, KEY);
    assert!(graph::record_review(&db, KEY, &first, "reviewer", true, "late").is_err());
    assert!(graph::approve(&db, KEY, &first, "publish", "owner").is_err());
    let history = db.list_workflow_evidence(KEY.run_id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, id);
    let decisions = db.list_workflow_approvals(KEY.run_id).unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].id, approval);
    graph::record_review(&db, KEY, &reverted, "reviewer", true, "fresh").unwrap();
    assert!(graph::current_approval(&db, KEY, "publish")
        .unwrap()
        .is_none());
    graph::approve(&db, KEY, &reverted, "publish", "owner").unwrap();
    assert_eq!(
        graph::current_approval(&db, KEY, "publish")
            .unwrap()
            .unwrap()
            .revision,
        reverted
    );
}

#[test]
fn graph_test_log_and_producer_metadata_survive_until_resnapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = graph_db(dir);
    let key = Attempt {
        node_key: "test",
        ..KEY
    };
    let rev = snapshot(&db, dir, KEY, 0, "A");
    let artifact = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
    assert_eq!(artifact.revision, rev);
    assert_eq!(artifact.role.as_deref(), Some("reviewer"));
    assert_eq!(artifact.node_key, KEY.node_key);
    assert_eq!(artifact.branch_id, KEY.branch_id);
    assert_eq!(artifact.attempt, KEY.attempt);
    assert_eq!(
        std::fs::read(artifact.snapshot.join("artifact")).unwrap(),
        b"A"
    );
    let result = graph::TestResult {
        command: "exit 7",
        exit_code: 7,
        log_path: "attempt.log",
        log_hash: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    };
    graph::record_test(&db, key, &rev, &result).unwrap();
    let record = graph::current_evidence(&db, key, "test").unwrap().unwrap();
    assert_eq!(record.role.as_deref(), Some("qa"));
    assert_eq!(record.status, "fail");
    assert_eq!(record.command, result.command);
    assert_eq!(record.exit_code, Some(7));
    assert_eq!(record.log_path.as_deref(), Some(result.log_path));
    assert_eq!(record.log_hash.as_deref(), Some(result.log_hash));
    let next = snapshot(&db, dir, KEY, rev.generation, "A");
    assert_eq!(rev.hash, next.hash);
    assert!(next.generation > rev.generation);
    assert!(graph::current_evidence(&db, key, "test").unwrap().is_none());
    assert!(matches!(
        graph::record_test(&db, key, &rev, &result),
        Err(graph::GraphError::Stale)
    ));
}

#[test]
fn missing_epoch_cannot_restore_historical_graph_decisions() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = graph_db(dir);
    let first = snapshot(&db, dir, KEY, 0, "A");
    graph::record_review(&db, KEY, &first, "reviewer", true, "ok").unwrap();
    graph::approve(&db, KEY, &first, "publish", "owner").unwrap();
    let changed = snapshot(&db, dir, KEY, first.generation, "B");
    let reverted = snapshot(&db, dir, KEY, changed.generation, "A");
    assert_eq!(first.hash, reverted.hash);
    let conn = rusqlite::Connection::open(dir.join("db")).unwrap();
    assert_eq!(
        conn.execute(
            "DELETE FROM run_artifact_epochs WHERE run_id=?1",
            [KEY.run_id]
        )
        .unwrap(),
        1
    );
    assert_empty(&db, KEY);
    assert!(graph::current_artifact(&db, KEY.run_id).unwrap().is_none());
    let missing = Revision {
        generation: 0,
        ..reverted
    };
    assert!(graph::approve(&db, KEY, &missing, "publish", "owner").is_err());
    assert!(graph::snapshot(&db, KEY, 0, &dir.join("src"), &dir.join("store")).is_err());
}

#[test]
fn graph_snapshot_rejects_store_inside_source() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = graph_db(dir);
    let rev = snapshot(&db, dir, KEY, 0, "A");
    let source = dir.join("src");
    assert!(matches!(
        graph::snapshot(&db, KEY, rev.generation, &source, &source.join("nested")),
        Err(graph::GraphError::Invalid)
    ));
    assert!(!source.join("nested").exists());
    assert_eq!(
        graph::current_artifact(&db, KEY.run_id)
            .unwrap()
            .unwrap()
            .revision,
        rev
    );
}

#[test]
fn command_accepts_test_evidence_only() {
    use ember::workflow::def::NodeConfig;
    let parse = |kind: &str| {
        NodeConfig::parse(
            "check",
            "command",
            &serde_json::json!({"command":"true","evidence":kind}).to_string(),
        )
    };
    assert!(parse("test").is_ok());
    assert!(parse("review").is_err());
}

#[cfg(unix)]
#[path = "t04_graph_evidence/commands.rs"]
mod commands;

#[test]
fn gate_accepts_typed_requirements() {
    use ember::workflow::def::NodeConfig;
    let parse = |config: &str| NodeConfig::parse("verify", "gate", config);
    assert!(parse(
        r#"{"prompt":"Accept?","requires":["test_pass","review_pass"],"independent":true}"#
    )
    .is_ok());
    assert!(parse(r#"{"prompt":"Accept?","requires":["maybe"]}"#).is_err());
}

#[test]
fn snapshot_requires_an_object_with_a_nonblank_source() {
    for snapshot in [
        r#"["project","git"]"#,
        "null",
        r#"{"source":" "}"#,
        r#"{"source":"x","kind":"auto"}"#,
    ] {
        assert!(
            ember::workflow::def::NodeConfig::parse(
                "snap",
                "start",
                &format!(r#"{{"snapshot":{snapshot}}}"#)
            )
            .is_err(),
            "{snapshot}"
        );
    }
}

#[test]
fn gate_actions_are_typed_and_closed() {
    for (action, allowed) in [
        ("send", true),
        ("staging_deploy", true),
        ("arbitrary", false),
    ] {
        let cfg = serde_json::json!({"prompt":"Approve?","action":action,"requires":["test_pass","review_pass"]});
        assert_eq!(
            ember::workflow::def::NodeConfig::parse("verify", "gate", &cfg.to_string()).is_ok(),
            allowed,
            "{action}"
        );
    }
}
