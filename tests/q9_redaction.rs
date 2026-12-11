//! T00 Q9: secrets must not appear in user/model-visible errors.
//! `ember --doctor` reports only the key length, and provider
//! transport errors must not echo the Authorization key.
//!
//! T00b B4 adds the typed-error boundaries: store, workflow,
//! workflow-tools, job-spawn, workspace-path, and the workflow CLI
//! must never leak raw SQL, absolute paths outside the workspace, or
//! secret/path-bearing underlying error messages in `Display`/`Debug`.

use std::process::Command;

const SENTINEL: &str = "sk-Q9-SENTINEL-do-not-print-0123456789";

#[test]
fn doctor_does_not_print_api_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).expect("ws");
    let out = Command::new(env!("CARGO_BIN_EXE_ember"))
        .arg("--doctor")
        .current_dir(&ws)
        .env("OPENROUTER_API_KEY", SENTINEL)
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_DATA_DIR", dir.path().join("data"))
        .env("EMBER_WORKSPACE", &ws)
        .output()
        .expect("run doctor");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Ember doctor"),
        "doctor output:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("openrouter_key: present (len="),
        "doctor should report presence+length only:\n{stdout}"
    );
    assert!(
        !stdout.contains(SENTINEL),
        "doctor leaked key in stdout:\n{stdout}"
    );
    assert!(
        !stderr.contains(SENTINEL),
        "doctor leaked key in stderr:\n{stderr}"
    );
}

#[test]
fn provider_transport_error_does_not_print_api_key() {
    use ember::provider::openrouter::OpenRouterProvider;
    use infinity_provider_protocol::ModelProvider as _;

    // Bind then drop to obtain a refused loopback port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);

    let provider =
        OpenRouterProvider::with_base_url(Some(SENTINEL.to_string()), &format!("http://{addr}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let result = runtime.block_on(async { provider.list_models().await });
    let err = result.expect_err("closed port must error");
    let shown = format!("{err} {err:?}");
    assert!(
        !shown.contains(SENTINEL),
        "provider error must not contain the api key: {shown}"
    );
}

/// Assert neither the `Display` nor the `Debug` rendering of an error
/// contains the sentinel, raw SQL, or the given absolute path.
fn assert_error_clean<E: std::fmt::Display + std::fmt::Debug>(err: &E, abs_path: &str) {
    let shown = format!("{err} {err:?}");
    assert!(
        !shown.contains(SENTINEL),
        "error leaked the sentinel: {shown}"
    );
    assert!(!shown.contains("SELECT"), "error leaked raw SQL: {shown}");
    assert!(
        !shown.contains(abs_path),
        "error leaked absolute path {abs_path}: {shown}"
    );
}

#[test]
fn store_error_conversion_drops_sql_and_secret() {
    use ember::store::SqliteStoreError;

    // A rusqlite SqlInputError carries both the raw SQL text and a
    // message; converting it must retain neither.
    let sql_err = rusqlite::Error::SqlInputError {
        error: rusqlite::ffi::Error::new(1),
        msg: format!("near \"{SENTINEL}\": syntax error"),
        sql: format!("SELECT * FROM secrets WHERE key = '{SENTINEL}'"),
        offset: 7,
    };
    let err = SqliteStoreError::from(sql_err);
    assert_error_clean(&err, "/nonexistent-q9-abs-path");

    // serde_json errors from stored data must not echo the input.
    let serde_err =
        serde_json::from_str::<serde_json::Value>(SENTINEL).expect_err("bare sentinel is not json");
    let err = SqliteStoreError::from(serde_err);
    assert_error_clean(&err, "/nonexistent-q9-abs-path");
}

#[test]
fn store_open_failures_do_not_leak_path_or_secret() {
    use ember::store::Db;

    let dir = tempfile::tempdir().expect("tempdir");

    // Parent component is a regular file: directory creation fails.
    let blocker = dir.path().join(format!("blocker-{SENTINEL}"));
    std::fs::write(&blocker, b"x").expect("blocker file");
    let db_path = blocker.join("ember.db");
    let err = Db::open(&db_path).map(|_| ()).expect_err("open must fail");
    assert_error_clean(&err, &blocker.display().to_string());
    assert_error_clean(&err, &db_path.display().to_string());

    // Garbage (non-database) file content must not be echoed either.
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    let garbage = data_dir.join("ember.db");
    std::fs::write(&garbage, SENTINEL.as_bytes()).expect("garbage db");
    let err = Db::open(&garbage)
        .map(|_| ())
        .expect_err("garbage db must fail");
    assert_error_clean(&err, &garbage.display().to_string());
}

#[test]
fn workflow_and_tool_errors_drop_io_messages() {
    use ember::store::SqliteStoreError;
    use ember::tools::errors::WorkflowToolError;
    use ember::workflow::WorkflowError;

    let abs = format!("/outside-q9/{SENTINEL}/file.txt");
    let io_err = std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("cannot open {abs} token={SENTINEL}"),
    );

    // Workflow boundary.
    let err = WorkflowError::from(io_err);
    assert_error_clean(&err, "/outside-q9");
    assert!(err.to_string().contains("filesystem operation"), "{err}");

    // Workflow-tool boundary wraps workflow/store errors unchanged.
    let io_err = std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!("cannot open {abs} token={SENTINEL}"),
    );
    let err = WorkflowToolError::from(WorkflowError::from(io_err));
    assert_error_clean(&err, "/outside-q9");

    // ...and store errors carrying would-be SQL.
    let sql_err = rusqlite::Error::SqlInputError {
        error: rusqlite::ffi::Error::new(1),
        msg: format!("near \"{SENTINEL}\""),
        sql: format!("SELECT '{SENTINEL}'"),
        offset: 7,
    };
    let err = WorkflowToolError::from(SqliteStoreError::from(sql_err));
    assert_error_clean(&err, "/outside-q9");
}

#[test]
fn workflow_manifest_errors_carry_relative_paths_only() {
    use ember::workflow::compute_manifest;

    let dir = tempfile::tempdir().expect("tempdir");
    let secret_parent = dir.path().join(SENTINEL);

    // Missing source: only the basename is shown.
    let missing = secret_parent.join("missing-src");
    let err = compute_manifest(&missing).expect_err("missing source must fail");
    assert_error_clean(&err, &missing.display().to_string());
    assert!(
        err.to_string().contains("missing-src"),
        "basename expected: {err}"
    );

    // Empty tree: only the basename is shown.
    let empty = secret_parent.join("empty-src");
    std::fs::create_dir_all(&empty).expect("empty dir");
    let err = compute_manifest(&empty).expect_err("empty tree must fail");
    assert_error_clean(&err, &empty.display().to_string());
    assert!(
        err.to_string().contains("empty-src"),
        "basename expected: {err}"
    );

    // Symlink inside the tree: only the tree-relative path is shown.
    #[cfg(unix)]
    {
        let tree = secret_parent.join("tree");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::write(tree.join("app.txt"), "x").expect("app.txt");
        std::os::unix::fs::symlink(dir.path().join("elsewhere.txt"), tree.join("link.txt"))
            .expect("symlink");
        let err = compute_manifest(&tree).expect_err("symlink must fail");
        assert_error_clean(&err, &tree.display().to_string());
        assert!(
            err.to_string().contains("link.txt"),
            "relative path expected: {err}"
        );
    }
}

#[test]
fn workflow_snapshot_error_does_not_leak_source_path() {
    use ember::store::Db;
    use ember::workflow;

    let dir = tempfile::tempdir().expect("tempdir");
    let db = Db::open(&dir.path().join("t.db")).expect("open db");
    let run_id = workflow::create_run(&db, "app", "q9", "builder").expect("create run");
    let source = dir.path().join(SENTINEL).join("missing-src");
    let store_root = dir.path().join("store");
    let err = workflow::snapshot_artifact(&db, &run_id, &source, &store_root)
        .expect_err("missing source must fail");
    assert_error_clean(&err, &source.display().to_string());
    assert!(
        err.to_string().contains("missing-src"),
        "basename expected: {err}"
    );
}

#[test]
fn workspace_escape_error_does_not_leak_absolute_paths() {
    use ember::tools::local::Workspace;

    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().join("ws");
    std::fs::create_dir_all(&ws_root).expect("ws");
    let ws = Workspace::new(ws_root.clone());

    // Absolute outside path (sentinel as a path component).
    let outside = format!("/{SENTINEL}/outside.txt");
    let err = ws.resolve_inside(&outside).expect_err("escape must fail");
    assert_error_clean(&err, &ws_root.display().to_string());
    assert!(
        !err.to_string().contains(&outside),
        "absolute input echoed: {err}"
    );
    assert!(
        err.to_string().contains("escapes workspace"),
        "escape wording expected: {err}"
    );

    // Absolute temp path outside the workspace root.
    let outside = dir.path().join(SENTINEL).join("outside.txt");
    let err = ws
        .resolve_inside(&outside.display().to_string())
        .expect_err("escape must fail");
    assert_error_clean(&err, &outside.display().to_string());
    assert_error_clean(&err, &dir.path().display().to_string());
}

#[test]
fn job_spawn_error_does_not_leak_paths() {
    use ember::store::JobRecord;
    use ember::tools::job::spawn_job_worker;

    let dir = tempfile::tempdir().expect("tempdir");
    // data_dir is a regular file, so creating the log directory fails.
    let data_file = dir.path().join(format!("data-{SENTINEL}"));
    std::fs::write(&data_file, b"x").expect("data file");
    let job = JobRecord {
        thread_id: "t1".into(),
        tool_call_id: "call-1".into(),
        provider_call_id: None,
        name: "run_delayed_job".into(),
        args_json: "{}".into(),
        status: "dispatched".into(),
        result_text: None,
        error_text: None,
        created_at: 0,
        updated_at: 0,
        delivered_at: None,
        worker_pid: None,
        executions: 0,
        label: "q9".into(),
        seconds: 1,
    };
    let db_path = dir.path().join("ember.db");
    let err = spawn_job_worker(&db_path, &data_file, &job).expect_err("spawn must fail");
    assert_error_clean(&err, &data_file.display().to_string());
    assert_error_clean(&err, &db_path.display().to_string());
}

#[test]
fn cli_workflow_open_failure_does_not_leak_db_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    // EMBER_DATA_DIR points at a regular file named with the sentinel:
    // Db::open fails creating the db directory under it.
    let data_file = dir.path().join(format!("data-{SENTINEL}"));
    std::fs::write(&data_file, b"x").expect("data file");
    let out = Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(["workflow", "status", "--run", "run-1"])
        .env("EMBER_DATA_DIR", &data_file)
        .env_remove("EMBER_DB")
        .env_remove("OPENROUTER_API_KEY")
        .output()
        .expect("run workflow cli");
    assert!(!out.status.success(), "open failure must exit nonzero");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("cannot open db"), "cli output:\n{text}");
    assert!(!text.contains(SENTINEL), "cli leaked the sentinel:\n{text}");
    assert!(
        !text.contains(&data_file.display().to_string()),
        "cli leaked the data path:\n{text}"
    );
}

#[test]
fn cli_workflow_snapshot_error_does_not_leak_source_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path().join("data");
    let run_cli = |args: &[&str]| -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_ember"))
            .args(args)
            .env("EMBER_DATA_DIR", &data)
            .env_remove("EMBER_DB")
            .env_remove("OPENROUTER_API_KEY")
            .output()
            .expect("run ember");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    };

    let (ok, out) = run_cli(&["workflow", "create", "--kind", "app", "--title", "q9"]);
    assert!(ok, "{out}");
    let run_id = out
        .split("run=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("run id")
        .to_string();

    let source = dir.path().join(SENTINEL).join("missing-src");
    let (ok, out) = run_cli(&[
        "workflow",
        "snapshot",
        "--run",
        &run_id,
        "--source",
        &source.display().to_string(),
    ]);
    assert!(!ok, "missing source must fail: {out}");
    assert!(out.contains("missing-src"), "basename expected:\n{out}");
    assert!(!out.contains(SENTINEL), "cli leaked the sentinel:\n{out}");
    assert!(
        !out.contains(&source.display().to_string()),
        "cli leaked the source path:\n{out}"
    );
    assert!(
        !out.contains(&dir.path().display().to_string()),
        "cli leaked the temp path:\n{out}"
    );
}
