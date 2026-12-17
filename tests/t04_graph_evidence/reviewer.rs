use super::*;
use ember::{
    approver::{Decision, FixedApprover},
    config::AppConfig,
    daemon::runtime::{spawn_engine, DEFAULT_ENGINE_STOP_TIMEOUT},
    store::now_unix,
};
use std::{sync::Arc, time::Duration};

const REVIEW: Attempt<'static> = Attempt {
    node_key: "inspect",
    ..KEY
};

fn insert_agent(draft: &mut WorkflowDraft, edge_index: usize, key: &str, config: &Value) {
    draft.graph.nodes.push(WorkflowNode {
        node_key: key.into(),
        label: key.into(),
        config: NodeConfig::parse(key, "agent", &config.to_string()).unwrap(),
        break_before: false,
        pos_x: None,
        pos_y: None,
    });
    let mut edge = draft.graph.edges[edge_index].clone();
    draft.graph.edges[edge_index].to_node = key.into();
    edge.edge_id = format!("{key}-result");
    edge.from_node = key.into();
    edge.from_port = "default".into();
    draft.graph.edges.push(edge);
}

async fn queue(root: &Path, reviewer: &str, action: Option<&str>) -> Db {
    queue_for(root, "engineer", reviewer, action).await
}

async fn queue_for(root: &Path, producer: &str, reviewer: &str, action: Option<&str>) -> Db {
    project(root);
    let mut gate = json!({"prompt":"Allow?","requires":["test_pass","review_pass"]});
    if producer == "reviewer" {
        gate["independent"] = json!(false);
    }
    if let Some(action) = action {
        gate["action"] = json!(action);
    }
    let db = begin_with(
        root,
        json!({}),
        json!({"command":"test -f artifact","evidence":"test"}),
        gate,
        |draft| {
            insert_agent(
                draft,
                0,
                "produce",
                &json!({"role":producer,"brief_template":"T05_COMPLETE","snapshot":{"source":"project"}}),
            );
            insert_agent(
                draft,
                1,
                "inspect",
                &json!({"role":reviewer,"brief_template":"T05_COMPLETE"}),
            );
        },
    );
    advance(&db, START, "ok").await;
    db.execute_workflow_node(KEY.run_id, "produce", "main", 1, now_unix())
        .await
        .unwrap();
    let produced = run_agent(root, &db).await;
    assert_eq!(produced.kind, "node.completed", "{produced:?}");
    db.apply_workflow_event(produced.id, now_unix()).unwrap();
    let artifact = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
    assert_eq!(artifact.role.as_deref(), Some(producer));
    assert_eq!(artifact.node_key, "produce");
    db.apply_workflow_event(last(&db).id, now_unix()).unwrap();
    advance(&db, KEY, "ok").await;
    db.execute_workflow_node(KEY.run_id, "inspect", "main", 1, now_unix())
        .await
        .unwrap();
    assert!(graph::current_evidence(&db, REVIEW, "review")
        .unwrap()
        .is_none());
    db
}

pub(crate) async fn run_agent(root: &Path, db: &Db) -> ember::store::EventRecord {
    let config = AppConfig {
        workspace: root.join("src"),
        data_dir: root.into(),
        db_path: root.join("db"),
        user_skills_dir: root.into(),
        settings: Default::default(),
        fake_model: true,
        permission_mode: "deny".into(),
        budget: Default::default(),
    };
    let engine = spawn_engine(config, Arc::new(FixedApprover(Decision::Deny))).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let e = last(db);
            if matches!(e.kind.as_str(), "node.completed" | "node.failed") {
                break e;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(engine.shutdown(DEFAULT_ENGINE_STOP_TIMEOUT).await);
    result.unwrap()
}

async fn request(root: &Path, reviewer: &str, action: Option<&str>) -> Db {
    let db = queue(root, reviewer, action).await;
    drop(db);
    let db = open(root);
    let e = run_agent(root, &db).await;
    assert_eq!(e.kind, "node.completed", "{e:?}");
    let payload: Value = serde_json::from_str(&e.payload_json).unwrap();
    assert_eq!(payload["role"], reviewer);
    assert_eq!(payload["role_version"], 1);
    db.apply_workflow_event(e.id, now_unix()).unwrap();
    db.apply_workflow_event(last(&db).id, now_unix()).unwrap();
    execute(&db, GATE).await;
    db
}

#[tokio::test]
async fn reviewer_complete_node_role_is_enforced() {
    for name in ["engineer", "reviewer"] {
        let dir = tempfile::tempdir().unwrap();
        drop(request(dir.path(), name, None).await);
        let db = open(dir.path());
        let evidence = graph::current_evidence(&db, REVIEW, "review").unwrap();
        if name == "engineer" {
            assert!(evidence.is_none());
            port(&db, "rejected");
        } else {
            let ev = evidence.unwrap();
            assert_eq!(ev.role.as_deref(), Some("reviewer"));
            assert_eq!(ev.revision, revision(&db));
            assert_eq!(ev.status, "pass");
            assert_eq!(ev.summary, "done");
            let row = db
                .list_node_runs(KEY.run_id)
                .unwrap()
                .into_iter()
                .find(|n| n.node_key == "inspect")
                .unwrap();
            assert_eq!(ev.actor, row.thread_id.unwrap());
            assert_eq!(ev.role_version, Some(1));
            assert_eq!(ev.attempt, REVIEW.attempt);
            assert_eq!(last(&db).kind, "node.gate_requested");
            assert_eq!(
                db.execute_workflow_node(KEY.run_id, "inspect", "main", 1, now_unix())
                    .await
                    .unwrap(),
                WorkflowEventApplication::Unchanged
            );
            assert_eq!(db.list_workflow_evidence(KEY.run_id).unwrap().len(), 2);
        }
    }
}

#[tokio::test]
async fn queued_reviewer_cannot_attest_to_a_new_generation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = queue(root, "reviewer", None).await;
    let old = revision(&db);
    let fresh = graph::snapshot(
        &db,
        REVIEW,
        old.generation,
        &root.join("src/project"),
        &root.join("other"),
    )
    .unwrap();
    assert_eq!(fresh.hash, old.hash);
    assert!(fresh.generation > old.generation);
    let e = run_agent(root, &db).await;
    assert_eq!(e.kind, "node.failed", "{e:?}");
    assert!(graph::current_evidence(&db, REVIEW, "review")
        .unwrap()
        .is_none());
    assert_eq!(db.list_workflow_evidence(KEY.run_id).unwrap().len(), 1);
}

use ember::workflow::actions::{
    authorize_external_action, create_private_preview, promote_to_staging,
};

async fn approve(root: &Path, action: &str) -> (Db, Revision) {
    let db = request(root, "reviewer", Some(action)).await;
    let rev = revision(&db);
    let gate_request = last(&db);
    assert_eq!(gate_request.kind, "node.gate_requested");
    let payload: Value = serde_json::from_str(&gate_request.payload_json).unwrap();
    assert_eq!(payload["action"], action);
    db.decide_workflow_gate(GATE, &rev, true, "owner", now_unix())
        .unwrap();
    assert!(authorize_external_action(&db, GATE, &rev, action).is_err());
    assert!(promote_to_staging(&db, GATE, &rev).is_err());
    db.apply_workflow_event(last(&db).id, now_unix()).unwrap();
    (db, rev)
}

#[tokio::test]
async fn approved_tree_is_verified_on_promotion_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (db, rev) = approve(root, "staging_deploy").await;
    fs::write(root.join("src/project/artifact"), "new contents").unwrap();
    assert!(create_private_preview(&db, GATE, &rev).is_err());
    assert!(authorize_external_action(&db, GATE, &rev, "deploy").is_err());
    let staged = promote_to_staging(&db, GATE, &rev).unwrap();
    assert_eq!(staged.verified_hash.as_ref(), Some(&rev.hash));
    let published = Path::new(&staged.staging_path).join("artifact");
    assert_eq!(fs::read(&published).unwrap(), b"original");
    drop(db);
    let db = open(root);
    assert_eq!(promote_to_staging(&db, GATE, &rev).unwrap().id, staged.id);
    fs::write(published, "tampered").unwrap();
    assert!(promote_to_staging(&db, GATE, &rev).is_err());
    assert_eq!(db.list_staging_deployments(KEY.run_id).unwrap().len(), 1);
}

#[tokio::test]
async fn promotion_refuses_tampered_source_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let (db, rev) = approve(dir.path(), "staging_deploy").await;
    let artifact = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
    fs::write(artifact.snapshot.join("artifact"), "tampered").unwrap();
    assert!(promote_to_staging(&db, GATE, &rev).is_err());
    assert!(db
        .list_staging_deployments(KEY.run_id)
        .unwrap()
        .iter()
        .all(|d| d.status != "deployed"));
}

#[tokio::test]
async fn private_preview_requires_separate_approval() {
    let dir = tempfile::tempdir().unwrap();
    let (db, rev) = approve(dir.path(), "private_preview").await;
    assert!(promote_to_staging(&db, GATE, &rev).is_err());
    let path = create_private_preview(&db, GATE, &rev).unwrap();
    assert_eq!(fs::read(path.join("artifact")).unwrap(), b"original");
    assert!(db.list_external_actions(KEY.run_id).unwrap().is_empty());
}

#[tokio::test]
async fn external_actions_require_exact_gate_and_current_evidence() {
    for action in ["send", "publish", "dns", "deploy"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (db, rev) = approve(root, action).await;
        let other = if action == "send" { "publish" } else { "send" };
        assert!(authorize_external_action(&db, GATE, &rev, other).is_err());
        let wrong = Revision {
            generation: rev.generation + 1,
            ..rev.clone()
        };
        assert!(authorize_external_action(&db, GATE, &wrong, action).is_err());
        assert!(db.list_external_actions(KEY.run_id).unwrap().is_empty());
        let approval = graph::current_approval(&db, GATE, action).unwrap().unwrap();
        let record = authorize_external_action(&db, GATE, &rev, action).unwrap();
        assert_eq!(record.approval_id, approval.id);
        assert_eq!(record.action, action);
        assert_eq!(record.revision_hash, rev.hash);
        assert_eq!(record.external_effect, 0);
        drop(db);
        let db = open(root);
        assert_eq!(
            authorize_external_action(&db, GATE, &rev, action).unwrap(),
            record
        );
        add_attempt(root, Attempt { attempt: 2, ..KEY });
        assert!(authorize_external_action(&db, GATE, &rev, action).is_err());
        assert_eq!(db.list_external_actions(KEY.run_id).unwrap(), vec![record]);
    }
}

#[tokio::test]
async fn action_gate_rejects_a_review_label_without_a_reviewer_completion() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = queue(root, "qa", Some("send")).await;
    graph::record_review(&db, REVIEW, &revision(&db), "reviewer", true, "claimed").unwrap();
    let e = run_agent(root, &db).await;
    assert_eq!(e.kind, "node.completed");
    db.apply_workflow_event(e.id, now_unix()).unwrap();
    db.apply_workflow_event(last(&db).id, now_unix()).unwrap();
    execute(&db, GATE).await;
    port(&db, "rejected");
    assert!(db.list_workflow_approvals(KEY.run_id).unwrap().is_empty());
}

#[tokio::test]
async fn host_cannot_replace_a_pending_reviewer_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let db = queue(dir.path(), "reviewer", Some("send")).await;
    let event = run_agent(dir.path(), &db).await;
    assert_eq!(event.kind, "node.completed");
    let ev = graph::current_evidence(&db, REVIEW, "review")
        .unwrap()
        .unwrap();
    assert!(
        graph::record_review(&db, REVIEW, &ev.revision, &ev.actor, true, "replacement").is_err()
    );
}

#[tokio::test]
async fn reviewer_cannot_pass_its_own_revision_even_with_opt_out() {
    let dir = tempfile::tempdir().unwrap();
    let db = queue_for(dir.path(), "reviewer", "reviewer", None).await;
    let event = run_agent(dir.path(), &db).await;
    assert_eq!(event.kind, "node.completed");
    let ev = graph::current_evidence(&db, REVIEW, "review")
        .unwrap()
        .unwrap();
    assert_eq!(ev.status, "fail");
    db.apply_workflow_event(event.id, now_unix()).unwrap();
    db.apply_workflow_event(last(&db).id, now_unix()).unwrap();
    execute(&db, GATE).await;
    port(&db, "rejected");
    assert!(db.list_workflow_approvals(KEY.run_id).unwrap().is_empty());
}
