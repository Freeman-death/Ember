#[path = "gate_snapshot.rs"]
mod gate_snapshot;
#[path = "reviewer.rs"]
pub(crate) mod reviewer;
use super::*;
use ember::workflow::graph::Revision;

const GATE: Attempt<'static> = Attempt {
    node_key: "verify",
    ..KEY
};
const START: Attempt<'static> = Attempt {
    node_key: "start",
    ..KEY
};

fn project(root: &Path) -> std::path::PathBuf {
    let path = root.join("src/project");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("artifact"), "original").unwrap();
    path
}

fn begin(root: &Path, start: Value, command: Value, gate: Value) -> Db {
    begin_with(root, start, command, gate, |_| {})
}

fn begin_with(
    root: &Path,
    start: Value,
    command: Value,
    gate: Value,
    mutate: impl FnOnce(&mut WorkflowDraft),
) -> Db {
    let db = open(root);
    let mut draft = flow(&command);
    draft.graph.nodes[0].config = NodeConfig::parse("start", "start", &start.to_string()).unwrap();
    draft.graph.nodes.push(WorkflowNode {
        node_key: "verify".into(),
        label: "verify".into(),
        config: NodeConfig::parse("verify", "gate", &gate.to_string()).unwrap(),
        break_before: false,
        pos_x: None,
        pos_y: None,
    });
    for (i, port) in [(1, "approved"), (2, "rejected")] {
        let mut edge = draft.graph.edges[i].clone();
        draft.graph.edges[i].to_node = "verify".into();
        edge.edge_id = format!("verify-{port}");
        edge.from_port = port.into();
        edge.from_node = "verify".into();
        draft.graph.edges.push(edge);
    }
    mutate(&mut draft);
    db.create_workflow_definition("flow", "Gate", "", &draft)
        .unwrap();
    db.publish_workflow_definition(
        "flow",
        1,
        &std::collections::BTreeSet::from([
            "reviewer".to_owned(),
            "engineer".to_owned(),
            "qa".to_owned(),
        ]),
    )
    .unwrap();
    let id = db
        .start_workflow_run(
            &NewWorkflowRun {
                run_id: KEY.run_id,
                def_id: "flow",
                def_version: 1,
                mode: RunMode::Auto,
                title: "gate",
                input: &json!({"project":"project"}),
                settings: &json!({}),
                created_by: "test",
            },
            1,
        )
        .unwrap();
    db.apply_workflow_event(id, 2).unwrap();
    db.apply_workflow_event(last(&db).id, 3).unwrap();
    db
}

fn role(root: &Path, key: Attempt<'_>, name: &str) {
    let conn = rusqlite::Connection::open(root.join("db")).unwrap();
    assert_eq!(conn.execute("UPDATE node_runs SET role=?1,role_version=1 WHERE run_id=?2 AND node_key=?3 AND status='running'",rusqlite::params![name,key.run_id,key.node_key]).unwrap(),1);
}

fn revision(db: &Db) -> Revision {
    graph::current_artifact(db, KEY.run_id)
        .unwrap()
        .unwrap()
        .revision
}

fn port(db: &Db, expected: &str) {
    let event = last(db);
    assert_eq!(event.kind, "node.completed", "{event:?}");
    let payload: Value = serde_json::from_str(&event.payload_json).unwrap();
    assert_eq!(payload["port"], expected);
}

async fn advance(db: &Db, key: Attempt<'_>, expected: &str) {
    execute(db, key).await;
    port(db, expected);
    let id = last(db).id;
    db.apply_workflow_event(id, 8).unwrap();
    assert_eq!(last(db).kind, "node.ready");
    db.apply_workflow_event(last(db).id, 9).unwrap();
}

async fn gate(
    root: &Path,
    command: &str,
    requires: Value,
    independent: bool,
    review: Option<(&str, bool)>,
) -> Db {
    project(root);
    let db = begin(
        root,
        json!({"snapshot":{"source":"project"}}),
        json!({"command":command,"evidence":"test"}),
        json!({"prompt":"Accept?","requires":requires,"independent":independent}),
    );
    role(root, START, "reviewer");
    advance(&db, START, "ok").await;
    if let Some((name, passed)) = review {
        role(root, KEY, name);
        graph::record_review(
            &db,
            KEY,
            &revision(&db),
            "untrusted-label",
            passed,
            "review",
        )
        .unwrap();
    }
    advance(&db, KEY, if command == "false" { "fail" } else { "ok" }).await;
    execute(&db, GATE).await;
    db
}

#[tokio::test]
async fn gate_rejects_missing_failed_and_self_review_without_prompt() {
    for (cmd, review) in [
        ("true", None),
        ("true", Some(("qa", false))),
        ("true", Some(("reviewer", true))),
        ("false", Some(("qa", true))),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let db = gate(
            tmp.path(),
            cmd,
            json!(["test_pass", "review_pass"]),
            true,
            review,
        )
        .await;
        port(&db, "rejected");
        assert!(db
            .list_events(Some(KEY.run_id), 100)
            .unwrap()
            .iter()
            .all(|e| e.kind != "node.gate_requested"));
        assert!(db.list_workflow_approvals(KEY.run_id).unwrap().is_empty());
        db.apply_workflow_event(last(&db).id, 12).unwrap();
        let payload: Value = serde_json::from_str(&last(&db).payload_json).unwrap();
        assert_eq!(payload["node_key"], "bad");
    }
}

#[tokio::test]
async fn approval_survives_restart_and_binds_exact_attempt_and_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let db = gate(
        tmp.path(),
        "true",
        json!(["test_pass", "review_pass"]),
        true,
        Some(("qa", true)),
    )
    .await;
    assert_eq!(last(&db).kind, "node.gate_requested");
    let rev = revision(&db);
    drop(db);
    let db = open(tmp.path());
    let decide =
        |key: Attempt<'_>, rev: &Revision| db.decide_workflow_gate(key, rev, true, "owner", 15);
    for key in [
        Attempt { attempt: 2, ..GATE },
        Attempt {
            branch_id: "other",
            ..GATE
        },
        KEY,
    ] {
        assert!(!matches!(
            decide(key, &rev),
            Ok(WorkflowEventApplication::Applied)
        ));
    }
    let mut stale = rev.clone();
    stale.generation += 1;
    assert!(!matches!(
        decide(GATE, &stale),
        Ok(WorkflowEventApplication::Applied)
    ));
    assert!(db.list_workflow_approvals(KEY.run_id).unwrap().is_empty());
    assert_eq!(
        decide(GATE, &rev).unwrap(),
        WorkflowEventApplication::Applied
    );
    port(&db, "approved");
    assert!(!matches!(
        decide(GATE, &rev),
        Ok(WorkflowEventApplication::Applied)
    ));
    assert_eq!(db.list_workflow_approvals(KEY.run_id).unwrap().len(), 1);
    let row = graph::current_approval(&db, GATE, "gate").unwrap().unwrap();
    assert_eq!(row.revision, rev);
    assert_eq!(row.approver, "owner");
    db.apply_workflow_event(last(&db).id, 16).unwrap();
    let payload: Value = serde_json::from_str(&last(&db).payload_json).unwrap();
    assert_eq!(payload["node_key"], "good");
}

#[tokio::test]
async fn gate_can_explicitly_relax_independence_and_owner_can_reject() {
    let tmp = tempfile::tempdir().unwrap();
    let db = gate(
        tmp.path(),
        "true",
        json!(["review_pass"]),
        false,
        Some(("reviewer", true)),
    )
    .await;
    assert_eq!(last(&db).kind, "node.gate_requested");
    db.decide_workflow_gate(GATE, &revision(&db), false, "owner", 12)
        .unwrap();
    port(&db, "rejected");
    assert!(db.list_workflow_approvals(KEY.run_id).unwrap().is_empty());
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(path)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[tokio::test]
async fn git_snapshot_binds_commit_dirty_tree_and_test_copy() {
    let mut revisions = Vec::new();
    for dirty in ["first", "second"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = project(root);
        git(&path, &["init"]);
        git(&path, &["add", "artifact"]);
        git(
            &path,
            &["commit", "-m", "initial", "--date=2025-01-01T00:00:00Z"],
        );
        let commit = git(&path, &["rev-parse", "HEAD"]);
        fs::write(path.join("artifact"), dirty).unwrap();
        fs::write(path.join("untracked"), "extra").unwrap();
        let db = begin(
            root,
            json!({"snapshot":{"source":"project","kind":"git"}}),
            json!({"command":format!("test \"$(cat artifact)\" = {dirty} && test -f untracked && test ! -e .git"),"evidence":"test"}),
            json!({"prompt":"Ready?","requires":["test_pass"]}),
        );
        advance(&db, START, "ok").await;
        let stored = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
        assert!(stored.revision.hash.starts_with(&format!("git:{commit}:")));
        let tree = ember::workflow::revision_hash(
            &ember::workflow::compute_manifest(&stored.snapshot).unwrap(),
        );
        assert_eq!(stored.revision.hash, format!("git:{commit}:{tree}"));
        revisions.push(tree);
        fs::write(path.join("artifact"), "newer").unwrap();
        assert_eq!(
            fs::read(stored.snapshot.join("artifact")).unwrap(),
            dirty.as_bytes()
        );
        advance(&db, KEY, "ok").await;
        execute(&db, GATE).await;
        assert_eq!(last(&db).kind, "node.gate_requested");
    }
    assert_ne!(revisions[0], revisions[1]);
}

#[tokio::test]
async fn identical_snapshot_invalidates_pending_and_queued_gate_decisions() {
    for approved in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let db = gate(root, "true", json!(["test_pass"]), true, None).await;
        let old = revision(&db);
        assert_eq!(last(&db).kind, "node.gate_requested");
        assert_eq!(
            execute(&db, GATE).await,
            WorkflowEventApplication::Unchanged
        );
        if approved {
            db.decide_workflow_gate(GATE, &old, true, "owner", 10)
                .unwrap();
            port(&db, "approved");
        }
        // A concurrent producer publishes identical contents while the gate is pending.
        let producer = Attempt {
            attempt: 2,
            ..START
        };
        let conn = rusqlite::Connection::open(root.join("db")).unwrap();
        conn.execute_batch("UPDATE runs SET status='running' WHERE run_id='run1';
           INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status,input_json,started_at)
           VALUES ('run1','flow',1,'start','main',2,'running','{}',11);").unwrap();
        let fresh = graph::snapshot(
            &db,
            producer,
            old.generation,
            &root.join("src/project"),
            &root.join("other"),
        )
        .unwrap();
        assert_eq!(old.hash, fresh.hash);
        assert!(fresh.generation > old.generation);
        assert!(graph::current_approval(&db, GATE, "gate")
            .unwrap()
            .is_none());
        if !approved {
            assert!(db
                .decide_workflow_gate(GATE, &old, true, "owner", 12)
                .is_err());
            execute(&db, GATE).await;
            port(&db, "rejected");
        }
        db.apply_workflow_event(last(&db).id, 13).unwrap();
        let payload: Value = serde_json::from_str(&last(&db).payload_json).unwrap();
        assert_eq!(payload["node_key"], "bad");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn snapshot_rejects_symlink_and_escaping_template_sources() {
    use std::os::unix::fs::symlink;
    for source in ["project", "{{run.input.project}}"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::create_dir(root.join("outside")).unwrap();
        fs::write(root.join("outside/secret"), "invalid").unwrap();
        symlink(root.join("outside"), root.join("src/project")).unwrap();
        let db = begin(
            root,
            json!({"snapshot":{"source":source}}),
            json!({"command":"true"}),
            json!({"prompt":"Approve?"}),
        );
        execute(&db, START).await;
        db.apply_workflow_event(last(&db).id, 10).unwrap();
        assert!(graph::current_artifact(&db, KEY.run_id).unwrap().is_none());
        let nodes = db.list_node_runs(KEY.run_id).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].status, ember::store::runs::NodeRunStatus::Failed);
    }
}

#[tokio::test]
async fn new_retry_supersedes_prior_passing_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = gate(root, "true", json!(["test_pass"]), true, None).await;
    assert_eq!(last(&db).kind, "node.gate_requested");
    let old = revision(&db);
    add_attempt(root, Attempt { attempt: 2, ..KEY });
    assert!(db
        .decide_workflow_gate(GATE, &old, true, "owner", 12)
        .is_err());
    execute(&db, GATE).await;
    port(&db, "rejected");
}

#[tokio::test]
async fn command_snapshot_resolves_upstream_output_once_on_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = project(root);
    let db = begin(
        root,
        json!({}),
        json!({"command":"printf changed > project/artifact","snapshot":{"source":"{{nodes.start.output.project}}"}}),
        json!({"prompt":"Approve?"}),
    );
    advance(&db, START, "ok").await;
    assert!(graph::current_artifact(&db, KEY.run_id).unwrap().is_none());
    execute(&db, KEY).await;
    let completed = last(&db).id;
    db.apply_workflow_event(completed, 10).unwrap();
    let stored = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
    assert_eq!(stored.node_key, "check");
    assert_eq!(
        fs::read(stored.snapshot.join("artifact")).unwrap(),
        b"changed"
    );
    fs::write(path.join("artifact"), "later").unwrap();
    drop(db);
    let db = open(root);
    assert_eq!(
        db.apply_workflow_event(completed, 11).unwrap(),
        WorkflowEventApplication::Unchanged
    );
    assert_eq!(stored.revision, revision(&db));
}

#[cfg(unix)]
#[test]
fn daemon_owner_can_list_and_decide_gate_once() {
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};
    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    let db = begin(
        root,
        json!({"snapshot":{"source":"project"}}),
        json!({"command":"test -f artifact","evidence":"test"}),
        json!({"prompt":"Allow deployment?","requires":["test_pass"]}),
    );
    let ember = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ember"));
        cmd.env("EMBER_DATA_DIR", root)
            .env("EMBER_DB", root.join("db"))
            .env("EMBER_DAEMON_SOCKET", root.join("ember.sock"))
            .env("EMBER_WORKSPACE", root.join("src"))
            .env("EMBER_WORKFLOW_COMMANDS", "1")
            .env("EMBER_FAKE_MODEL", "1")
            .stdin(Stdio::null());
        cmd
    };
    let mut server = Server(
        ember()
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let before = Instant::now();
    while last(&db).kind != "node.gate_requested" {
        assert!(server.0.try_wait().unwrap().is_none());
        assert!(
            before.elapsed() < Duration::from_secs(30),
            "{:?}",
            last(&db)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let list = || {
        let out = ember().args(["run", "approvals"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Vec<Value>>(&out.stdout).unwrap()
    };
    let pending = list();
    assert_eq!(pending.len(), 1);
    let req = &pending[0];
    let rev = revision(&db);
    assert_eq!(req["run_id"], KEY.run_id);
    assert_eq!(req["node_key"], GATE.node_key);
    assert_eq!(req["branch_id"], GATE.branch_id);
    assert_eq!(req["attempt"], 1);
    assert_eq!(req["prompt"], "Allow deployment?");
    assert_eq!(req["generation"], rev.generation);
    assert_eq!(req["revision_hash"], rev.hash);
    let id = req["request_id"].as_str().unwrap();
    let decide = || {
        ember()
            .args(["run", "decide", id, "allow"])
            .output()
            .unwrap()
    };
    let approved = decide();
    assert!(approved.status.success(), "{approved:?}");
    assert!(!decide().status.success());
    assert!(list().is_empty());
    assert_eq!(db.list_workflow_approvals(KEY.run_id).unwrap().len(), 1);
}

#[tokio::test]
async fn snapshot_can_use_its_own_completed_output() {
    let tmp = tempfile::tempdir().unwrap();
    project(tmp.path());
    let db = begin(
        tmp.path(),
        json!({"snapshot":{"source":"{{nodes.start.output.project}}"}}),
        json!({"command":"true"}),
        json!({"prompt":"Ready?"}),
    );
    advance(&db, START, "ok").await;
    assert_eq!(revision(&db).generation, 1);
}

#[path = "snapshot_boundary.rs"]
mod snapshot_boundary;

#[tokio::test]
async fn failed_branch_cannot_be_masked_by_another_test_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = gate(root, "true", json!(["test_pass"]), true, None).await;
    let rev = revision(&db);
    assert_eq!(last(&db).kind, "node.gate_requested");
    let conn = rusqlite::Connection::open(root.join("db")).unwrap();
    conn.execute_batch(
        "INSERT INTO branch_groups(group_id,run_id,def_id,def_version,source_node,parent_branch_id,source_attempt,join_node,max_concurrency)
         VALUES(1,'run1','flow',1,'start','main',1,'good',2);
         INSERT INTO branch_tokens(group_id,run_id,branch_id,ordinal,edge_id,target_node,status)
         VALUES(1,'run1','parallel',0,'start-ok','check','active');"
    ).unwrap();
    let sibling = Attempt {
        branch_id: "parallel",
        ..KEY
    };
    add_attempt(root, sibling);
    graph::record_test(
        &db,
        sibling,
        &rev,
        &graph::TestResult {
            command: "false",
            exit_code: 1,
            log_path: "test.log",
            log_hash: "digest",
        },
    )
    .unwrap();
    conn.execute_batch(
        "UPDATE branch_tokens SET status='failed' WHERE branch_id='parallel';
        UPDATE node_runs SET status='succeeded',port='fail' WHERE branch_id='parallel';",
    )
    .unwrap();
    assert!(db
        .decide_workflow_gate(GATE, &rev, true, "owner", 12)
        .is_err());
    execute(&db, GATE).await;
    port(&db, "rejected");
}
