//! D2 runtime split (T01 slice 4, step 2).
//!
//! Infinity's `LaunchingSystem` is `!Send` and only works on a tokio
//! `LocalSet` (see `agent::Session::start`). The daemon therefore runs
//! **two runtimes inside one process**:
//!
//! * a multi-threaded tokio runtime (built in [`super::Daemon::run`])
//!   for all `Send` I/O work — the dispatcher loop and its handlers;
//! * one dedicated OS thread ([`spawn_engine`]) with a *current-thread*
//!   runtime + `LocalSet` that constructs and owns the [`Session`]
//!   (database stores, provider registry, Infinity system, budget
//!   supervisor and stop-child task) for the whole daemon lifetime.
//!
//! The two sides talk only through `mpsc`: commands in, replies on
//! oneshot channels. Nothing `!Send` ever crosses a thread boundary,
//! which is the whole point of the split — the queue side stays free to
//! use ordinary `Send` futures.

use crate::agent::Session;
use crate::approver::Approver;
use crate::config::AppConfig;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// OS thread name (shows up in `ps -L`).
pub const ENGINE_THREAD_NAME: &str = "ember-daemon-engine";
/// How long [`spawn_engine`] waits for `Session::start` to finish.
pub const ENGINE_READY_TIMEOUT: Duration = Duration::from_secs(60);
/// Default bound for a clean engine stop.
pub const DEFAULT_ENGINE_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// What the engine reports about the session it owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineStatus {
    /// Root thread the session attached to or launched.
    pub root_thread_id: Option<String>,
}

enum EngineCommand {
    Status {
        reply: oneshot::Sender<EngineStatus>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum EngineError {
    /// `Session::start` failed on the engine thread (message is the
    /// already-sanitized `SessionError` display text).
    Startup(String),
    /// The engine OS thread could not be spawned.
    Spawn,
    /// The engine thread went away before answering.
    Unavailable,
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Startup(message) => write!(f, "agent engine failed to start: {message}"),
            EngineError::Spawn => f.write_str("cannot spawn the agent engine thread"),
            EngineError::Unavailable => f.write_str("agent engine is not running"),
        }
    }
}

impl std::error::Error for EngineError {}

/// Handle to the dedicated engine thread. Dropping it (without
/// [`EngineHandle::shutdown`]) still asks the engine to stop; the thread
/// is detached rather than joined in that case.
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<EngineCommand>,
    join: Option<std::thread::JoinHandle<Result<(), String>>>,
    status: EngineStatus,
}

impl EngineHandle {
    /// Root thread the engine's session owns (known since startup).
    pub fn status(&self) -> &EngineStatus {
        &self.status
    }

    /// Ask the engine for its live status through the channel — proves
    /// the `!Send` session is still owned by, and answering from, its
    /// own thread rather than having leaked across the split.
    pub async fn request_status(&self) -> Result<EngineStatus, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineCommand::Status { reply })
            .map_err(|_| EngineError::Unavailable)?;
        rx.await.map_err(|_| EngineError::Unavailable)
    }

    /// Send the shutdown command, wait at most `timeout` for the engine
    /// to wind the session down, then join the thread. Returns whether
    /// the engine acknowledged in time.
    pub async fn shutdown(mut self, timeout: Duration) -> bool {
        let (reply, rx) = oneshot::channel();
        let acknowledged = if self.tx.send(EngineCommand::Shutdown { reply }).is_err() {
            false
        } else {
            tokio::time::timeout(timeout, rx).await.is_ok()
        };
        self.join_thread().await;
        acknowledged
    }

    async fn join_thread(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = join.join();
            })
            .await;
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        // Best effort: a daemon that returns early must not leave the
        // engine thread running with a live Infinity session.
        let _ = self.tx.send(EngineCommand::Shutdown {
            reply: oneshot::channel().0,
        });
    }
}

/// Spawn the dedicated engine thread and block until its session is up.
pub fn spawn_engine(
    config: AppConfig,
    approver: Arc<dyn Approver>,
) -> Result<EngineHandle, EngineError> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String, String>>();
    let join = std::thread::Builder::new()
        .name(ENGINE_THREAD_NAME.to_string())
        .spawn(move || engine_main(config, approver, cmd_rx, ready_tx))
        .map_err(|_| EngineError::Spawn)?;
    match ready_rx.recv_timeout(ENGINE_READY_TIMEOUT) {
        Ok(Ok(root_thread_id)) => Ok(EngineHandle {
            tx: cmd_tx,
            join: Some(join),
            status: EngineStatus {
                root_thread_id: Some(root_thread_id),
            },
        }),
        Ok(Err(message)) => {
            let _ = join.join();
            Err(EngineError::Startup(message))
        }
        Err(_) => {
            let _ = cmd_tx.send(EngineCommand::Shutdown {
                reply: oneshot::channel().0,
            });
            let _ = join.join();
            Err(EngineError::Startup(
                "agent engine did not become ready in time".to_string(),
            ))
        }
    }
}

fn engine_main(
    config: AppConfig,
    approver: Arc<dyn Approver>,
    mut commands: mpsc::UnboundedReceiver<EngineCommand>,
    ready: std::sync::mpsc::Sender<Result<String, String>>,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async move {
        // Constructed *and* used here: the session's Infinity system
        // lives in this LocalSet for the daemon's lifetime.
        let session = match Session::start(config, approver, None, None).await {
            Ok(session) => session,
            Err(e) => {
                let message = e.to_string();
                let _ = ready.send(Err(message.clone()));
                return Err(message);
            }
        };
        let root_thread_id = session.thread_id().to_string();
        let _ = ready.send(Ok(root_thread_id.clone()));
        while let Some(command) = commands.recv().await {
            match command {
                EngineCommand::Status { reply } => {
                    let _ = reply.send(EngineStatus {
                        root_thread_id: Some(root_thread_id.clone()),
                    });
                }
                EngineCommand::Shutdown { reply } => {
                    session.shutdown().await;
                    let _ = reply.send(());
                    return Ok(());
                }
            }
        }
        session.shutdown().await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approver::{Decision, PolicyApprover};
    use std::path::PathBuf;

    fn test_config(dir: &std::path::Path) -> AppConfig {
        AppConfig {
            data_dir: dir.to_path_buf(),
            db_path: dir.join("ember.db"),
            workspace: dir.join("ws"),
            user_skills_dir: dir.join("skills"),
            fake_model: true,
            permission_mode: "deny".to_string(),
            settings: Arc::new(std::sync::Mutex::new(Default::default())),
            budget: crate::config::BudgetConfig::default(),
        }
    }

    #[test]
    fn engine_thread_owns_session_and_shuts_down() {
        let td = tempfile::tempdir().expect("tempdir");
        let config = test_config(td.path());
        let approver: Arc<dyn Approver> = Arc::new(PolicyApprover {
            mode: "deny".to_string(),
            audit_path: Some(td.path().join("approvals.log")),
        });
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("io runtime");
        rt.block_on(async {
            let engine = spawn_engine(config, approver).expect("engine starts");
            let root = engine
                .status()
                .root_thread_id
                .clone()
                .expect("root thread id");
            assert!(!root.is_empty());
            let live = engine.request_status().await.expect("engine answers");
            assert_eq!(live.root_thread_id.as_deref(), Some(root.as_str()));
            assert!(
                engine.shutdown(DEFAULT_ENGINE_STOP_TIMEOUT).await,
                "engine acknowledges shutdown"
            );
        });
    }

    #[test]
    fn engine_startup_failure_is_reported_not_hidden() {
        let td = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(td.path());
        // A directory where the database file must be: opening fails.
        config.db_path = PathBuf::from(td.path());
        let approver: Arc<dyn Approver> = Arc::new(PolicyApprover {
            mode: "deny".to_string(),
            audit_path: None,
        });
        let outcome = spawn_engine(config, approver);
        assert!(
            outcome.is_err(),
            "engine must not report readiness with an unopenable database"
        );
        if let Err(e) = outcome {
            assert!(!e.to_string().is_empty());
        }
    }

    // Keeps the `Decision` import honest without an unused-import allow:
    // PolicyApprover is the fail-closed approver the daemon uses.
    #[test]
    fn deny_approver_denies_without_tty() {
        let approver = PolicyApprover {
            mode: "ask".to_string(),
            audit_path: None,
        };
        assert_eq!(approver.approve("write", "summary"), Decision::Deny);
    }
}
