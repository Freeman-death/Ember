//! The standalone daemon resumes the pilot after both scripted agents settle.
use super::*;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Server {
    fn wait_until(&mut self, condition: impl Fn() -> bool) {
        let started = Instant::now();
        while !condition() {
            assert!(self.0.try_wait().unwrap().is_none());
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "pilot daemon timed out"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

fn ember(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ember"));
    cmd.env("EMBER_DATA_DIR", root)
        .env("EMBER_DB", root.join("db"))
        .env("EMBER_DAEMON_SOCKET", root.join("ember.sock"))
        .env("EMBER_WORKSPACE", root.join("src"))
        .env("EMBER_WORKFLOW_COMMANDS", "1")
        .env("EMBER_FAKE_MODEL", "1")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::null());
    cmd
}

fn inspect(root: &Path, args: &[&str]) -> Value {
    let out = ember(root).arg("run").args(args).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[tokio::test]
async fn binary_cli_approves_only_the_reviewed_pilot_revision() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db = before_test(root, PASS).await;
    review(root, &db, "pass").await;
    let revision = rev(&db);
    let mut server = Server(
        ember(root)
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    server.wait_until(|| last(&db).kind == "node.gate_requested");
    let list = inspect(root, &["approvals"]);
    assert_eq!(list.as_array().unwrap().len(), 1);
    let request = &list[0];
    assert_eq!(request["run_id"], RUN);
    assert_eq!(request["node_key"], "approve");
    assert_eq!(request["attempt"], 1);
    assert_eq!(request["revision_hash"], revision.hash);
    assert_eq!(request["generation"], revision.generation);
    assert!(promote_to_staging(&db, key("approve"), &revision).is_err());
    let id = request["request_id"].as_str().unwrap();
    let decide = || {
        ember(root)
            .args(["run", "decide", id, "allow"])
            .output()
            .unwrap()
    };
    let output = decide();
    assert!(output.status.success(), "{output:?}");
    assert!(!decide().status.success());
    server.wait_until(|| db.get_run(RUN).unwrap().unwrap().status == RunStatus::Succeeded);
    assert_eq!(inspect(root, &["status", RUN])["status"], "succeeded");
    assert_eq!(inspect(root, &["approvals"]), json!([]));
    fs::write(root.join("src/project/artifact"), "unapproved edit").unwrap();
    let staged = promote_to_staging(&db, key("approve"), &revision).unwrap();
    assert_eq!(staged.verified_hash.as_ref(), Some(&revision.hash));
    assert_eq!(
        fs::read(Path::new(&staged.staging_path).join("artifact")).unwrap(),
        b"original"
    );
}
