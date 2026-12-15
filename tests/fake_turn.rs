use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn fake_read_keeps_case_and_following_prompt_starts_a_new_turn() {
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("README.md"), "case fixture").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ember"))
        .arg("--fake")
        .env("EMBER_DATA_DIR", data.path())
        .env("EMBER_WORKSPACE", workspace.path())
        .env("EMBER_USER_SKILLS_DIR", data.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all("İ READ FILE README.md\nhello again\n/exit\n".as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(result.status.success());
    assert!(stdout.contains("case fixture"), "{stdout}");
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.contains("README.md"), "{stderr}");
    assert!(
        stdout.contains("Scripted reply to: hello again"),
        "{stdout}"
    );
    assert_eq!(stdout.matches("Scripted continuation").count(), 1);
}
