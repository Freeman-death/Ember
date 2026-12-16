use std::path::Path;
use std::process::{Command, Output};

fn profiles(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ember"))
        .env("EMBER_DATA_DIR", dir)
        .env_remove("EMBER_DB")
        .arg("profile")
        .args(args)
        .output()
        .expect("run profile command")
}

#[test]
fn profile_selection_persists_across_invocations_and_rejects_unknown_ids() {
    let dir = tempfile::tempdir().expect("data directory");
    let list = profiles(dir.path(), &["list"]);
    assert!(list.status.success(), "{:?}", list.stderr);
    assert_eq!(String::from_utf8_lossy(&list.stdout), "* default\n");

    let db =
        rusqlite::Connection::open(dir.path().join("ember.db")).expect("open profile database");
    db.execute(
        "INSERT INTO agent_profiles (profile_id, name, system_prompt, worker_preamble)
         VALUES ('focused', 'Focused', 'Focused root', 'Focused worker')",
        [],
    )
    .expect("add second profile");
    drop(db);

    let select = profiles(dir.path(), &["use", "focused"]);
    assert!(select.status.success(), "{:?}", select.stderr);
    let unknown = profiles(dir.path(), &["use", "missing"]);
    assert!(!unknown.status.success());
    let list = profiles(dir.path(), &["list"]);
    assert!(list.status.success(), "{:?}", list.stderr);
    assert_eq!(
        String::from_utf8_lossy(&list.stdout),
        "  default\n* focused\n"
    );

    assert!(profiles(dir.path(), &["use", "default"]).status.success());
    let list = profiles(dir.path(), &["list"]);
    assert!(list.status.success(), "{:?}", list.stderr);
    assert_eq!(
        String::from_utf8_lossy(&list.stdout),
        "* default\n  focused\n"
    );
}

#[test]
fn profile_subcommand_does_not_intercept_a_one_shot_prompt() {
    let dir = tempfile::tempdir().expect("data directory");
    let result = Command::new(env!("CARGO_BIN_EXE_ember"))
        .env("EMBER_DATA_DIR", dir.path())
        .env_remove("EMBER_DB")
        .args(["--fake", "--once", "profile", "list"])
        .output()
        .expect("run one-shot prompt");
    assert!(result.status.success(), "{:?}", result.stderr);
    assert_eq!(
        String::from_utf8_lossy(&result.stdout),
        "Scripted reply to: profile list\n"
    );
}

#[cfg(feature = "security")]
#[test]
fn profile_subcommand_refuses_the_security_database_before_opening_it() {
    let personal = tempfile::tempdir().expect("personal data directory");
    let security = tempfile::tempdir().expect("security data directory");
    let security_db = security.path().join("ember.db");
    let result = Command::new(env!("CARGO_BIN_EXE_ember"))
        .env("EMBER_DATA_DIR", personal.path())
        .env("EMBER_DB", &security_db)
        .env("EMBER_SECURITY_DATA_DIR", security.path())
        .env_remove("EMBER_SECURITY_DB")
        .args(["profile", "list"])
        .output()
        .expect("run profile command");
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("MODE_SEPARATION_VIOLATED"), "{stderr}");
    assert!(!security_db.exists());
}
