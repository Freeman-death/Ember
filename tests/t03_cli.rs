//! End-to-end T03 acceptance against the shipping daemon and CLI binaries.
#![cfg(unix)]

use ember::store::runs::{NodeRunStatus, RunStatus};
use ember::store::Db;
use ember::workflow::def::{NodeConfig, WorkflowDraft, WorkflowEdge, WorkflowGraph, WorkflowNode};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn ember(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ember"));
    cmd.env("EMBER_DATA_DIR", dir)
        .env("EMBER_DB", dir.join("ember.db"))
        .env("EMBER_DAEMON_SOCKET", dir.join("ember.sock"))
        .env("EMBER_FAKE_MODEL", "1")
        .stdin(Stdio::null());
    cmd
}

fn draft() -> WorkflowDraft {
    let node = |key: &str, kind: &str, config: &str| WorkflowNode {
        node_key: key.into(),
        label: key.into(),
        config: NodeConfig::parse(key, kind, config).unwrap(),
        break_before: false,
        pos_x: None,
        pos_y: None,
    };
    WorkflowDraft {
        input_schema: None,
        settings: json!({}),
        graph: WorkflowGraph {
            nodes: vec![
                node("begin", "start", "{}"),
                node("finish", "end", r#"{"outcome":"succeeded"}"#),
            ],
            edges: vec![WorkflowEdge {
                edge_id: "edge".into(),
                from_node: "begin".into(),
                from_port: "ok".into(),
                to_node: "finish".into(),
                max_traversals: None,
                on_exhausted: None,
            }],
        },
    }
}

fn publish(db: &Db) {
    let draft = draft();
    db.create_workflow_definition("flow", "Flow", "", &draft)
        .unwrap();
    db.publish_workflow_definition("flow", 1, &BTreeSet::new())
        .unwrap();
}

struct Server {
    child: Child,
    dir: tempfile::TempDir,
    db: Db,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn launch() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("ember.db")).unwrap();
        publish(&db);
        let child = ember(dir.path())
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let server = Self { child, dir, db };
        server.wait(|| {
            std::os::unix::net::UnixStream::connect(server.dir.path().join("ember.sock")).is_ok()
        });
        server
    }
    fn wait(&self, probe: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !probe() {
            assert!(
                Instant::now() < deadline,
                "daemon did not reach expected state"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    fn run(&self, args: &[&str]) -> String {
        let out = ember(self.dir.path())
            .env("EMBER_DB", self.dir.path().join("client.db"))
            .arg("run")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty());
        assert!(!self.dir.path().join("client.db").exists());
        String::from_utf8(out.stdout).unwrap()
    }
    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.run(args)).unwrap()
    }
    fn status(&self, id: &str, status: RunStatus) {
        self.wait(|| self.db.get_run(id).unwrap().unwrap().status == status);
    }
}

#[test]
fn auto_run_and_inspection_use_daemon_database() {
    let server = Server::launch();
    let start = server.json(&["start", "flow", "--input", r#"{"secret":"private-data"}"#]);
    let id = start["run_id"].as_str().unwrap();
    assert_eq!(start["def_version"], 1);
    server.status(id, RunStatus::Succeeded);
    let status = server.json(&["status", id]);
    assert_eq!(status["status"], "succeeded");
    assert_eq!(status["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(server.json(&["list"])["runs"][0]["run_id"], id);
    let graph = server.run(&["graph", id]);
    assert!(graph.is_ascii());
    assert!(graph.contains("begin --ok--> finish"), "{graph}");
    assert!(graph.contains("finish [succeeded]"), "{graph}");
    let logs = server.json(&["logs", id, "begin"]);
    assert_eq!(logs["attempts"][0]["status"], "succeeded");
    assert!(!format!("{logs}{graph}{status}").contains("private-data"));
    assert!(server
        .db
        .get_run(id)
        .unwrap()
        .unwrap()
        .input_json
        .contains("private-data"));
}

#[test]
fn step_continue_and_rerun_preserve_attempt_and_pause_successor() {
    let server = Server::launch();
    let file = server.dir.path().join("input.json");
    std::fs::write(&file, r#"{"value":7}"#).unwrap();
    let start = server.json(&[
        "start",
        "flow",
        "--mode",
        "step",
        "--input",
        file.to_str().unwrap(),
    ]);
    let id = start["run_id"].as_str().unwrap();
    server.status(id, RunStatus::WaitingInput);
    let nodes = || server.db.list_node_runs(id).unwrap();
    assert_eq!(nodes().len(), 1);
    server.json(&["continue", id, "begin", "--branch-id", "main"]);
    server.wait(|| {
        nodes()
            .iter()
            .any(|a| a.node_key == "finish" && a.status == NodeRunStatus::AwaitingContinue)
    });
    let original = nodes().into_iter().find(|a| a.node_key == "begin").unwrap();
    assert_eq!(original.status, NodeRunStatus::Succeeded);
    assert_eq!(original.input_json.as_deref(), Some(r#"{"value":7}"#));
    let prompt = server.dir.path().join("prompt");
    std::fs::write(&prompt, "private override\n").unwrap();
    server.json(&[
        "rerun",
        id,
        "begin",
        "--prompt-file",
        prompt.to_str().unwrap(),
        "--role-version",
        "7",
        "--branch-id",
        "main",
    ]);
    server.wait(|| {
        nodes().iter().any(|a| {
            a.node_key == "finish" && a.attempt == 2 && a.status == NodeRunStatus::AwaitingContinue
        })
    });
    let attempts = nodes();
    assert!(attempts.contains(&original));
    let second = attempts
        .iter()
        .find(|a| a.node_key == "begin" && a.attempt == 2)
        .unwrap();
    assert_eq!(
        second.prompt_override.as_deref(),
        Some("private override\n")
    );
    assert_eq!(second.role_version, Some(7));
    let receipts = server
        .db
        .list_events(Some(id), 100)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "user.command")
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 2);
    assert!(receipts
        .iter()
        .all(|event| event.status == "done" && !event.payload_json.contains("private override")));
    let logs = server.json(&["logs", id, "begin"]);
    assert_eq!(logs["attempts"].as_array().unwrap().len(), 2);
    assert!(!logs.to_string().contains("private override"));
    server.json(&["continue", id]);
    server.status(id, RunStatus::Succeeded);
}

#[test]
fn pause_resume_cancel_and_skip_mode_control_held_work() {
    let server = Server::launch();
    let step = || {
        let start = server.json(&["start", "flow", "--mode", "step"]);
        let id = start["run_id"].as_str().unwrap().to_owned();
        server.status(&id, RunStatus::WaitingInput);
        id
    };
    let first = step();
    assert_eq!(server.json(&["pause", &first])["paused"], true);
    server.status(&first, RunStatus::Paused);
    assert_eq!(server.json(&["resume", &first])["paused"], false);
    server.status(&first, RunStatus::WaitingInput);
    server.json(&["cancel", &first]);
    server.status(&first, RunStatus::Cancelled);

    let second = step();
    server.json(&[
        "skip",
        &second,
        "begin",
        "--port",
        "ok",
        "--branch-id",
        "main",
    ]);
    server.wait(|| {
        server
            .db
            .list_node_runs(&second)
            .unwrap()
            .iter()
            .any(|a| a.node_key == "begin" && a.status == NodeRunStatus::Skipped)
    });
    server.json(&["mode", &second, "auto"]);
    server.status(&second, RunStatus::Succeeded);
}

#[test]
fn unavailable_daemon_never_falls_back_to_local_execution() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let db = Db::open(&path).unwrap();
    publish(&db);
    let out = ember(dir.path())
        .args(["run", "start", "flow"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(db.list_events(None, 100).unwrap().is_empty());
    let count: i64 = rusqlite::Connection::open(path)
        .unwrap()
        .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn socket_rejects_invalid_mode_before_start_without_echoing_input() {
    use ember::daemon::protocol::{Response, ResponseEnvelope, PROTOCOL_VERSION};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let server = Server::launch();
    let mut socket = UnixStream::connect(server.dir.path().join("ember.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = json!({"v":PROTOCOL_VERSION,"id":"run-invalid","cmd":"run.start",
        "def_id":"flow","mode":"private-mode","input":{"credential":"test-secret"}});
    writeln!(socket, "{request}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    let reply: ResponseEnvelope = serde_json::from_str(&line).unwrap();
    assert_eq!(reply.id, "run-invalid");
    assert!(matches!(reply.body, Response::Error { .. }));
    assert!(!line.contains("private-mode") && !line.contains("test-secret"));
    assert_eq!(server.json(&["list"])["runs"], json!([]));
}

#[test]
fn rejected_skip_leaves_held_attempt_and_no_receipt() {
    let server = Server::launch();
    let start = server.json(&["start", "flow", "--mode", "step"]);
    let id = start["run_id"].as_str().unwrap();
    server.status(id, RunStatus::WaitingInput);
    let before = server.db.list_node_runs(id).unwrap();
    let out = ember(server.dir.path())
        .args(["run", "skip", id, "begin", "--port", "unknown"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(server.db.list_node_runs(id).unwrap(), before);
    assert!(!server
        .db
        .list_events(Some(id), 100)
        .unwrap()
        .iter()
        .any(|event| event.kind == "user.command"));
}

#[test]
fn misspelled_selector_never_continues_the_first_held_node() {
    use ember::daemon::protocol::{parse_request, IncomingError, PROTOCOL_VERSION};
    let request = json!({"v":PROTOCOL_VERSION, "id":"typo", "cmd":"run.continue",
        "run_id":"r", "node_ky":"other"});
    assert_eq!(
        parse_request(&request.to_string()),
        Err(IncomingError::Malformed)
    );
}

#[test]
fn start_selects_latest_published_version_and_refuses_archived_only() {
    let server = Server::launch();
    let draft = draft();
    server
        .db
        .edit_workflow_definition("flow", 1, &draft)
        .unwrap();
    let start = || server.json(&["start", "flow", "--mode", "step"]);
    assert_eq!(start()["def_version"], 1);
    server
        .db
        .publish_workflow_definition("flow", 2, &BTreeSet::new())
        .unwrap();
    let pinned = start();
    assert_eq!(pinned["def_version"], 2);
    for version in [2, 1] {
        server
            .db
            .archive_workflow_definition("flow", version)
            .unwrap();
    }
    let out = ember(server.dir.path())
        .args(["run", "start", "flow"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(server.json(&["list"])["runs"].as_array().unwrap().len(), 2);
    let id = pinned["run_id"].as_str().unwrap();
    server.status(id, RunStatus::WaitingInput);
    assert_eq!(server.json(&["status", id])["def_version"], 2);
}
