#[path = "daemon.rs"]
mod daemon;

use super::{graph, Attempt, Db};
use ember::store::runs::{NewWorkflowRun, RunMode, WorkflowEventApplication};
use ember::workflow::def::{NodeConfig, WorkflowDraft, WorkflowEdge, WorkflowGraph, WorkflowNode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const KEY: Attempt<'static> = Attempt {
    run_id: "run1",
    node_key: "check",
    branch_id: "main",
    attempt: 1,
};

fn flow(config: &Value) -> WorkflowDraft {
    let node = |key: &str, kind: &str, value: &Value| WorkflowNode {
        node_key: key.into(),
        label: key.into(),
        config: NodeConfig::parse(key, kind, &value.to_string()).unwrap(),
        break_before: false,
        pos_x: None,
        pos_y: None,
    };
    let edge = |from: &str, port: &str, to: &str| WorkflowEdge {
        edge_id: format!("{from}-{port}"),
        from_node: from.into(),
        from_port: port.into(),
        to_node: to.into(),
        max_traversals: None,
        on_exhausted: None,
    };
    WorkflowDraft {
        input_schema: None,
        settings: json!({"env_allow":["T04_WORKFLOW_*"]}),
        graph: WorkflowGraph {
            nodes: vec![
                node("start", "start", &json!({})),
                node("check", "command", config),
                node("good", "end", &json!({"outcome":"succeeded"})),
                node("bad", "end", &json!({"outcome":"failed"})),
            ],
            edges: vec![
                edge("start", "ok", "check"),
                edge("check", "ok", "good"),
                edge("check", "fail", "bad"),
            ],
        },
    }
}

fn open(root: &Path) -> Db {
    Db::open(&root.join("db"))
        .unwrap()
        .with_command_workspace(&root.join("src"), root)
        .unwrap()
}

fn last(db: &Db) -> ember::store::EventRecord {
    db.list_events(Some(KEY.run_id), 100)
        .unwrap()
        .pop()
        .unwrap()
}

async fn running(root: &Path, config: Value) -> Db {
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/artifact"), "original").unwrap();
    let db = open(root);
    let id = start(&db, &config);
    db.apply_workflow_event(id, 2).unwrap();
    db.apply_workflow_event(last(&db).id, 3).unwrap();
    db.execute_workflow_node(KEY.run_id, "start", "main", 1, 4)
        .await
        .unwrap();
    db.apply_workflow_event(last(&db).id, 5).unwrap();
    db.apply_workflow_event(last(&db).id, 6).unwrap();
    db
}

async fn execute(db: &Db, key: Attempt<'_>) -> WorkflowEventApplication {
    db.execute_workflow_node(key.run_id, key.node_key, key.branch_id, key.attempt, 7)
        .await
        .unwrap()
}

async fn complete(db: &Db, port: &str) -> Value {
    assert_eq!(execute(db, KEY).await, WorkflowEventApplication::Applied);
    let e = last(db);
    assert_eq!(e.kind, "node.completed", "{}", e.payload_json);
    let payload: Value = serde_json::from_str(&e.payload_json).unwrap();
    assert_eq!(payload["port"], port);
    db.apply_workflow_event(e.id, 8).unwrap();
    let ready: Value = serde_json::from_str(&last(db).payload_json).unwrap();
    assert_eq!(ready["node_key"], if port == "ok" { "good" } else { "bad" });
    payload["output"].clone()
}

#[tokio::test]
async fn command_output_contains_tail_not_full_log() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cmd="test \"$(cat artifact)\" = original || exit 9; awk 'BEGIN {for(i=1;i<=100000;i++)print i}'";
    let db = running(root, json!({"command":cmd,"evidence":"test"})).await;
    let revision = graph::snapshot(&db, KEY, 0, &root.join("src"), &root.join("store")).unwrap();
    let out = complete(&db, "ok").await;
    let lines = |start| {
        (start..=100000)
            .map(|n| format!("{n}\n"))
            .collect::<String>()
    };
    let path = "runs/run1/check/1.log";
    assert_eq!(
        out,
        json!({"exit_code":0,"log_path":path,"tail":lines(99951)})
    );
    let full = fs::read(root.join(path)).unwrap();
    assert_eq!(full, lines(1).as_bytes());
    drop(db);
    let db = open(root);
    assert_eq!(execute(&db, KEY).await, WorkflowEventApplication::Unchanged);
    assert_eq!(db.list_workflow_evidence(KEY.run_id).unwrap().len(), 1);
    let ev = graph::current_evidence(&db, KEY, "test").unwrap().unwrap();
    assert_eq!(ev.command, cmd);
    assert_eq!(ev.status, "pass");
    assert_eq!(ev.exit_code, Some(0));
    assert_eq!(ev.log_path.as_deref(), Some(path));
    assert_eq!(ev.log_hash.unwrap(), format!("{:x}", Sha256::digest(&full)));
    assert_eq!(ev.revision, revision);
}

#[tokio::test]
async fn command_env_allow_merges_workflow_and_global() {
    if std::env::var_os("T04_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::command_env_allow_merges_workflow_and_global",
            ])
            .env("T04_CHILD", "1")
            .env("T04_WORKFLOW_VALUE", "workflow")
            .env("T04_GLOBAL", "global")
            .env("EMBER_SHELL_ENV_ALLOW", "T04_GLOBAL")
            .env("HOME", "base")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let db=running(tmp.path(),json!({"command":r#"printf '%s' "$HOME:$T04_GLOBAL:$T04_WORKFLOW_VALUE:$T04_CHILD:$EMBER_SHELL_ENV_ALLOW""#})).await;
    assert_eq!(complete(&db, "ok").await["tail"], "base:global:workflow::");
}

#[tokio::test]
async fn failed_test_records_exact_exit_and_bounds_a_single_line() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db=running(root,json!({"command":"awk 'BEGIN {for(i=0;i<50000;i++)printf \"x\"}' >&2; exit 23","evidence":"test"})).await;
    graph::snapshot(&db, KEY, 0, &root.join("src"), &root.join("store")).unwrap();
    let out = complete(&db, "fail").await;
    assert_eq!(out["exit_code"], 23);
    assert_eq!(out["tail"], "x".repeat(8192));
    assert_eq!(
        fs::read(root.join("runs/run1/check/1.log")).unwrap(),
        vec![b'x'; 50000]
    );
    let ev = graph::current_evidence(&db, KEY, "test").unwrap().unwrap();
    assert_eq!(ev.status, "fail");
    assert_eq!(ev.exit_code, Some(23));
}

#[tokio::test]
async fn timeout_stops_descendant_and_records_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let db = running(
        tmp.path(),
        json!({"command":"sleep 30 & echo $!; wait","timeout_secs":1}),
    )
    .await;
    let before = std::time::Instant::now();
    let out = complete(&db, "fail").await;
    assert!(before.elapsed().as_secs() < 15);
    assert_eq!(out["exit_code"], -1);
    let tail = out["tail"].as_str().unwrap();
    assert!(tail.contains("timed out after 1s"));
    let pid = tail.lines().next().unwrap().parse::<i32>().unwrap();
    // Orphans can remain as zombies until PID 1 reaps them.
    while ember::sys::process::probe_pid(pid) {
        let state = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&state.stdout)
            .trim_start()
            .starts_with('Z')
        {
            break;
        }
        assert!(before.elapsed().as_secs() < 15, "descendant still running");
        tokio::task::yield_now().await;
    }
    assert!(db.list_workflow_evidence(KEY.run_id).unwrap().is_empty());
}

#[tokio::test]
async fn workspace_is_pinned_before_directory_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = running(root, json!({"command":"cat artifact; echo ok > done"})).await;
    fs::rename(root.join("src"), root.join("pinned")).unwrap();
    std::os::unix::fs::symlink(root, root.join("src")).unwrap();
    fs::write(root.join("artifact"), "decoy").unwrap();
    assert_eq!(complete(&db, "ok").await["tail"], "original");
    assert!(root.join("pinned/done").exists());
    assert!(!root.join("done").exists());
}

#[tokio::test]
async fn preexisting_log_or_symlink_cannot_redirect_or_replay_a_command() {
    for link in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let db = running(root, json!({"command":"touch ran"})).await;
        let logs = root.join("runs/run1/check");
        let outside = tempfile::tempdir().unwrap();
        if link {
            fs::create_dir_all(logs.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(outside.path(), &logs).unwrap();
        } else {
            fs::create_dir_all(&logs).unwrap();
            fs::write(logs.join("1.log"), "old").unwrap();
        }
        assert_eq!(execute(&db, KEY).await, WorkflowEventApplication::Applied);
        assert_eq!(last(&db).kind, "node.failed");
        assert!(!root.join("src/ran").exists());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        if !link {
            assert_eq!(fs::read(logs.join("1.log")).unwrap(), b"old");
        }
    }
}

fn add_attempt(root: &Path, key: Attempt<'_>) {
    rusqlite::Connection::open(root.join("db")).unwrap().execute(
        "INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status,input_json,started_at)
         VALUES('run1','flow',1,'check',?1,?2,'running','{}',6)",
        rusqlite::params![key.branch_id,key.attempt]).unwrap();
}

#[tokio::test]
async fn concurrent_branches_and_retry_never_share_logs_or_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = running(root, json!({"command":"echo $$","evidence":"test"})).await;
    let revision = graph::snapshot(&db, KEY, 0, &root.join("src"), &root.join("store")).unwrap();
    let sibling = Attempt {
        branch_id: "parallel",
        ..KEY
    };
    rusqlite::Connection::open(root.join("db")).unwrap().execute_batch(
        "INSERT INTO branch_groups(group_id,run_id,def_id,def_version,source_node,parent_branch_id,source_attempt,join_node,max_concurrency)
         VALUES(1,'run1','flow',1,'start','main',1,'good',2);
         INSERT INTO branch_tokens(group_id,run_id,branch_id,ordinal,edge_id,target_node,status)
         VALUES(1,'run1','parallel',0,'start-ok','check','active');"
    ).unwrap();
    add_attempt(root, sibling);
    let (a, b) = tokio::join!(execute(&db, KEY), execute(&db, sibling));
    assert_eq!(
        (a, b),
        (
            WorkflowEventApplication::Applied,
            WorkflowEventApplication::Applied
        )
    );
    let log = |key| {
        let ev = graph::current_evidence(&db, key, "test").unwrap().unwrap();
        assert_eq!(ev.revision, revision);
        let path = ev.log_path.unwrap();
        let bytes = fs::read(root.join(&path)).unwrap();
        assert_eq!(ev.log_hash.unwrap(), ember::workflow::sha256_hex(&bytes));
        path
    };
    let main = log(KEY);
    let other = log(sibling);
    assert_ne!(main, other);
    let retry = Attempt { attempt: 2, ..KEY };
    add_attempt(root, retry);
    assert!(graph::current_evidence(&db, KEY, "test").unwrap().is_none());
    assert!(graph::current_evidence(&db, retry, "test")
        .unwrap()
        .is_none());
    assert_eq!(execute(&db, retry).await, WorkflowEventApplication::Applied);
    assert_eq!(log(retry), "runs/run1/check/2.log");
    assert_eq!(other, log(sibling));
    assert_eq!(db.list_workflow_evidence(KEY.run_id).unwrap().len(), 3);
}

#[tokio::test]
async fn identical_resnapshot_during_command_cannot_receive_stale_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cmd = format!(
        "cd '{}' && touch entered && while [ ! -f release ]; do sleep 0.05; done",
        root.display()
    );
    let db = running(
        root,
        json!({"command":cmd,"evidence":"test","timeout_secs":15}),
    )
    .await;
    let snapshot = |generation| {
        graph::snapshot(&db, KEY, generation, &root.join("src"), &root.join("store")).unwrap()
    };
    let revision = snapshot(0);
    let refresh = async {
        let before = std::time::Instant::now();
        while !root.join("entered").exists() {
            assert!(before.elapsed().as_secs() < 10, "command never started");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let next = snapshot(revision.generation);
        assert_eq!(revision.hash, next.hash);
        assert!(revision.generation < next.generation);
        fs::write(root.join("release"), "").unwrap();
    };
    let (_, ()) = tokio::join!(execute(&db, KEY), refresh);
    assert_eq!(last(&db).kind, "node.failed");
    assert!(db.list_workflow_evidence(KEY.run_id).unwrap().is_empty());
}

fn start(db: &Db, config: &Value) -> i64 {
    db.create_workflow_definition("flow", "Commands", "", &flow(config))
        .unwrap();
    db.publish_workflow_definition("flow", 1, &Default::default())
        .unwrap();
    db.start_workflow_run(
        &NewWorkflowRun {
            run_id: KEY.run_id,
            def_id: "flow",
            def_version: 1,
            mode: RunMode::Auto,
            title: "command",
            input: &json!({}),
            settings: &json!({}),
            created_by: "test",
        },
        1,
    )
    .unwrap()
}

#[tokio::test]
async fn evidence_tests_an_isolated_copy_and_rejects_snapshot_tampering() {
    for tamper in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let db = running(
            root,
            json!({"command":"cat artifact; echo mutated > artifact","evidence":"test"}),
        )
        .await;
        graph::snapshot(&db, KEY, 0, &root.join("src"), &root.join("store")).unwrap();
        let stored = graph::current_artifact(&db, KEY.run_id)
            .unwrap()
            .unwrap()
            .snapshot
            .join("artifact");
        fs::write(root.join("src/artifact"), "live").unwrap();
        if tamper {
            fs::write(&stored, "tampered").unwrap();
            assert_eq!(execute(&db, KEY).await, WorkflowEventApplication::Applied);
            assert_eq!(last(&db).kind, "node.failed");
            assert!(db.list_workflow_evidence(KEY.run_id).unwrap().is_empty());
        } else {
            assert_eq!(complete(&db, "ok").await["tail"], "original");
            assert_eq!(fs::read(stored).unwrap(), b"original");
        }
        assert_eq!(fs::read(root.join("src/artifact")).unwrap(), b"live");
    }
}

#[test]
fn daemon_requires_explicit_command_opt_in() {
    use ember::store::runs::RunStatus;
    use std::process::{Child, Command, Stdio};
    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    for enabled in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let db = Db::open(&root.join("db")).unwrap();
        start(&db, &json!({"command":"echo executed > marker"}));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ember"));
        cmd.args(["daemon", "--foreground"])
            .current_dir(root)
            .env("EMBER_DATA_DIR", root)
            .env("EMBER_WORKSPACE", root)
            .env("EMBER_DB", root.join("db"))
            .env("EMBER_FAKE_MODEL", "1")
            .env_remove("EMBER_WORKFLOW_COMMANDS")
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if enabled {
            cmd.env("EMBER_WORKFLOW_COMMANDS", "1");
        }
        let mut daemon = Daemon(cmd.spawn().unwrap());
        let before = std::time::Instant::now();
        loop {
            let status = db.get_run(KEY.run_id).unwrap().unwrap().status;
            if matches!(status, RunStatus::Succeeded | RunStatus::Failed) {
                assert_eq!(
                    status,
                    if enabled {
                        RunStatus::Succeeded
                    } else {
                        RunStatus::Failed
                    }
                );
                break;
            }
            assert!(daemon.0.try_wait().unwrap().is_none());
            assert!(before.elapsed().as_secs() < 30, "{:?}", last(&db));
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(root.join("marker").exists(), enabled);
    }
}

#[tokio::test]
async fn interrupted_attempt_with_durable_intent_is_never_respawned() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = running(root, json!({"command":"echo once >> marker"})).await;
    let (a, b) = tokio::join!(execute(&db, KEY), execute(&db, KEY));
    assert_ne!(a, b);
    let done = last(&db);
    assert_eq!(done.kind, "node.completed");
    drop(db);
    // Reconstruct a crash after spawn but before the completion transaction,
    // with no surviving log file to protect against an accidental replay.
    let conn = rusqlite::Connection::open(root.join("db")).unwrap();
    assert_eq!(
        conn.execute("DELETE FROM events WHERE id=?1", [done.id])
            .unwrap(),
        1
    );
    fs::remove_file(root.join("runs/run1/check/1.log")).unwrap();
    let db = open(root);
    assert_eq!(last(&db).kind, "node.command_started");
    assert_eq!(execute(&db, KEY).await, WorkflowEventApplication::Applied);
    assert_eq!(last(&db).kind, "node.failed");
    assert_eq!(fs::read(root.join("src/marker")).unwrap(), b"once\n");
}

#[test]
fn publication_rejects_wildcard_and_malformed_workflow_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("db")).unwrap();
    for (index, allow) in [
        json!(["*"]),
        json!(["SAFE,*"]),
        json!([42]),
        json!("SECRET"),
    ]
    .iter()
    .enumerate()
    {
        let id = format!("bad-{index}");
        let mut draft = flow(&json!({"command":"true"}));
        draft.settings = json!({"env_allow":allow});
        db.create_workflow_definition(&id, "Commands", "", &draft)
            .unwrap();
        assert!(db
            .publish_workflow_definition(&id, 1, &Default::default())
            .is_err());
    }
}

#[tokio::test]
async fn node_cannot_extend_operator_timeout() {
    if std::env::var_os("T04_TIMEOUT_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "commands::node_cannot_extend_operator_timeout"])
            .env("T04_TIMEOUT_CHILD", "1")
            .env("EMBER_WORKFLOW_TEST_TIMEOUT_SECS", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = running(
        root,
        json!({"command":"sleep 3","timeout_secs":30,"evidence":"test"}),
    )
    .await;
    graph::snapshot(&db, KEY, 0, &root.join("src"), &root.join("store")).unwrap();
    let out = complete(&db, "fail").await;
    assert_eq!(out["exit_code"], -1);
    let ev = graph::current_evidence(&db, KEY, "test").unwrap().unwrap();
    assert_eq!(ev.exit_code, Some(-1));
    assert_eq!(ev.status, "fail");
}

#[path = "tamper.rs"]
mod tamper;

#[tokio::test]
async fn superseded_command_cannot_start() {
    let tmp = tempfile::tempdir().unwrap();
    let db = running(tmp.path(), json!({"command":"touch stale"})).await;
    add_attempt(tmp.path(), Attempt { attempt: 2, ..KEY });
    assert_eq!(execute(&db, KEY).await, WorkflowEventApplication::Unchanged);
    assert!(!tmp.path().join("src/stale").exists());
}

#[tokio::test]
async fn sibling_waiting_for_input_does_not_invalidate_command_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = running(
        root,
        json!({"command":"test ! -d injected","evidence":"test"}),
    )
    .await;
    graph::snapshot(&db, KEY, 0, &root.join("src"), &root.join("store")).unwrap();
    let stored = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
    fs::create_dir(stored.snapshot.join("injected")).unwrap();
    rusqlite::Connection::open(root.join("db"))
        .unwrap()
        .execute(
            "UPDATE runs SET status='waiting_input' WHERE run_id='run1'",
            [],
        )
        .unwrap();
    assert_eq!(execute(&db, KEY).await, WorkflowEventApplication::Applied);
    assert_eq!(last(&db).kind, "node.completed");
    assert_eq!(
        graph::current_evidence(&db, KEY, "test")
            .unwrap()
            .unwrap()
            .exit_code,
        Some(0)
    );
}

#[tokio::test]
async fn plain_command_hash_stays_in_event_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let db = running(tmp.path(), json!({"command":"printf done"})).await;
    execute(&db, KEY).await;
    let payload: Value = serde_json::from_str(&last(&db).payload_json).unwrap();
    assert_eq!(payload["log_hash"], ember::workflow::sha256_hex(b"done"));
    assert_eq!(payload["output"].as_object().unwrap().len(), 3);
}

#[cfg(unix)]
#[tokio::test]
async fn evidence_workspace_is_private_before_the_shell_starts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = running(
        root,
        json!({"command":"LC_ALL=C ls -ld . | cut -c1-10","evidence":"test"}),
    )
    .await;
    graph::snapshot(&db, KEY, 0, &root.join("src"), &root.join("store")).unwrap();
    assert_eq!(complete(&db, "ok").await["tail"], "drwx------\n");
}

#[path = "gates.rs"]
mod gates;

#[path = "rework.rs"]
mod rework;

#[tokio::test]
async fn workflow_commands_exclude_secret_names_even_when_granted() {
    if std::env::var_os("T04_SECRET_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::workflow_commands_exclude_secret_names_even_when_granted",
            ])
            .env("T04_SECRET_CHILD", "1")
            .env(
                "EMBER_SHELL_ENV_ALLOW",
                "T04_GLOBAL_*,T04_EXACT,OPENROUTER_API_KEY",
            )
            .env("T04_GLOBAL_MODE", "global")
            .env("T04_EXACT", "exact")
            .env("T04_WORKFLOW_MODE", "workflow")
            .env("T04_SAFE", "safe")
            .env("T04_UNLISTED", "unlisted")
            .env("OPENROUTER_API_KEY", "synthetic")
            .env("T04_GLOBAL_PASSWORD", "synthetic")
            .env("T04_GLOBAL_PAT", "synthetic")
            .env("T04_GLOBAL_JWT", "synthetic")
            .env("T04_WORKFLOW_DB_PWD", "synthetic")
            .env("T04_GLOBAL_AUTHOR", "writer")
            .env("T04_GLOBAL_ToKeN", "synthetic")
            .env("T04_WORKFLOW_SECRET", "synthetic")
            .env("T04_WORKFLOW_MY_WEIRD_KEY", "synthetic")
            .env("T04_CREDENTIALS", "synthetic")
            .env("LC_ACCESS_TOKEN", "synthetic")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    check_workflow_environment().await;
}

async fn check_workflow_environment() {
    let command = r#"test -z "${T04_UNLISTED+x}${OPENROUTER_API_KEY+x}${T04_GLOBAL_PASSWORD+x}${T04_GLOBAL_PAT+x}${T04_GLOBAL_JWT+x}${T04_WORKFLOW_DB_PWD+x}${T04_GLOBAL_ToKeN+x}${T04_WORKFLOW_SECRET+x}${T04_WORKFLOW_MY_WEIRD_KEY+x}${T04_CREDENTIALS+x}${LC_ACCESS_TOKEN+x}" || exit 7
test "$T04_GLOBAL_AUTHOR" = writer && test -n "$PWD" || exit 8
printf '%s' "$T04_GLOBAL_MODE:$T04_EXACT:$T04_WORKFLOW_MODE:$T04_SAFE""#;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/file"), "fixture").unwrap();
    let db = open(root);
    let run = ember::workflow::create_run(&db, "app", "Env", "owner").unwrap();
    ember::workflow::snapshot_artifact(&db, &run, &root.join("src"), &root.join("store")).unwrap();
    let ev = ember::workflow::run_test_evidence(
        &db,
        &run,
        command,
        &root.join("src"),
        &root.join("logs"),
        &Default::default(),
    )
    .unwrap();
    let mut draft = flow(&json!({"command":command}));
    draft.settings = json!({"env_allow":["T04_WORKFLOW_*","T04_CREDENTIALS","T04_SAFE"]});
    db.create_workflow_definition("flow", "Env", "", &draft)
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
                title: "Env",
                input: &json!({}),
                settings: &json!({}),
                created_by: "test",
            },
            1,
        )
        .unwrap();
    db.apply_workflow_event(id, 2).unwrap();
    db.apply_workflow_event(last(&db).id, 3).unwrap();
    db.execute_workflow_node(KEY.run_id, "start", "main", 1, 4)
        .await
        .unwrap();
    db.apply_workflow_event(last(&db).id, 5).unwrap();
    db.apply_workflow_event(last(&db).id, 6).unwrap();
    assert_eq!(
        complete(&db, "ok").await["tail"],
        "global:exact:workflow:safe"
    );
    assert_eq!(ev.status, "pass");
    assert_eq!(
        fs::read_to_string(ev.log_path.unwrap()).unwrap(),
        "global:exact::\n--- stderr ---\n"
    );
}

#[path = "command_recovery.rs"]
mod command_recovery;
