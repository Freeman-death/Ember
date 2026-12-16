//! Offline evaluation uses the installed binary's owner socket exclusively.
//! Each task gets a new daemon, empty home, data directory and workspace.
mod loader;

use ember::daemon::client::{self, ClientError};
use ember::daemon::protocol::Request;
use ember::daemon::workflow_defs::WorkflowDefsRequest as Def;
use ember::workflow::interchange::WorkflowFormat;
use futures_util::{stream, StreamExt, TryStreamExt};
use loader::Task;
use serde_json::{json, Value};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const USAGE: &str = "usage: ember eval list | run offline";
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("could not start isolated daemon")]
    Launch(#[from] std::io::Error),
    #[error("daemon request failed: {0}")]
    Request(#[from] ClientError),
    #[error("invalid workflow response")]
    Invalid,
    #[error("offline task timed out")]
    Timeout,
    #[error("offline verifier mismatch")]
    Mismatch,
}

pub(crate) fn run(args: &[String]) -> i32 {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["-h" | "--help"] => {
            println!("{USAGE}");
            return 0;
        }
        ["list"] | ["run", "offline"] => {}
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    }
    let tasks = match loader::load() {
        Ok(tasks) => tasks,
        Err(e) => {
            eprintln!("ember eval: {e}");
            return 1;
        }
    };
    if args == ["list"] {
        let ids: Vec<_> = tasks.iter().map(|task| &task.id).collect();
        println!("{}", json!(ids));
        return 0;
    }
    let rt = match super::daemon_cmd::cli_runtime() {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    // Bound daemon count while returning rows in manifest order.
    let evaluations = stream::iter(tasks)
        .map(|task| async move {
            let id = task.id.clone();
            evaluate(task).await.map_err(|e| (id, e))
        })
        .buffered(3);
    let results = match rt.block_on(evaluations.try_collect::<Vec<_>>()) {
        Ok(rows) => rows,
        Err((id, e)) => {
            eprintln!("ember eval: {id}: {e}");
            return 1;
        }
    };
    println!("{}", Value::Array(results));
    0
}

struct Sandbox {
    child: Child,
    root: tempfile::TempDir,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Sandbox {
    fn start() -> Result<Self, Error> {
        let root = tempfile::Builder::new().prefix("eval-").tempdir()?;
        let path = root.path();
        let workspace = path.join("workspace");
        std::fs::create_dir(&workspace)?;
        let child = Command::new(std::env::current_exe()?)
            .args(["daemon", "--foreground"])
            .env_clear()
            .env("HOME", path)
            .env("TMPDIR", path)
            .env("EMBER_DATA_DIR", path.join("data"))
            .env("EMBER_DB", path.join("data/ember.db"))
            .env("EMBER_DAEMON_SOCKET", path.join("eval.sock"))
            .env("EMBER_FAKE_MODEL", "1")
            .current_dir(workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self { child, root })
    }

    async fn command(&self, cmd: Request) -> Result<Value, Error> {
        let id = uuid::Uuid::new_v4().to_string();
        let frames = client::run_command(&self.root.path().join("eval.sock"), &id, cmd).await?;
        if frames.last().is_none_or(|f| f.id != id) {
            return Err(Error::Invalid);
        }
        Ok(client::reply_value(&frames)?)
    }

    async fn ready(&mut self) -> Result<(), Error> {
        loop {
            if self.child.try_wait()?.is_some() {
                return Err(Error::Invalid);
            }
            match self.command(Request::Status).await {
                Ok(_) => return Ok(()),
                Err(Error::Request(ClientError::NotRunning)) => sleep(POLL).await,
                Err(e) => return Err(e),
            }
        }
    }

    async fn wait(&self, id: &str, target: &str) -> Result<Value, Error> {
        loop {
            let value = self
                .command(Request::RunStatus {
                    run_id: id.to_owned(),
                })
                .await?;
            let status = value["status"].as_str().ok_or(Error::Invalid)?;
            if status == target {
                return Ok(value);
            }
            if !matches!(status, "pending" | "running" | "waiting_input") {
                return Err(Error::Mismatch);
            }
            sleep(POLL).await;
        }
    }

    async fn pause_resume(&self, id: &str) -> Result<(), Error> {
        self.wait(id, "waiting_input").await?;
        self.command(Request::WorkflowPause {
            run_id: id.to_owned(),
        })
        .await?;
        self.wait(id, "paused").await?;
        self.command(Request::WorkflowResume {
            run_id: id.to_owned(),
        })
        .await?;
        for key in ["start", "finish"] {
            let held = self.wait(id, "waiting_input").await?;
            if !held["nodes"].as_array().is_some_and(|nodes| {
                nodes
                    .iter()
                    .any(|n| n["node_key"] == key && n["status"] == "awaiting_continue")
            }) {
                return Err(Error::Mismatch);
            }
            self.command(Request::RunContinue {
                run_id: id.to_owned(),
                node_key: Some(key.into()),
                branch_id: Some("main".into()),
            })
            .await?;
        }
        Ok(())
    }
}

async fn evaluate(task: Task) -> Result<Value, Error> {
    let mut daemon = Sandbox::start()?;
    timeout(Duration::from_secs(30), async {
        daemon.ready().await?;
        daemon
            .command(Request::WorkflowDefs {
                request: Def::Import {
                    content: task.workflow,
                    format: WorkflowFormat::Json,
                },
            })
            .await?;
        daemon
            .command(Request::WorkflowDefs {
                request: Def::Publish {
                    def_id: task.id.clone(),
                    version: 1,
                },
            })
            .await?;
        let started = daemon
            .command(Request::RunStart {
                def_id: task.id.clone(),
                input: task.input,
                mode: task.mode,
            })
            .await?;
        let id = started["run_id"].as_str().ok_or(Error::Invalid)?;
        if task.id == "pause" {
            daemon.pause_resume(id).await?;
        }
        let target = task.expected["status"].as_str().ok_or(Error::Invalid)?;
        let result = daemon.wait(id, target).await?;
        let nodes=result["nodes"].as_array().ok_or(Error::Invalid)?.iter().map(|n|json!({
            "node_key":n["node_key"],"attempt":n["attempt"],"status":n["status"],"port":n["port"]
        })).collect::<Vec<_>>();
        let mut actual = json!({"status":result["status"],"nodes":nodes});
        if actual != task.expected {
            return Err(Error::Mismatch);
        }
        actual["id"] = task.id.into();
        Ok(actual)
    })
    .await
    .map_err(|_| Error::Timeout)?
}
