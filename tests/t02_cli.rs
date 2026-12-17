use ember::daemon::lock::InstanceLock;
use std::io::BufRead;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output};

const GRAPH: &str = concat!(
    r#"{"def_id":"pilot","description":"","edges":[{"edge_id":"done","from_node":"start","from_port":"ok","max_traversals":null,"on_exhausted":null,"to_node":"end"}],"name":"Pilot","nodes":[{"break_before":false,"config":{"outcome":"succeeded"},"kind":"end","label":"","node_key":"end","pos_x":null,"pos_y":null},{"break_before":false,"config":{},"kind":"start","label":"","node_key":"start","pos_x":null,"pos_y":null}],"settings":{"precise":-3.597847523160892e-242},"version":2}"#,
    "\n"
);

fn cli(dir: &Path, socket: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(args)
        .env("EMBER_DATA_DIR", dir)
        .env("EMBER_DB", dir.join("ember.db"))
        .env("EMBER_DAEMON_SOCKET", socket)
        .output()
        .unwrap()
}

fn successful(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    output.stdout
}

fn assert_show_matches_export(show: &[u8], export: &[u8]) {
    #[derive(serde::Deserialize)]
    struct Shown<'a> {
        #[serde(borrow)]
        document: &'a serde_json::value::RawValue,
    }

    let output: Shown<'_> = serde_json::from_slice(show).unwrap();
    assert_eq!(
        output.document.get(),
        std::str::from_utf8(export).unwrap().trim_end()
    );
}

#[test]
fn offline_defs_lifecycle_preserves_canonical_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let socket = dir.join("ember.sock");
    let file = dir.join("pilot.json");
    std::fs::write(&file, GRAPH).unwrap();
    let run = |args: &[&str]| cli(dir, &socket, &[&["workflow", "defs"][..], args].concat());
    let seeded = serde_json::json!([
        {
            "def_id": "legacy-app",
            "version": 1,
            "status": "published",
            "checksum": "4501b2f0496ae470fab926d0a513706cf968f0733f13bac7058715fab447801f"
        },
        {
            "def_id": "legacy-service",
            "version": 1,
            "status": "published",
            "checksum": "02e454be2312a642d8609415df80d4bf6872b544a8d8f0ebe1d164f08d598ae5"
        }
    ]);
    assert_eq!(successful(run(&["list"])), format!("{seeded}\n").as_bytes());
    successful(run(&["import", file.to_str().unwrap()]));
    successful(run(&["validate", "pilot", "2"]));
    successful(run(&["publish", "pilot", "2"]));
    let export = successful(run(&["export", "pilot", "2"]));
    assert_eq!(export, GRAPH.as_bytes());
    assert_show_matches_export(&successful(run(&["show", "pilot", "2"])), &export);
    successful(run(&["archive", "pilot", "2"]));
    let show: serde_json::Value =
        serde_json::from_slice(&successful(run(&["show", "pilot", "2"]))).unwrap();
    assert_eq!(show["status"], "archived");
    assert_eq!(show["checksum"].as_str().unwrap().len(), 64);
}

#[test]
fn lock_held_prevents_mutating_without_a_listening_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let socket = dir.join("ember.sock");
    let file = dir.join("pilot.json");
    std::fs::write(&file, GRAPH).unwrap();
    let _lock = InstanceLock::acquire(dir, std::process::id()).unwrap();
    let output = cli(
        dir,
        &socket,
        &["workflow", "defs", "import", file.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("already running"));
    assert!(!dir.join("ember.db").exists());
}

#[test]
fn transport_failure_never_falls_back_to_local_import() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let socket = dir.join("ember.sock");
    let file = dir.join("pilot.json");
    std::fs::write(&file, GRAPH).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let peer = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("accept CLI connection: {error}"),
            }
        };
        // macOS inherits nonblocking mode from the listener.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(socket)
            .read_line(&mut line)
            .unwrap();
        line
    });
    let output = cli(
        dir,
        &socket,
        &["workflow", "defs", "import", file.to_str().unwrap()],
    );
    let line = peer.join().unwrap();
    assert!(!line.contains(file.to_str().unwrap()));
    assert_eq!(output.status.code(), Some(1));
    assert!(!dir.join("ember.db").exists());
}

#[test]
fn bare_legacy_workflow_usage_is_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let output = cli(dir.path(), &dir.path().join("ember.sock"), &["workflow"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"usage: ember workflow <create|snapshot|test|review|approve|promote|preview|external|status|verify-staging> [--run ID] ...\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attached_commands_operate_on_the_daemon_database() {
    use ember::daemon::control::{ControlConfig, ControlServer, ControlState, TurnRunner};
    use ember::store::Db;
    use std::sync::Arc;

    struct Idle;
    #[async_trait::async_trait]
    impl TurnRunner for Idle {
        fn turn_active(&self) -> bool {
            false
        }

        async fn interrupt_soft(&self) -> Result<(), String> {
            Ok(())
        }

        async fn interrupt_now(&self) -> Result<(), String> {
            Ok(())
        }
    }

    let daemon_dir = tempfile::tempdir().unwrap();
    let client_dir = tempfile::tempdir().unwrap();
    let state = ControlState::new(
        Db::open(&daemon_dir.path().join("ember.db")).unwrap(),
        Arc::new(Idle),
        daemon_dir.path().join("ember.sock"),
        "test",
    );
    let _lock = InstanceLock::acquire(daemon_dir.path(), std::process::id()).unwrap();
    let config = ControlConfig {
        socket_path: daemon_dir.path().join("ember.sock"),
    };
    let server = ControlServer::bind(&config, state.clone()).unwrap();
    let task = tokio::spawn(server.serve());
    let client_path = client_dir.path().to_owned();
    let socket = config.socket_path;
    tokio::task::spawn_blocking(move || {
        let file = client_path.join("pilot.json");
        std::fs::write(&file, GRAPH).unwrap();
        let run = |args: &[&str]| {
            cli(
                &client_path,
                &socket,
                &[&["workflow", "defs"][..], args].concat(),
            )
        };
        successful(run(&["import", file.to_str().unwrap()]));
        successful(run(&["publish", "pilot", "2"]));
        let export = successful(run(&["export", "pilot", "2"]));
        assert_eq!(export, GRAPH.as_bytes());
        assert_show_matches_export(&successful(run(&["show", "pilot", "2"])), &export);
        assert!(!client_path.join("ember.db").exists());
        successful(run(&["archive", "pilot", "2"]));
        let too_large = client_path.join("too-large.yaml");
        // The document fits the input limit. Escaping its line breaks exceeds
        // the serialized socket frame limit.
        std::fs::write(&too_large, "\n".repeat(40 * 1024)).unwrap();
        let rejected = run(&["import", too_large.to_str().unwrap()]);
        assert_eq!(rejected.status.code(), Some(1));
        assert!(String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("control limit"));
    })
    .await
    .unwrap();
    state.shutdown();
    task.await.unwrap();

    let db = Db::open(&daemon_dir.path().join("ember.db")).unwrap();
    assert_eq!(
        db.get_workflow_def_version("pilot", 2)
            .unwrap()
            .unwrap()
            .status,
        "archived"
    );
}

#[test]
fn document_limit_is_checked_before_opening_a_database() {
    use ember::workflow::interchange::MAX_DOCUMENT_BYTES;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let socket = dir.join("ember.sock");
    let file = dir.join("pilot.json");
    std::fs::write(&file, " ".repeat(MAX_DOCUMENT_BYTES + 1)).unwrap();
    let rejected = cli(
        dir,
        &socket,
        &["workflow", "defs", "import", file.to_str().unwrap()],
    );
    assert_eq!(rejected.status.code(), Some(1));
    assert!(String::from_utf8(rejected.stderr)
        .unwrap()
        .contains("input limit"));
    assert!(!dir.join("ember.db").exists());
}

#[test]
fn validate_and_publish_name_a_missing_role_without_modifying_the_draft() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let socket = dir.join("ember.sock");
    let file = dir.join("pilot.json");
    let mut document: serde_json::Value = serde_json::from_str(GRAPH).unwrap();
    document["nodes"][0]["kind"] = serde_json::json!("agent");
    document["nodes"][0]["config"] = serde_json::json!({"role":"qa"});
    document["nodes"][0]["node_key"] = serde_json::json!("agent");
    document["edges"][0]["to_node"] = serde_json::json!("agent");
    document["nodes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "node_key":"end", "kind":"end", "config":{"outcome":"succeeded"}
        }));
    document["edges"].as_array_mut().unwrap().extend([
        serde_json::json!({"edge_id":"pass","from_node":"agent","from_port":"ok","to_node":"end"}),
        serde_json::json!({"edge_id":"fail","from_node":"agent","from_port":"fail","to_node":"end"}),
    ]);
    std::fs::write(&file, serde_json::to_vec(&document).unwrap()).unwrap();
    let run = |args: &[&str]| cli(dir, &socket, &[&["workflow", "defs"][..], args].concat());
    successful(run(&["import", file.to_str().unwrap()]));
    // T05 seeds qa. An archived role must still fail both operations.
    successful(run(&["validate", "pilot", "2"]));
    let conn = rusqlite::Connection::open(dir.join("ember.db")).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE agent_roles SET status='archived' WHERE role='qa'",
            []
        )
        .unwrap(),
        1
    );
    for operation in ["validate", "publish"] {
        let rejected = run(&[operation, "pilot", "2"]);
        assert_eq!(rejected.status.code(), Some(1));
        let error = String::from_utf8(rejected.stderr).unwrap();
        assert!(error.contains("node \"agent\""), "{error}");
        assert!(error.contains("role \"qa\""), "{error}");
    }
    let row = ember::store::Db::open(&dir.join("ember.db"))
        .unwrap()
        .get_workflow_def_version("pilot", 2)
        .unwrap()
        .unwrap();
    assert_eq!(row.status, "draft");
    assert!(row.checksum.is_none());
    conn.execute("UPDATE agent_roles SET status='active' WHERE role='qa'", [])
        .unwrap();
    successful(run(&["publish", "pilot", "2"]));
}

#[test]
fn yaml_export_import_through_cli_is_byte_stable() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let json = source.path().join("pilot.json");
    let yaml = destination.path().join("pilot.yaml");
    std::fs::write(&json, GRAPH).unwrap();
    let run = |dir: &Path, args: &[&str]| {
        cli(
            dir,
            &dir.join("ember.sock"),
            &[&["workflow", "defs"][..], args].concat(),
        )
    };
    successful(run(source.path(), &["import", json.to_str().unwrap()]));
    let yaml_command = ["export", "pilot", "2", "--format", "yaml"];
    let emitted = successful(run(source.path(), &yaml_command));
    std::fs::write(&yaml, &emitted).unwrap();
    successful(run(destination.path(), &["import", yaml.to_str().unwrap()]));
    assert_eq!(successful(run(destination.path(), &yaml_command)), emitted);
    assert_eq!(
        successful(run(destination.path(), &["export", "pilot", "2"])),
        GRAPH.as_bytes()
    );
}
