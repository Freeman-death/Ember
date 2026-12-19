//! Black-box checks against the shipped offline evaluator and daemon.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn eval(dir: &TempDir, args: &[&str]) -> Output {
    let root = dir.path();
    // env_clear removes cargo-llvm-cov's profile destination. Without it,
    // LLVM writes a .profraw into the fixture under test.
    let profiles = tempfile::tempdir().unwrap();
    let profile = std::env::var_os("LLVM_PROFILE_FILE")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| profiles.path().join("%m-%p.profraw"));
    let output = Command::new(env!("CARGO_BIN_EXE_ember"))
        .current_dir(root)
        .args(["eval"])
        .args(args)
        .env_clear()
        .env("LLVM_PROFILE_FILE", profile)
        .env("HOME", root.join("home"))
        .env("EMBER_DATA_DIR", root.join("personal"))
        .env("EMBER_DB", root.join("personal.db"))
        .env("EMBER_DAEMON_SOCKET", root.join("personal.sock"))
        .env("OPENROUTER_API_KEY", "private-canary")
        .output()
        .unwrap();
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("private-canary"));
    }
    output
}

#[test]
fn offline_rejects_missing_suite_without_creating_personal_state() {
    let dir = tempfile::tempdir().unwrap();
    let output = eval(&dir, &["run", "offline"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn lists_the_offline_tasks() {
    let out = Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(["eval", "list"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tasks: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(tasks, ["routing", "rework", "budget", "pause", "gate"]);
}

const IDS: [&str; 5] = ["routing", "rework", "budget", "pause", "gate"];

fn copy_bound_suite() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("evals");
    let target = dir.path().join("evals");
    fs::create_dir_all(target.join("suites")).unwrap();
    fs::copy(
        source.join("suites/offline.yaml"),
        target.join("suites/offline.yaml"),
    )
    .unwrap();
    for id in IDS {
        let task = Path::new("tasks").join(id);
        for name in [
            "task.yaml",
            "expected.md",
            "fixture/workflow.json",
            "verify/expected.json",
        ] {
            let file = task.join(name);
            fs::create_dir_all(target.join(file.parent().unwrap())).unwrap();
            fs::copy(source.join(&file), target.join(file)).unwrap();
        }
    }
    dir
}

#[test]
fn offline_repeats_byte_for_byte_without_touching_personal_state() {
    let dir = copy_bound_suite();
    let personal = dir.path().join("personal.db");
    fs::write(&personal, b"not a SQLite db").unwrap();
    let socket = dir.path().join("personal.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut previous = None;
    for _ in 0..2 {
        let out = eval(&dir, &["run", "offline"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rows.len(), IDS.len());
        for (row, id) in rows.iter().zip(IDS) {
            let expected = dir
                .path()
                .join("evals/tasks")
                .join(id)
                .join("verify/expected.json");
            let expected: Value = serde_json::from_slice(&fs::read(expected).unwrap()).unwrap();
            assert_eq!(row["id"], id);
            assert_eq!(row["status"], expected["status"], "{id}");
            assert_eq!(row["nodes"], expected["nodes"], "{id}");
        }
        if let Some(bytes) = previous {
            assert_eq!(out.stdout, bytes);
        }
        previous = Some(out.stdout);
        assert_eq!(fs::read(&personal).unwrap(), b"not a SQLite db");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(socket.exists());
        assert!(!dir.path().join("personal").exists());
        assert!(!dir.path().join("home").exists());
    }
}

#[test]
fn offline_detects_false_verifier_even_with_updated_checksum() {
    use sha2::{Digest, Sha256};
    let dir = copy_bound_suite();
    let task = dir.path().join("evals/tasks/routing");
    let verifier = task.join("verify/expected.json");
    let original = fs::read(&verifier).unwrap();
    let mut expected: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(expected["nodes"][0]["port"], "true");
    expected["nodes"][0]["port"] = "false".into();
    let changed = serde_json::to_vec(&expected).unwrap();
    fs::write(verifier, &changed).unwrap();
    let manifest = task.join("task.yaml");
    let body = fs::read_to_string(&manifest).unwrap();
    let old = format!("{:x}", Sha256::digest(original));
    let new = format!("{:x}", Sha256::digest(changed));
    assert!(body.contains(&old));
    fs::write(manifest, body.replace(&old, &new)).unwrap();
    let out = eval(&dir, &["run", "offline"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .to_lowercase()
            .contains("offline verifier mismatch"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn offline_checks_both_digests_before_emitting_results() {
    for name in ["fixture/workflow.json", "verify/expected.json"] {
        let dir = copy_bound_suite();
        let path = dir.path().join("evals/tasks/gate").join(name);
        let mut contents = fs::read(&path).unwrap();
        contents.push(b' ');
        fs::write(&path, contents).unwrap();
        let out = eval(&dir, &["run", "offline"]);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .to_lowercase()
                .contains("sha-256 mismatch"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
