use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn ember(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ember"));
    command
        .current_dir(root)
        .env("HOME", root)
        .env("EMBER_DATA_DIR", root.join("data"))
        .env("EMBER_USER_SKILLS_DIR", root.join("skills"))
        .env_remove("EMBER_DB")
        .env_remove("EMBER_WORKSPACE")
        .env_remove("EMBER_PERMISSION_MODE")
        .env_remove("EMBER_FAKE_MODEL")
        .env_remove("EMBER_ENV_FILE")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("EMBER_MODEL");
    ember::sys::process::detach(&mut command);
    command
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).unwrap()
}

fn bounded_output(command: &mut Command) -> Output {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("Ember did not finish: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn parser_errors_are_actionable_and_leave_stdout_empty() {
    let root = tempfile::tempdir().unwrap();
    for (args, message) in [
        (&["--bogus"][..], "unknown argument: --bogus"),
        (&["--once"][..], "--once requires a prompt"),
        (
            &["--once", "hello", "--model", "--fake"][..],
            "--model requires a value",
        ),
        (&["--workspace="][..], "--workspace requires a value"),
    ] {
        let output = ember(root.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(stderr(&output).contains(message), "{output:?}");
        assert!(stderr(&output).contains("ember --help"), "{output:?}");
        assert!(!stderr(&output).contains("Usage:"), "{output:?}");
    }

    let help = ember(root.path()).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(help.stderr.is_empty());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("TUI"));
    assert!(help.contains("piped"));
    assert!(help.contains("pending job"));
}

#[test]
fn bad_workspace_and_permission_fail_before_starting_a_turn() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file"), "").unwrap();
    for (args, message) in [
        (&["--permission-mode", "sometimes"][..], "--permission-mode"),
        (&["--permission-mode=sometimes"][..], "--permission-mode"),
        (&["--workspace", "missing"][..], "workspace"),
        (&["--workspace", "file"][..], "workspace"),
    ] {
        let output = ember(root.path())
            .args(["--fake", "--once", "hello"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(stderr(&output).contains(message), "{output:?}");
        assert!(!root.path().join("data").exists());
    }

    let invalid_env = ember(root.path())
        .env("EMBER_PERMISSION_MODE", "sometimes")
        .args(["--fake", "--once", "hello"])
        .output()
        .unwrap();
    assert_eq!(invalid_env.status.code(), Some(2));
    assert!(stderr(&invalid_env).contains("EMBER_PERMISSION_MODE"));
    assert!(invalid_env.stdout.is_empty());
    assert!(!root.path().join("data").exists());
}

#[test]
fn ask_without_tty_and_policy_deny_have_distinct_explanations() {
    for (mode, reason) in [
        ("ask", "cannot ask without a TTY"),
        ("deny", "permission policy denied"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let output = ember(root.path())
            .args([
                "--fake",
                "--once",
                "write file denied.txt",
                "--permission-mode",
                mode,
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(stderr(&output).contains(reason), "{output:?}");
        assert!(!stderr(&output).contains("user denied"), "{output:?}");
        assert!(!root.path().join("denied.txt").exists());
        let audit = std::fs::read_to_string(root.path().join("data/approvals.log")).unwrap();
        assert!(audit.contains("tool=write thread="), "{audit}");
        assert!(audit.contains(" decision=deny hash="), "{audit}");
    }
}

#[test]
fn once_missing_key_fails_before_startup_and_honors_provider_precedence() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let command = || {
        let mut command = ember(root.path());
        command
            .args(["--once", "hello"])
            .env("HTTPS_PROXY", "http://127.0.0.1:0")
            .env("NO_PROXY", "");
        command
    };
    let assert_missing = |cmd: &mut Command| {
        let output = bounded_output(cmd);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(stderr(&output).contains("OpenRouter configuration needed"));
        assert!(stderr(&output).contains("OPENROUTER_API_KEY"));
        assert!(!data.join("ember.db").exists());
    };

    assert_missing(&mut command());
    assert_missing(command().args(["--fake", "--provider", "openrouter"]));
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("settings.json"),
        r#"{"provider_id":"openrouter"}"#,
    )
    .unwrap();
    assert_missing(command().arg("--fake"));

    let offline = bounded_output(command().args(["--fake", "--provider", "scripted"]));
    assert!(offline.status.success(), "{offline:?}");
    assert_eq!(
        std::str::from_utf8(&offline.stdout).unwrap(),
        "Scripted reply to: hello\n"
    );
}
