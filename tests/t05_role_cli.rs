use std::process::Command;
#[test]
fn edits_are_versioned_and_stale_import_cannot_overwrite() {
    let temp = tempfile::tempdir().unwrap();
    let roles = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ember"))
            .env("EMBER_DATA_DIR", temp.path())
            .env("EMBER_DB", temp.path().join("test.db"))
            .arg("roles")
            .args(args)
            .output()
            .unwrap()
    };
    let exported = roles(&["export", "engineer"]);
    assert!(exported.status.success());
    let mut value: serde_json::Value = serde_json::from_slice(&exported.stdout).unwrap();
    value["system_prompt"] = "new instructions".into();
    let file = temp.path().join("role.json");
    std::fs::write(&file, value.to_string()).unwrap();
    let edit = ["edit", "engineer", file.to_str().unwrap()];
    assert!(roles(&edit).status.success());
    assert!(!roles(&edit).status.success());
    let diff = roles(&["diff", "engineer", "1", "2"]);
    assert!(diff.status.success());
    let changes: serde_json::Value = serde_json::from_slice(&diff.stdout).unwrap();
    assert_eq!(changes["system_prompt"]["after"], "new instructions");
    assert!(changes.get("tools_json").is_none());
}
