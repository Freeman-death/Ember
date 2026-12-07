//! P0 restart-and-resume proof, end to end through the real `ember` binary.
//!
//! Scenario:
//! 1. Spawn `ember --fake --once "<prompt containing 'delayed job'>"` with a
//!    unique temp data dir + workspace. The scripted provider calls
//!    `run_delayed_job` with `seconds=2, label="proof"`; the job row is
//!    persisted in SQLite and a detached worker process is spawned.
//! 2. While that job is still pending/running (row present, worker pid set,
//!    `delivered_at IS NULL`), SIGKILL the agent process.
//! 3. Restart with `--resume`: the worker's result must be delivered into
//!    the thread exactly once and the scripted continuation must be printed.
//! 4. SQLite must show exactly one job row for the thread with
//!    `executions == 1`, `delivered_at NOT NULL`, `status == 'done'`.
//! 5. A second `--resume` must report nothing to resume and must not create
//!    another job, clear `delivered_at`, or bump `executions`.
//!
//! The worker sleeps only 2s (scripted args), so step 2 polls the ledger
//! every 25ms and kills the moment a pending row with a worker pid appears.
//! If the agent hangs (known risk: turn-end detection after tool calls),
//! the resume steps use bounded waits and panic with the captured
//! stdout/stderr instead of hanging the test suite forever.

use rusqlite::{params, Connection, OpenFlags};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How long to poll for the delayed-job row to appear (worker sleeps 2s,
/// but process startup + dispatch can take longer on a loaded machine).
const PENDING_POLL_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Bounded wait for a `--resume` process. A correct run finishes in a few
/// seconds (<=2s worker remainder + startup + one scripted continuation).
const RESUME_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
struct JobRow {
    thread_id: String,
    tool_call_id: String,
    status: String,
    executions: i64,
    delivered_at: Option<i64>,
    label: String,
    result_text: Option<String>,
    worker_pid: Option<i64>,
}

fn read_lossy(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| format!("<unreadable {:?}: {}>", path, e))
}

/// Extract `"thread_id": "<value>"` from settings.json without needing a
/// JSON dependency in the test crate (value is a plain UUID-shaped string).
fn read_thread_id(settings_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(settings_path).ok()?;
    let key = "\"thread_id\"";
    let pos = text.find(key)?;
    let rest = &text[pos + key.len()..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = rest[1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            _ => out.push(c),
        }
    }
    None
}

fn open_db_readonly(db_path: &Path) -> Result<Connection, rusqlite::Error> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _ = conn.busy_timeout(Duration::from_millis(1_000));
    Ok(conn)
}

fn query_jobs(conn: &Connection) -> Result<Vec<JobRow>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT thread_id, tool_call_id, status, executions, delivered_at, label, result_text, worker_pid \
         FROM jobs ORDER BY created_at ASC, tool_call_id ASC",
    )?;
    let rows = stmt.query_map(params![], |r| {
        Ok(JobRow {
            thread_id: r.get(0)?,
            tool_call_id: r.get(1)?,
            status: r.get(2)?,
            executions: r.get(3)?,
            delivered_at: r.get(4)?,
            label: r.get(5)?,
            result_text: r.get(6)?,
            worker_pid: r.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn spawn_ember(
    data_dir: &Path,
    workspace: &Path,
    args: &[String],
    stdout_path: &Path,
    stderr_path: &Path,
) -> Child {
    let stdout_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(stdout_path)
        .expect("create stdout capture file");
    let stderr_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(stderr_path)
        .expect("create stderr capture file");
    Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(args)
        .current_dir(workspace)
        .env("EMBER_DATA_DIR", data_dir)
        // Pin every other Ember env knob so the host environment cannot
        // redirect the DB, pick a live model/provider, or shorten turns.
        .env_remove("EMBER_DB")
        .env_remove("EMBER_WORKSPACE")
        .env_remove("EMBER_PERMISSION_MODE")
        .env_remove("EMBER_FAKE_MODEL")
        .env_remove("EMBER_MODEL")
        .env_remove("EMBER_TURN_TIMEOUT_SECS")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn ember binary")
}

/// Wait for `child` to exit, up to `timeout`. On timeout, kill it and panic
/// with the captured output as evidence (this is how a hang in the agent
/// must be reported, not worked around).
fn wait_for_exit(
    child: &mut Child,
    timeout: Duration,
    label: &str,
    stdout_path: &Path,
    stderr_path: &Path,
) -> ExitStatus {
    let started = Instant::now();
    loop {
        match child.try_wait().expect("try_wait on ember child") {
            Some(status) => return status,
            None => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "{label} did not exit within {timeout:?}; killed it after the timeout.\n\
                         --- stdout ({:?}) ---\n{}\n--- stderr ({:?}) ---\n{}",
                        stdout_path,
                        read_lossy(stdout_path),
                        stderr_path,
                        read_lossy(stderr_path)
                    );
                }
                std::thread::sleep(WAIT_POLL_INTERVAL);
            }
        }
    }
}

/// Poll the ledger while the first agent process runs, until the delayed
/// job row exists for the saved thread in a pending state
/// (`dispatched`/`running`, worker pid set, not yet delivered).
fn poll_for_pending_job(
    child: &mut Child,
    db_path: &Path,
    settings_path: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
) -> (JobRow, String) {
    let deadline = Instant::now() + PENDING_POLL_TIMEOUT;
    let mut conn: Option<Connection> = None;
    let mut last_thread_id: Option<String> = None;
    let mut last_rows: Vec<JobRow> = Vec::new();
    loop {
        if let Some(status) = child.try_wait().expect("try_wait on first ember") {
            panic!(
                "ember exited (status {status}) before dispatching a delayed job.\n\
                 --- stdout ---\n{}\n--- stderr ---\n{}\n--- jobs so far ---\n{:?}",
                read_lossy(stdout_path),
                read_lossy(stderr_path),
                last_rows
            );
        }
        if let Some(tid) = read_thread_id(settings_path) {
            last_thread_id = Some(tid);
        }
        if conn.is_none() && db_path.exists() {
            match open_db_readonly(db_path) {
                Ok(c) => conn = Some(c),
                Err(_) => { /* DB file still being created; retry next tick. */ }
            }
        }
        if let Some(c) = &conn {
            // Each autocommit SELECT sees the latest committed WAL state,
            // including rows written by the agent and the detached worker.
            if let Ok(rows) = query_jobs(c) {
                last_rows = rows.clone();
                if let Some(tid) = &last_thread_id {
                    if let Some(row) = rows.iter().find(|r| {
                        &r.thread_id == tid
                            && r.delivered_at.is_none()
                            && (r.status == "dispatched" || r.status == "running")
                            && r.worker_pid.is_some()
                    }) {
                        return (row.clone(), tid.clone());
                    }
                }
            }
            // Err = jobs table not created yet (agent still starting) or a
            // transient lock; keep polling until the deadline.
        }
        if Instant::now() > deadline {
            panic!(
                "timed out after {PENDING_POLL_TIMEOUT:?} waiting for a pending/running delayed-job \
                 row with a worker pid (saved thread_id={last_thread_id:?}).\n\
                 --- jobs so far ---\n{last_rows:?}\n\
                 --- stdout ---\n{}\n--- stderr ---\n{}",
                read_lossy(stdout_path),
                read_lossy(stderr_path)
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn assert_final_db(db_path: &Path, thread_id: &str, context: &str) -> JobRow {
    let conn = open_db_readonly(db_path)
        .unwrap_or_else(|e| panic!("{context}: cannot open db {:?}: {e}", db_path));
    let rows =
        query_jobs(&conn).unwrap_or_else(|e| panic!("{context}: cannot query jobs table: {e};"));
    let mine: Vec<&JobRow> = rows.iter().filter(|r| r.thread_id == thread_id).collect();
    assert_eq!(
        mine.len(),
        1,
        "{context}: expected exactly one job row for thread {thread_id}, found {}. All rows: {rows:?}",
        mine.len()
    );
    let row = mine[0].clone();
    assert_eq!(
        row.executions, 1,
        "{context}: expected executions == 1 (job must run exactly once), got {row:?}"
    );
    assert!(
        row.delivered_at.is_some(),
        "{context}: expected delivered_at NOT NULL, got {row:?}"
    );
    assert_eq!(
        row.status, "done",
        "{context}: expected status == 'done', got {row:?}"
    );
    assert_eq!(
        row.label, "proof",
        "{context}: expected scripted job label 'proof', got {row:?}"
    );
    assert!(
        row.result_text
            .as_deref()
            .is_some_and(|t| t.contains("delayed job 'proof' completed")),
        "{context}: expected a completed-result text for the 'proof' job, got {row:?}"
    );
    row
}

#[test]
fn p0_restart_resume_delayed_job_exactly_once() {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let workspace = tempfile::tempdir().expect("temp workspace dir");
    let data_path: PathBuf = data_dir.path().to_path_buf();
    let ws_path: PathBuf = workspace.path().to_path_buf();
    let db_path = data_path.join("ember.db");
    let settings_path = data_path.join("settings.json");
    let ws_arg = ws_path.to_string_lossy().into_owned();

    // --- 1. First run: dispatch the delayed job ---------------------------
    let once_stdout = data_path.join("once.stdout.txt");
    let once_stderr = data_path.join("once.stderr.txt");
    let mut child = spawn_ember(
        &data_path,
        &ws_path,
        &[
            "--fake".to_string(),
            "--permission-mode".to_string(),
            "allow".to_string(),
            "--workspace".to_string(),
            ws_arg.clone(),
            "--once".to_string(),
            "please run a delayed job now".to_string(),
        ],
        &once_stdout,
        &once_stderr,
    );

    // --- 2. Kill the agent while the job is pending/running ---------------
    let (pending, thread_id) = poll_for_pending_job(
        &mut child,
        &db_path,
        &settings_path,
        &once_stdout,
        &once_stderr,
    );
    assert!(
        pending.delivered_at.is_none(),
        "pre-kill snapshot must be undelivered, got {pending:?}"
    );
    eprintln!(
        "[p0] killing ember pid={} while job is pending: thread={thread_id} {pending:?}",
        child.id()
    );
    child.kill().expect("SIGKILL first ember process");
    let kill_status = wait_for_exit(
        &mut child,
        Duration::from_secs(10),
        "first ember process after SIGKILL",
        &once_stdout,
        &once_stderr,
    );
    eprintln!("[p0] first ember exited after SIGKILL: {kill_status}");
    // Brief settle so the detached worker's writes are the only ones in
    // flight when the resume process opens the DB.
    std::thread::sleep(Duration::from_millis(300));

    // --- 3. Restart with --resume: result delivered, continuation runs ----
    let resume_stdout = data_path.join("resume1.stdout.txt");
    let resume_stderr = data_path.join("resume1.stderr.txt");
    let mut resume = spawn_ember(
        &data_path,
        &ws_path,
        &[
            "--fake".to_string(),
            "--permission-mode".to_string(),
            "allow".to_string(),
            "--workspace".to_string(),
            ws_arg.clone(),
            "--resume".to_string(),
        ],
        &resume_stdout,
        &resume_stderr,
    );
    let resume_status = wait_for_exit(
        &mut resume,
        RESUME_TIMEOUT,
        "first --resume process",
        &resume_stdout,
        &resume_stderr,
    );
    let resume_out = read_lossy(&resume_stdout);
    let resume_err = read_lossy(&resume_stderr);
    let resume_combined = format!("{resume_out}\n{resume_err}");
    assert!(
        resume_status.success(),
        "first --resume must exit successfully, got {resume_status}.\n--- stdout ---\n{resume_out}\n--- stderr ---\n{resume_err}"
    );
    assert!(
        resume_combined.contains("Scripted continuation after tool result")
            || resume_combined.contains("delayed job 'proof' completed"),
        "first --resume output must contain the continuation text or the job label/result.\n--- stdout ---\n{resume_out}\n--- stderr ---\n{resume_err}"
    );
    eprintln!("[p0] first --resume output:\n{resume_combined}");

    // --- 4. Ledger state after resume -------------------------------------
    let row = assert_final_db(&db_path, &thread_id, "after first --resume");
    eprintln!("[p0] job row after first --resume: {row:?}");

    // --- 5. Second --resume: nothing left, no duplicate execution ---------
    let resume2_stdout = data_path.join("resume2.stdout.txt");
    let resume2_stderr = data_path.join("resume2.stderr.txt");
    let mut resume2 = spawn_ember(
        &data_path,
        &ws_path,
        &[
            "--fake".to_string(),
            "--permission-mode".to_string(),
            "allow".to_string(),
            "--workspace".to_string(),
            ws_arg.clone(),
            "--resume".to_string(),
        ],
        &resume2_stdout,
        &resume2_stderr,
    );
    let resume2_status = wait_for_exit(
        &mut resume2,
        RESUME_TIMEOUT,
        "second --resume process",
        &resume2_stdout,
        &resume2_stderr,
    );
    let resume2_out = read_lossy(&resume2_stdout);
    let resume2_err = read_lossy(&resume2_stderr);
    let resume2_combined = format!("{resume2_out}\n{resume2_err}");
    assert!(
        resume2_status.success(),
        "second --resume must exit successfully, got {resume2_status}.\n--- stdout ---\n{resume2_out}\n--- stderr ---\n{resume2_err}"
    );
    assert!(
        resume2_combined.to_lowercase().contains("nothing to resume"),
        "second --resume must report that there is nothing to resume.\n--- stdout ---\n{resume2_out}\n--- stderr ---\n{resume2_err}"
    );
    eprintln!("[p0] second --resume output:\n{resume2_combined}");

    let row2 = assert_final_db(&db_path, &thread_id, "after second --resume");
    assert_eq!(
        row2.tool_call_id, row.tool_call_id,
        "second --resume must not create a different job row: {row:?} vs {row2:?}"
    );
    eprintln!("[p0] job row after second --resume: {row2:?}");
}
