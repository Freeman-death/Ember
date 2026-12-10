//! The constrained asynchronous tool used for the P0 restart-and-resume
//! proof: `run_delayed_job`.
//!
//! Flow: the tool persists dispatch intent to the SQLite job ledger, spawns
//! the worker as a *separate detached process* (`ember __job-worker`), and
//! returns immediately — the Infinity slice yields. The worker sleeps outside
//! the agent process, writes its result to the ledger, and exits. A watcher
//! (in-process while Ember lives; a reconciler on restart) delivers the
//! result back into the thread exactly as a tool result, using the tool
//! call id as the stable dedup id. Killing Ember mid-job therefore does not
//! kill or rerun the job.

use crate::approver::{Approver, Decision};
use crate::store::{now_unix, Db, JobRecord};
use async_trait::async_trait;
use infinity_agent_core::message::{InputMessage, InputMessageContent};
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_agent_core::traits::InputSender;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use rap_protocol::{ProviderCallId, ToolCallId};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

pub struct DelayedJobTool {
    pub db: Db,
    pub approver: Arc<dyn Approver>,
    pub data_dir: std::path::PathBuf,
}

#[cfg(unix)]
fn detach(child: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        child.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
#[cfg(not(unix))]
fn detach(_child: &mut Command) {}

pub fn pid_alive(pid: i64) -> bool {
    #[cfg(unix)]
    {
        if pid <= 0 {
            return false;
        }
        // SAFETY: kill(pid, 0) only probes existence/permissions.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Spawn the external worker process for a ledger job. Returns worker pid.
pub fn spawn_job_worker(
    db_path: &std::path::Path,
    data_dir: &std::path::Path,
    job: &JobRecord,
) -> Result<i64, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let log_dir = data_dir.join("jobs");
    std::fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let log_path = log_dir.join(format!("{}.log", job.tool_call_id.replace('/', "_")));
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| e.to_string())?;
    let log_err = log_file.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("__job-worker")
        .arg("--db")
        .arg(db_path)
        .arg("--thread-id")
        .arg(&job.thread_id)
        .arg("--job-id")
        .arg(&job.tool_call_id)
        .arg("--seconds")
        .arg(job.seconds.to_string())
        .arg("--label")
        .arg(&job.label)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    // T00 Q6: allowlist-only env for the worker too. Path-only config
    // names are then re-added explicitly (values are paths, not
    // secrets) so the worker's mode-separation guard resolves the
    // same personal/security roots as this parent process.
    crate::sys::env::apply_allowlisted_env(&mut cmd);
    for name in [
        "EMBER_DATA_DIR",
        "EMBER_DB",
        "XDG_DATA_HOME",
        "EMBER_SECURITY_DATA_DIR",
        "EMBER_SECURITY_DB",
    ] {
        if let Ok(v) = std::env::var(name) {
            cmd.env(name, v);
        }
    }
    detach(&mut cmd);
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn job worker: {e}"))?;
    Ok(child.id() as i64)
}

/// Entry point for the detached worker process (`ember __job-worker ...`).
pub fn run_job_worker(args: &[String]) -> i32 {
    let get = |flag: &str| -> String {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].clone())
            .unwrap_or_default()
    };
    let db_path = get("--db");
    let thread_id = get("--thread-id");
    let job_id = get("--job-id");
    let label = get("--label");
    let seconds: i64 = get("--seconds").parse().unwrap_or(2).clamp(0, 3600);
    if db_path.is_empty() || thread_id.is_empty() || job_id.is_empty() {
        eprintln!("job-worker: missing required --db/--thread-id/--job-id");
        return 2;
    }
    // Reciprocal mode-separation guard: a directly invoked worker must
    // not open a security-mode database as personal state.
    {
        let db_path_buf = std::path::PathBuf::from(&db_path);
        let personal_dir = crate::config::resolve_data_dir();
        if let Err(e) = crate::security::assert_mode_separation(
            &personal_dir,
            &db_path_buf,
            &crate::security::SecurityConfig::resolve(),
        ) {
            eprintln!(
                "job-worker: {} code={} next: {}",
                e,
                e.code(),
                e.next_action()
            );
            return 1;
        }
    }
    let db = match Db::open(std::path::Path::new(&db_path)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("job-worker: cannot open db: {e}");
            return 2;
        }
    };
    let pid = std::process::id() as i64;
    // Count this execution exactly once (dispatched -> running).
    let _ = db.mark_job_running(&thread_id, &job_id, pid);
    std::thread::sleep(Duration::from_secs(seconds as u64));
    let result = format!(
        "delayed job '{label}' completed after {seconds}s (job {job_id}, worker pid {pid})"
    );
    println!("{result}");
    match db.complete_job(&thread_id, &job_id, &result) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("job-worker: cannot write result: {e}");
            1
        }
    }
}

pub fn job_result_input(job: &JobRecord) -> InputMessage {
    Db::job_result_message(job)
}

/// Poll the ledger for one job and deliver its result through `sender`
/// (used by the in-process watcher after dispatch).
pub async fn watch_and_deliver<M: InputSender + Clone + Send + Sync + 'static>(
    db: Db,
    thread_id: String,
    tool_call_id: String,
    sender: M,
    group_id: rap_protocol::ThreadId,
) where
    M::Error: 'static,
{
    let deadline = now_unix() + 3600;
    loop {
        if now_unix() > deadline {
            return;
        }
        let job = match db.get_job(&thread_id, &tool_call_id) {
            Ok(Some(j)) => j,
            Ok(None) => return,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        if job.delivered_at.is_some() {
            return;
        }
        match job.status.as_str() {
            "done" | "failed" => {
                let mut msg = job_result_input(&job);
                msg.group_id = group_id.clone();
                let dedup = job.tool_call_id.clone();
                if sender.send_to_input_queue(msg, &dedup).await.is_ok() {
                    let _ = db.mark_job_delivered(&thread_id, &tool_call_id);
                }
                return;
            }
            "running" => {
                // Detect a dead worker that never wrote a result.
                if let Some(pid) = job.worker_pid {
                    if !pid_alive(pid) && now_unix() > job.updated_at + 5 {
                        let _ = db.fail_job(
                            &thread_id,
                            &tool_call_id,
                            &format!("worker pid {pid} exited without a result"),
                        );
                        continue;
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            _ => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

#[async_trait]
impl Tool<ChannelSender> for DelayedJobTool {
    fn name(&self) -> &str {
        "run_delayed_job"
    }
    fn description(&self) -> &str {
        "Start a delayed background job (runs in a separate worker process) and continue when it finishes. Args: seconds (integer, default 2), label (string). Requires approval."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "seconds": {"type": "integer", "description": "How long the worker sleeps before completing"},
                "label": {"type": "string", "description": "Short label echoed in the result"}
            }
        })
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        id: ToolCallId,
        call_id: Option<ProviderCallId>,
        context: &ToolContext<ChannelSender>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let tool_call_id = id.as_str().to_owned();
        let thread_id = context.group_id.as_str().to_owned();
        // Worker runtime gate (P1 §2.3.3): worker threads are read-only, so
        // a delayed job from a worker is refused here — before any approver
        // call — with a denial-style tool result (same pattern as below).
        if self
            .db
            .is_worker_thread(context.group_id.as_str())
            .unwrap_or(true)
        // fail closed on store error
        {
            let msg = InputMessage {
                content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
                    id: tool_call_id.clone(),
                    call_id: call_id.map(|c| c.into_inner()),
                    content: vec![ToolResultContent::Text(Text {
                        text: "Error: worker threads are read-only: run_delayed_job cannot be used from a worker thread"
                            .into(),
                    })],
                })),
                group_id: context.group_id.clone(),
                metadata: None,
                synthetic: None,
                display_as: None,
                subscription: false,
            };
            context
                .message_sender
                .send_to_input_queue(msg, &tool_call_id)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            return Ok(());
        }
        let seconds = args
            .get("seconds")
            .and_then(|v| v.as_i64())
            .unwrap_or(2)
            .clamp(0, 3600);
        let label = args
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or("proof")
            .to_string();
        let summary = format!(
            "run_delayed_job {}",
            serde_json::to_string(&args).unwrap_or_default()
        );
        if !matches!(
            self.approver
                .approve_bound("run_delayed_job", &summary, &thread_id, &tool_call_id),
            Decision::Allow
        ) {
            let msg = InputMessage {
                content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
                    id: tool_call_id.clone(),
                    call_id: call_id.map(|c| c.into_inner()),
                    content: vec![ToolResultContent::Text(Text {
                        text: "Error: user denied run_delayed_job tool execution".into(),
                    })],
                })),
                group_id: context.group_id.clone(),
                metadata: None,
                synthetic: None,
                display_as: None,
                subscription: false,
            };
            context
                .message_sender
                .send_to_input_queue(msg, &tool_call_id)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            return Ok(());
        }

        let job = JobRecord {
            thread_id: thread_id.clone(),
            tool_call_id: tool_call_id.clone(),
            provider_call_id: call_id.map(|c| c.into_inner()),
            name: "run_delayed_job".into(),
            args_json: serde_json::to_string(&args).unwrap_or_default(),
            status: "dispatched".into(),
            result_text: None,
            error_text: None,
            created_at: now_unix(),
            updated_at: now_unix(),
            delivered_at: None,
            worker_pid: None,
            executions: 0,
            label,
            seconds,
        };
        let newly_inserted = self
            .db
            .insert_job(&job)
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
        if newly_inserted {
            // Persist intent first (above), then hand off to the worker.
            match spawn_job_worker(&self.db.path, &self.data_dir, &job) {
                Ok(pid) => {
                    let _ = self.db.set_job_pid(&thread_id, &tool_call_id, pid);
                }
                Err(e) => {
                    let _ = self.db.fail_job(&thread_id, &tool_call_id, &e);
                }
            }
        }
        // Watch for completion and deliver the result as a fresh input.
        // spawn_local: the local runtime drives tools on a LocalSet.
        let db = self.db.clone();
        let sender = context.message_sender.clone();
        let group_id = context.group_id.clone();
        tokio::task::spawn_local(async move {
            watch_and_deliver(db, thread_id, tool_call_id, sender, group_id).await;
        });
        Ok(())
    }
}
