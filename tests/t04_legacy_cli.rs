use ember::{store::Db, workflow};
use std::process::Command;
use tempfile::TempDir;

#[test]
fn legacy_failure_is_terminal_and_private() {
    let tmp = TempDir::new().unwrap();
    let db = Db::open(&tmp.path().join("ember.db")).unwrap();
    let run = workflow::create_run(&db, "service", "test", "owner").unwrap();
    for verb in ["preview", "external"] {
        let out = Command::new(env!("CARGO_BIN_EXE_ember"))
            .args([
                "workflow",
                verb,
                "--run",
                &run,
                "--action",
                "private-canary",
            ])
            .env("EMBER_DATA_DIR", tmp.path())
            .env_remove("EMBER_DB")
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("deprecated"));
    }
    let events = db.list_events(Some(&run), 20).unwrap();
    assert_eq!(events.len(), 2);
    for e in events {
        assert_eq!(e.kind, "user.command");
        assert_eq!(e.status, "failed");
        assert!(!e.payload_json.contains("private-canary"));
        assert_eq!(e.last_error.as_deref(), Some("legacy_workflow_failed"));
    }
}
