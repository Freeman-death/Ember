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

#[test]
fn create_and_edit_profiles_preserve_omitted_fields_and_selection() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prompt.txt");
    let path = file.to_str().unwrap();
    let root = "First line\nRésumé\n";
    std::fs::write(&file, root).unwrap();
    let create = profiles(dir.path(), &["create", "focused", "--prompt-file", path]);
    assert!(create.status.success(), "{:?}", create.stderr);
    let db = ember::store::Db::open(&dir.path().join("ember.db")).unwrap();
    let created = db.agent_profile("focused").unwrap();
    assert_eq!(created.name, "focused");
    assert_eq!(created.system_prompt, root);
    assert_eq!(
        created.worker_preamble,
        db.agent_profile("default").unwrap().worker_preamble
    );
    assert_eq!(db.selected_agent_profile_id().unwrap(), "default");
    assert!(profiles(dir.path(), &["use", "focused"]).status.success());
    std::fs::write(&file, "Worker\n").unwrap();
    assert!(profiles(
        dir.path(),
        &[
            "edit",
            "focused",
            "--name",
            "New name",
            "--worker-preamble-file",
            path
        ]
    )
    .status
    .success());
    let edited = db.agent_profile("focused").unwrap();
    assert_eq!(edited.name, "New name");
    assert_eq!(edited.worker_preamble, "Worker\n");
    assert_eq!(edited.system_prompt, root);
    assert_eq!(db.selected_agent_profile_id().unwrap(), "focused");
    assert!(
        profiles(dir.path(), &["edit", "focused", "--prompt-file", path])
            .status
            .success()
    );
    assert_eq!(
        db.agent_profile("focused").unwrap().system_prompt,
        "Worker\n"
    );
}

#[test]
fn rejected_profile_writes_leave_existing_values_intact() {
    let dir = tempfile::tempdir().unwrap();
    let db = ember::store::Db::open(&dir.path().join("ember.db")).unwrap();
    let original = db.agent_profile("default").unwrap();
    let file = dir.path().join("prompt.txt");
    let path = file.to_str().unwrap();
    std::fs::write(&file, "private prompt").unwrap();
    for args in [
        vec!["create", "default", "--prompt-file", path],
        vec!["edit", "absent", "--name", "X"],
        vec!["edit", "default"],
        vec!["edit", "default", "--name", "X", "--name", "Y"],
        vec!["create", "new"],
        vec!["create", " ", "--prompt-file", path],
    ] {
        let out = profiles(dir.path(), &args);
        assert!(!out.status.success(), "{args:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private prompt"));
    }
    std::fs::write(&file, "  \n").unwrap();
    assert!(!profiles(
        dir.path(),
        &["edit", "default", "--name", "X", "--prompt-file", path]
    )
    .status
    .success());
    assert_eq!(db.agent_profile("default").unwrap(), original);
    assert_eq!(db.list_agent_profiles().unwrap().len(), 1);
}
