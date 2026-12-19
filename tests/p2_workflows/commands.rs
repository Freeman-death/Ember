//! Command and capture cases against the published legacy-app graph.
use super::graph::{before_test, tested};
use ember::store::{now_unix, Db};
use ember::workflow::{graph, revision_hash, sha256_hex, ManifestEntry};
use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const TEST: graph::Attempt<'static> = graph::Attempt {
    run_id: "pilot",
    node_key: "test",
    branch_id: "main",
    attempt: 1,
};

fn log(db: &Db, root: &Path, code: i64) -> Vec<u8> {
    let ev = graph::current_evidence(db, TEST, "test").unwrap().unwrap();
    assert_eq!(ev.exit_code, Some(code));
    assert_eq!(ev.status, if code == 0 { "pass" } else { "fail" });
    assert_eq!(
        ev.revision,
        graph::current_artifact(db, "pilot")
            .unwrap()
            .unwrap()
            .revision
    );
    let path = ev.log_path.unwrap();
    assert_eq!(path, "runs/pilot/test/1.log");
    let bytes = fs::read(root.join(path)).unwrap();
    assert_eq!(ev.log_hash.unwrap(), sha256_hex(&bytes));
    assert_eq!(
        fs::read_dir(root.join("runs/pilot/test")).unwrap().count(),
        1
    );
    bytes
}

#[tokio::test]
async fn noisy_workflow_keeps_complete_ordered_log_and_revision_hash() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let db = tested(
        root,
        "head -c 1048576 /dev/zero && { head -c 1048576 /dev/zero; printf tail; } >&2",
    )
    .await;
    let bytes = log(&db, root, 0);
    assert_eq!(bytes.len(), 2097156);
    assert!(bytes[..2097152].iter().all(|b| *b == 0));
    assert_eq!(&bytes[2097152..], b"tail");
}

#[tokio::test]
async fn sha256_vectors_and_manifest_bind_real_graph_bytes() {
    let tmp = tempdir().unwrap();
    let db = tested(tmp.path(), "printf abc").await;
    assert_eq!(
        sha256_hex(&log(&db, tmp.path(), 0)),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let art = graph::current_artifact(&db, "pilot").unwrap().unwrap();
    assert_eq!(
        art.revision.hash,
        revision_hash(&[ManifestEntry {
            path: "artifact".into(),
            size: 8,
            sha256: sha256_hex(b"original"),
        }])
    );
}

#[tokio::test]
async fn environment_and_timeout_are_enforced_in_command_child() {
    if std::env::var_os("EMBER_P2_CHILD").is_none() {
        for grant in ["", "CARGO_HOME"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::environment_and_timeout_are_enforced_in_command_child",
                ])
                .env("EMBER_P2_CHILD", "yes")
                .env("EMBER_WORKFLOW_TEST_TIMEOUT_SECS", "1")
                .env("CARGO_HOME", "/q6/real-cargo-home")
                .env("EMBER_SHELL_ENV_ALLOW", grant)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
        return;
    }
    let tmp = tempdir().unwrap();
    let db = tested(tmp.path(), r#"printf '%s' "$CARGO_HOME""#).await;
    let expected = if std::env::var("EMBER_SHELL_ENV_ALLOW").unwrap().is_empty() {
        ""
    } else {
        "/q6/real-cargo-home"
    };
    assert_eq!(log(&db, tmp.path(), 0), expected.as_bytes());
    let tmp = tempdir().unwrap();
    let start = Instant::now();
    let db = tested(tmp.path(), "sleep 30").await;
    assert!(start.elapsed() < Duration::from_secs(15));
    assert!(String::from_utf8(log(&db, tmp.path(), -1))
        .unwrap()
        .contains("timed out after 1s"));
}

#[tokio::test]
async fn failed_capture_leaves_no_evidence_or_spool() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let db = before_test(root, "exit 0").await;
    let art = graph::current_artifact(&db, "pilot").unwrap().unwrap();
    fs::rename(&art.snapshot, root.join("moved")).unwrap();
    db.execute_workflow_node("pilot", "test", "main", 1, now_unix())
        .await
        .unwrap();
    let events = db.list_events(Some("pilot"), 100).unwrap();
    assert_eq!(events.last().unwrap().kind, "node.failed");
    assert!(db.list_workflow_evidence("pilot").unwrap().is_empty());
    assert!(!root.join("runs/pilot/test/1.log").exists());
}

#[tokio::test]
async fn failed_evidence_insert_removes_published_log() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let db = before_test(root, "printf evidence").await;
    let conn = rusqlite::Connection::open(root.join("db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_evidence BEFORE INSERT ON workflow_evidence
        BEGIN SELECT RAISE(ABORT, 'fixture rejection'); END;",
    )
    .unwrap();
    assert!(db
        .execute_workflow_node("pilot", "test", "main", 1, now_unix())
        .await
        .is_err());
    assert!(db.list_workflow_evidence("pilot").unwrap().is_empty());
    assert_eq!(
        fs::read_dir(root.join("runs/pilot/test")).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn simultaneous_large_streams_preserve_every_byte() {
    let tmp = tempdir().unwrap();
    let db = tested(tmp.path(), r"head -c 1048576 /dev/zero & { head -c 1048576 /dev/zero | tr '\000' X; printf tail; } >&2 & wait").await;
    let bytes = log(&db, tmp.path(), 0);
    assert_eq!(bytes.len(), 2097156);
    for value in [0, b'X'] {
        assert_eq!(bytes.iter().filter(|&&b| b == value).count(), 1048576);
    }
    assert!(bytes.windows(4).any(|s| s == b"tail"));
}

#[tokio::test]
async fn spawn_error_after_reservation_cleans_only_this_attempt() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let db = before_test(root, "echo invalid\0argument").await;
    db.execute_workflow_node("pilot", "test", "main", 1, now_unix())
        .await
        .unwrap();
    assert_eq!(
        db.list_events(Some("pilot"), 100)
            .unwrap()
            .last()
            .unwrap()
            .kind,
        "node.failed"
    );
    assert!(db.list_workflow_evidence("pilot").unwrap().is_empty());
    assert_eq!(
        fs::read_dir(root.join("runs/pilot/test")).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn failed_completion_commit_removes_unpublished_log() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let db = before_test(root, "printf captured").await;
    let conn = rusqlite::Connection::open(root.join("db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_event BEFORE INSERT ON events
        WHEN NEW.kind='node.completed' BEGIN SELECT RAISE(ABORT, 'fixture rejection'); END;",
    )
    .unwrap();
    assert!(db
        .execute_workflow_node("pilot", "test", "main", 1, now_unix())
        .await
        .is_err());
    assert!(db.list_workflow_evidence("pilot").unwrap().is_empty());
    assert_eq!(
        fs::read_dir(root.join("runs/pilot/test")).unwrap().count(),
        0
    );
}

#[test]
fn interrupted_approval_never_leaves_a_usable_grant() {
    use ember::workflow::{approve, promote_to_staging, status_summary};
    for (operation, failure) in [
        ("INSERT ON workflow_approvals", "ABORT, 'private-marker'"),
        (
            "UPDATE OF status ON workflow_stages",
            "ABORT, 'private-marker'",
        ),
        (
            "UPDATE OF status ON workflow_runs",
            "ABORT, 'private-marker'",
        ),
        ("UPDATE OF status ON workflow_stages", "IGNORE"),
        ("UPDATE OF status ON workflow_runs", "IGNORE"),
    ] {
        let (tmp, db, app, store) = super::fixture_app();
        let (run, rev) = super::gated_app_run(&db, &app, &store);
        let path = tmp.path().join("data/ember.db");
        let before = status_summary(&db, &run).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TRIGGER interrupt_grant BEFORE {operation}
             BEGIN SELECT RAISE({failure}); END;"
        ))
        .unwrap();
        let err = approve(&db, &run, "staging_deploy", "operator", &rev).unwrap_err();
        assert!(!err.to_string().contains("private-marker"));
        drop(db);
        conn.execute_batch("DROP TRIGGER interrupt_grant;").unwrap();
        drop(conn);

        let db = Db::open(&path).unwrap();
        assert!(
            db.list_workflow_approvals(&run).unwrap().is_empty(),
            "{operation}"
        );
        assert_eq!(status_summary(&db, &run).unwrap(), before);
        let staging = store.join("staging");
        assert!(promote_to_staging(&db, &run, &staging).is_err());
        assert!(!staging.join(&run).exists());
        approve(&db, &run, "staging_deploy", "operator", &rev).unwrap();
        assert_eq!(db.list_workflow_approvals(&run).unwrap().len(), 1);
        promote_to_staging(&db, &run, &staging).unwrap();
    }
}
