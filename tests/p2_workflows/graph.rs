//! Exercise published revisions of the actual P2 seeds. Version 1 stays immutable.
use ember::{
    approver::{Decision, FixedApprover},
    config::AppConfig,
    daemon::runtime::{spawn_engine, DEFAULT_ENGINE_STOP_TIMEOUT},
    store::{
        now_unix,
        runs::{NewWorkflowRun, RunMode, RunStatus},
        Db, EventRecord,
    },
    workflow::{
        actions::{authorize_external_action, create_private_preview, promote_to_staging},
        def::{NodeConfig, WorkflowDraft},
        graph::{self, Attempt, Revision},
    },
};
use serde_json::{json, Value};
use std::{fs, path::Path, sync::Arc, time::Duration};
use tempfile::tempdir;

const RUN: &str = "pilot";
const STAGE: &str = "staging_deploy";
const PREVIEW: &str = "private_preview";
const PASS: &str = "test -f artifact";
fn key(node_key: &str) -> Attempt<'_> {
    Attempt {
        run_id: RUN,
        node_key,
        branch_id: "main",
        attempt: 1,
    }
}

fn open(root: &Path) -> Db {
    Db::open(&root.join("db"))
        .unwrap()
        .with_command_workspace(&root.join("src"), root)
        .unwrap()
}
fn last(db: &Db) -> EventRecord {
    db.list_events(Some(RUN), 100).unwrap().pop().unwrap()
}
fn apply(db: &Db) {
    db.apply_workflow_event(last(db).id, now_unix()).unwrap();
}
fn ready(db: &Db, name: &str) {
    let e = last(db);
    assert_eq!(e.kind, "node.ready", "{e:?}");
    assert_eq!(
        serde_json::from_str::<Value>(&e.payload_json).unwrap()["node_key"],
        name
    );
    apply(db);
}
fn rev(db: &Db) -> Revision {
    graph::current_artifact(db, RUN).unwrap().unwrap().revision
}

fn publish(db: &Db, action: &str, command: &str, builder: &str, review: &str) {
    let id = if action == STAGE {
        "legacy-app"
    } else {
        "legacy-service"
    };
    let seed = db.load_workflow_definition(id, 1).unwrap();
    let mut graph = seed.graph.clone();
    for node in &mut graph.nodes {
        let name = node.node_key.as_str();
        let (kind, config) = match name {
            "design" | "brief" | STAGE | PREVIEW => ("notify", json!({"message":name})),
            "build" => (
                "agent",
                json!({"role":builder,"brief_template":"T05_COMPLETE","snapshot":{"source":"project"}}),
            ),
            "test" => ("command", json!({"command":command,"evidence":"test"})),
            "review" => ("agent", json!({"role":"reviewer","brief_template":review})),
            "approve" => (
                "gate",
                json!({"prompt":"Permit this revision?","requires":["test_pass","review_pass"],"action":action}),
            ),
            "failed" => ("end", json!({"outcome":"escalated"})),
            _ => continue,
        };
        node.config = NodeConfig::parse(name, kind, &config.to_string()).unwrap();
    }
    graph.edges.retain_mut(|edge| {
        match edge.from_node.as_str() {
            "design" | "brief" | STAGE | PREVIEW => {
                if edge.from_port == "rejected" {
                    return false;
                }
                edge.from_port = "ok".into();
            }
            "build" | "test" | "review" => {
                if edge.from_port == "approved" {
                    edge.from_port = "ok".into();
                } else {
                    edge.from_port = "fail".into();
                    if edge.from_node != "build" {
                        edge.to_node = "build".into();
                        edge.max_traversals = Some(1);
                        edge.on_exhausted = Some("failed".into());
                    }
                }
            }
            _ => {}
        }
        true
    });
    let draft = WorkflowDraft {
        graph,
        input_schema: None,
        settings: json!({}),
    };
    let v = db.edit_workflow_definition(id, 1, &draft).unwrap();
    assert_eq!(v.version, 2);
    db.publish_workflow_definition(
        id,
        v.version,
        &std::collections::BTreeSet::from(["engineer".into(), "reviewer".into()]),
    )
    .unwrap();
    assert_eq!(db.load_workflow_definition(id, 1).unwrap(), seed);
    launch(db, id, v.version);
}

fn launch(db: &Db, id: &str, version: i64) {
    let event = db
        .start_workflow_run(
            &NewWorkflowRun {
                run_id: RUN,
                def_id: id,
                def_version: version,
                mode: RunMode::Auto,
                title: "Pilot",
                input: &json!({}),
                settings: &json!({}),
                created_by: "owner",
            },
            now_unix(),
        )
        .unwrap();
    db.apply_workflow_event(event, now_unix()).unwrap();
}

async fn agent(root: &Path, db: &Db) {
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
            if matches!(last(db).kind.as_str(), "node.completed" | "node.failed") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(engine.shutdown(DEFAULT_ENGINE_STOP_TIMEOUT).await);
    result.unwrap();
}
async fn execute(db: &Db, node: &str, attempt: i64) {
    db.execute_workflow_node(RUN, node, "main", attempt, now_unix())
        .await
        .unwrap();
}
fn finish(db: &Db, port: &str) {
    let e = last(db);
    assert_eq!(e.kind, "node.completed", "{e:?}");
    let payload: Value = serde_json::from_str(&e.payload_json).unwrap();
    assert_eq!(payload["port"], port, "{payload:?}");
    apply(db);
}
async fn start(root: &Path, action: &str, command: &str, builder: &str, review: &str) -> Db {
    fs::create_dir_all(root.join("src/project")).unwrap();
    fs::write(root.join("src/project/artifact"), "original").unwrap();
    let db = open(root);
    publish(&db, action, command, builder, review);
    for name in ["start", if action == STAGE { "design" } else { "brief" }] {
        ready(&db, name);
        execute(&db, name, 1).await;
        finish(&db, "ok");
    }
    build(root, &db, 1).await;
    assert_eq!(
        graph::current_artifact(&db, RUN)
            .unwrap()
            .unwrap()
            .role
            .as_deref(),
        Some(builder)
    );
    db
}
async fn build(root: &Path, db: &Db, attempt: i64) {
    ready(db, "build");
    execute(db, "build", attempt).await;
    agent(root, db).await;
    finish(db, "ok");
    ready(db, "test");
}
pub(super) async fn before_test(root: &Path, command: &str) -> Db {
    start(root, STAGE, command, "engineer", "T05_COMPLETE").await
}
pub(super) async fn tested(root: &Path, command: &str) -> Db {
    let db = before_test(root, command).await;
    execute(&db, "test", 1).await;
    db
}
async fn review(root: &Path, db: &Db, status: &str) {
    execute(db, "test", 1).await;
    finish(db, "ok");
    ready(db, "review");
    execute(db, "review", 1).await;
    agent(root, db).await;
    let ev = graph::current_evidence(db, key("review"), "review")
        .unwrap()
        .unwrap();
    assert_eq!(ev.revision, rev(db));
    assert_eq!(ev.role.as_deref(), Some("reviewer"));
    assert_eq!(ev.role_version, Some(1));
    assert_eq!(ev.status, status);
    finish(db, if status == "pass" { "ok" } else { "fail" });
}
async fn approved(root: &Path, action: &str) -> (Db, Revision) {
    let db = start(root, action, PASS, "engineer", "T05_COMPLETE").await;
    review(root, &db, "pass").await;
    ready(&db, "approve");
    execute(&db, "approve", 1).await;
    assert_eq!(last(&db).kind, "node.gate_requested");
    let revision = rev(&db);
    assert!(create_private_preview(&db, key("approve"), &revision).is_err());
    assert!(promote_to_staging(&db, key("approve"), &revision).is_err());
    db.decide_workflow_gate(key("approve"), &revision, true, "owner", now_unix())
        .unwrap();
    finish(&db, "approved");
    ready(&db, if action == STAGE { STAGE } else { PREVIEW });
    (db, revision)
}
#[tokio::test]
async fn design_to_staging() {
    let dir = tempdir().unwrap();
    let (db, revision) = approved(dir.path(), STAGE).await;
    let test = graph::current_evidence(&db, key("test"), "test")
        .unwrap()
        .unwrap();
    let result = graph::TestResult {
        command: &test.command,
        exit_code: 0,
        log_path: test.log_path.as_deref().unwrap(),
        log_hash: test.log_hash.as_deref().unwrap(),
    };
    assert!(graph::record_test(&db, key("test"), &revision, &result).is_err());
    let staged = promote_to_staging(&db, key("approve"), &revision).unwrap();
    assert_eq!(staged.verified_hash.as_ref(), Some(&revision.hash));
    assert_eq!(staged.status, "deployed");
    execute(&db, STAGE, 1).await;
    finish(&db, "ok");
    ready(&db, "succeeded");
    execute(&db, "succeeded", 1).await;
    finish(&db, "");
    let run = db.get_run(RUN).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Succeeded);
    assert_eq!(run.def_id, "legacy-app");
    assert_eq!(run.def_version, 2);
    assert!(graph::record_test(&db, key("test"), &revision, &result).is_err());
    assert!(graph::record_review(&db, key(STAGE), &revision, "owner", false, "late").is_err());
    assert!(graph::record_review(&db, key("review"), &revision, "owner", true, "late").is_err());
}

fn blocked(db: &Db) {
    let revision = rev(db);
    assert!(db
        .decide_workflow_gate(key("approve"), &revision, true, "owner", now_unix())
        .is_err());
    assert!(promote_to_staging(db, key("approve"), &revision).is_err());
    assert!(create_private_preview(db, key("approve"), &revision).is_err());
    assert!(db.list_staging_deployments(RUN).unwrap().is_empty());
    assert!(db.list_workflow_approvals(RUN).unwrap().is_empty());
    assert!(db
        .list_events(Some(RUN), 100)
        .unwrap()
        .iter()
        .all(|e| e.kind != "node.gate_requested"));
}

#[tokio::test]
async fn failed_test_blocks_review_approval_and_promotion() {
    let dir = tempdir().unwrap();
    let db = before_test(dir.path(), "exit 42").await;
    assert!(graph::record_review(&db, key("review"), &rev(&db), "agent", true, "early").is_err());
    assert!(db.list_workflow_evidence(RUN).unwrap().is_empty());
    execute(&db, "test", 1).await;
    finish(&db, "fail");
    let ev = graph::current_evidence(&db, key("test"), "test")
        .unwrap()
        .unwrap();
    assert_eq!(ev.status, "fail");
    assert_eq!(ev.exit_code, Some(42));
    assert_eq!(ev.revision, rev(&db));
    assert!(db
        .list_node_runs(RUN)
        .unwrap()
        .iter()
        .all(|n| n.node_key != "review"));
    assert!(graph::record_review(&db, key("review"), &rev(&db), "agent", true, "late").is_err());
    blocked(&db);
}

#[tokio::test]
async fn failed_review_routes_to_build_and_blocks_approval() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db = start(root, STAGE, PASS, "engineer", "T05_REVIEW_FAIL").await;
    review(root, &db, "fail").await;
    blocked(&db);
    ready(&db, "build");
}

#[tokio::test]
async fn stale_approval_after_resnapshot() {
    for changed in [true, false] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let (db, old) = approved(root, STAGE).await;
        let project = root.join("src/project");
        if changed {
            fs::write(project.join("artifact"), "new").unwrap();
        }
        let new = graph::snapshot(&db, key(STAGE), old.generation, &project, root).unwrap();
        assert_eq!(new.hash != old.hash, changed);
        assert!(new.generation > old.generation);
        assert!(graph::current_approval(&db, key("approve"), STAGE)
            .unwrap()
            .is_none());
        for revision in [old, new] {
            assert!(promote_to_staging(&db, key("approve"), &revision).is_err());
        }
        assert!(db.list_staging_deployments(RUN).unwrap().is_empty());
    }
}

#[tokio::test]
async fn staging_uses_only_approved_content_and_checks_readback() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let (db, revision) = approved(root, STAGE).await;
    fs::write(root.join("src/project/artifact"), "mutable").unwrap();
    let record = promote_to_staging(&db, key("approve"), &revision).unwrap();
    let file = Path::new(&record.staging_path).join("artifact");
    assert_eq!(fs::read(&file).unwrap(), b"original");
    assert_eq!(record.revision_hash, revision.hash);
    assert_eq!(record.verified_hash.as_ref(), Some(&revision.hash));
    drop(db);
    fs::write(file, "tampered").unwrap();
    assert!(promote_to_staging(&open(root), key("approve"), &revision).is_err());
}

#[tokio::test]
async fn brief_to_private_preview_requires_distinct_external_approvals() {
    let dir = tempdir().unwrap();
    let (db, revision) = approved(dir.path(), PREVIEW).await;
    assert_eq!(db.get_run(RUN).unwrap().unwrap().def_id, "legacy-service");
    let path = create_private_preview(&db, key("approve"), &revision).unwrap();
    assert_eq!(fs::read(path.join("artifact")).unwrap(), b"original");
    assert_eq!(
        create_private_preview(&db, key("approve"), &revision).unwrap(),
        path
    );
    assert!(path.starts_with(dir.path().canonicalize().unwrap().join(PREVIEW)));
    assert!(promote_to_staging(&db, key("approve"), &revision).is_err());
    for action in ["send", "publish", "dns", "deploy"] {
        assert!(authorize_external_action(&db, key("approve"), &revision, action).is_err());
        let tmp = tempdir().unwrap();
        let (other, rev) = approved(tmp.path(), action).await;
        let record = authorize_external_action(&other, key("approve"), &rev, action).unwrap();
        assert_eq!(record.revision_hash, rev.hash);
        assert_eq!(record.action, action);
        assert_eq!(record.external_effect, 0);
        assert_eq!(
            record.approval_id,
            graph::current_approval(&other, key("approve"), action)
                .unwrap()
                .unwrap()
                .id
        );
    }
    assert!(db.list_external_actions(RUN).unwrap().is_empty());
}

#[tokio::test]
async fn external_action_rechecks_evidence_after_approval() {
    let tmp = tempdir().unwrap();
    let (db, revision) = approved(tmp.path(), "send").await;
    assert!(graph::current_approval(&db, key("approve"), "send")
        .unwrap()
        .is_some());
    graph::record_review(
        &db,
        key(PREVIEW),
        &revision,
        "operator",
        false,
        "new defect",
    )
    .unwrap();
    assert!(authorize_external_action(&db, key("approve"), &revision, "send").is_err());
    assert!(db.list_external_actions(RUN).unwrap().is_empty());
}

#[tokio::test]
async fn failed_test_or_review_blocks_private_preview() {
    for fail_test in [true, false] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let command = if fail_test { "false" } else { PASS };
        let db = start(root, PREVIEW, command, "engineer", "T05_REVIEW_FAIL").await;
        if fail_test {
            execute(&db, "test", 1).await;
            finish(&db, "fail");
        } else {
            review(root, &db, "fail").await;
        }
        blocked(&db);
        assert!(!root.join(PREVIEW).exists());
    }
}

#[tokio::test]
async fn guarded_rework_preserves_each_attempt_and_escalates() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db = tested(root, "false").await;
    finish(&db, "fail");
    let first = rev(&db);
    drop(db);
    let db = open(root);
    build(root, &db, 2).await;
    assert!(rev(&db).generation > first.generation);
    execute(&db, "test", 2).await;
    finish(&db, "fail");
    ready(&db, "failed");
    execute(&db, "failed", 1).await;
    finish(&db, "");
    assert_eq!(last(&db).kind, "run.escalated");
    assert_eq!(
        db.get_run(RUN).unwrap().unwrap().status,
        RunStatus::Escalated
    );
    let rows = db.list_node_runs(RUN).unwrap();
    for attempt in 1..=2 {
        assert!(rows
            .iter()
            .any(|n| n.node_key == "test" && n.attempt == attempt));
        assert!(root
            .join(format!("runs/pilot/test/{attempt}.log"))
            .is_file());
    }
    assert!(graph::snapshot(
        &db,
        key("build"),
        rev(&db).generation,
        &root.join("src/project"),
        root
    )
    .is_err());
    blocked(&db);
}

#[tokio::test]
async fn self_review_and_symlink_are_rejected() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db = start(root, STAGE, PASS, "reviewer", "T05_COMPLETE").await;
    review(root, &db, "fail").await;
    blocked(&db);
    #[cfg(unix)]
    {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let db = before_test(root, PASS).await;
        let project = root.join("src/project");
        let original = rev(&db);
        std::os::unix::fs::symlink(root.join("db"), project.join("escape")).unwrap();
        assert!(graph::snapshot(&db, key("test"), original.generation, &project, root).is_err());
        assert_eq!(rev(&db), original);
    }
}

#[path = "cli.rs"]
mod cli;
