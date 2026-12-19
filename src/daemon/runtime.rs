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
/// Deadline for the reply, independent of the supervised thread join.
pub const DEFAULT_ENGINE_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Escalate a slow join without abandoning an engine that may still write.
pub(super) const ENGINE_CLEANUP_WARNING: Duration = Duration::from_secs(5);

pub(super) fn warn_overrun(logger: &mut super::logging::JsonLogger, phase: &'static str) {
    use super::logging::{FieldValue, Level};
    logger.log(
        Level::Warn,
        "daemon.engine.overrun",
        &[("phase", FieldValue::Text(phase))],
    );
}

/// What the engine reports about the session it owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineStatus {
    /// Root thread the session attached to or launched.
    pub root_thread_id: Option<String>,
}

pub(crate) enum EngineCommand {
    Status {
        reply: oneshot::Sender<EngineStatus>,
    },
    /// Interrupt the active turn (T01 D5 pause strengths). `now = true`
    /// is the hard strength (`pause --now`): cancel immediately rather
    /// than waiting for the in-flight tool call to finish.
    Interrupt {
        now: bool,
        reply: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    // --- TUI session driving (slice 6, handled by `session::run_actor`)
    SessionInit {
        reply: oneshot::Sender<Result<super::session::InitInfo, String>>,
    },
    SessionAttach {
        client_id: String,
        attach_id: String,
        stream: super::session::DriverStream,
        reply:
            oneshot::Sender<Result<super::protocol::SessionSnapshot, super::session::AttachError>>,
    },
    SessionDetach {
        client_id: String,
        attach_id: Option<String>,
    },
    SessionPrompt {
        client_id: String,
        attach_id: Option<String>,
        prompt: String,
        reply: oneshot::Sender<Result<(), super::session::AttachError>>,
    },
    SessionInterrupt {
        client_id: String,
        attach_id: Option<String>,
    },
    SessionEffect {
        client_id: String,
        attach_id: Option<String>,
        effect: crate::tui::Effect,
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

/// A cloneable control handle to the dedicated engine thread: hand one
/// to the control socket so `pause` can interrupt the active turn (D5)
/// without owning the thread's join handle.
#[derive(Clone)]
pub struct EngineControl {
    tx: mpsc::UnboundedSender<EngineCommand>,
}

impl EngineControl {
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

    /// Interrupt the active turn (T01 D5). Soft (`now = false`) delivers
    /// `Session::request_interrupt`, which the turn driver honours at the
    /// next event boundary — i.e. after the in-flight tool call finishes.
    /// Hard (`now = true`) is the same actor call minus that wait (the
    /// turn-task cancellation it fronts arrives with the T02/T03 turn
    /// executor).
    pub async fn request_interrupt(&self, now: bool) -> Result<(), EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineCommand::Interrupt { now, reply })
            .map_err(|_| EngineError::Unavailable)?;
        rx.await.map_err(|_| EngineError::Unavailable)
    }

    fn send_shutdown(&self) {
        let _ = self.tx.send(EngineCommand::Shutdown {
            reply: oneshot::channel().0,
        });
    }

    /// Handshake probe (slice 6): no driver ownership claimed.
    pub async fn session_init(&self) -> Result<super::session::InitInfo, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineCommand::SessionInit { reply })
            .map_err(|_| EngineError::Unavailable)?;
        rx.await
            .map_err(|_| EngineError::Unavailable)?
            .map_err(|_| EngineError::Unavailable)
    }

    /// Claim turn-driving ownership for `client_id`; `stream`
    /// receives every frame for `attach_id`.
    pub async fn session_attach(
        &self,
        client_id: &str,
        attach_id: &str,
        stream: super::session::DriverStream,
    ) -> Result<super::protocol::SessionSnapshot, super::session::AttachError> {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(EngineCommand::SessionAttach {
                client_id: client_id.to_string(),
                attach_id: attach_id.to_string(),
                stream,
                reply,
            })
            .is_err()
        {
            return Err(super::session::AttachError::Unavailable);
        }
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(super::session::AttachError::Unavailable),
        }
    }

    pub fn session_detach(&self, client_id: &str, attach_id: Option<&str>) {
        let _ = self.tx.send(EngineCommand::SessionDetach {
            client_id: client_id.to_string(),
            attach_id: attach_id.map(str::to_string),
        });
    }

    /// Enqueue a prompt in connection order and return its actor verdict.
    /// The caller awaits the verdict independently so later frames (most
    /// importantly `approval.decide`) remain readable while a turn runs.
    pub fn session_prompt(
        &self,
        client_id: &str,
        attach_id: Option<&str>,
        prompt: &str,
    ) -> Result<
        oneshot::Receiver<Result<(), super::session::AttachError>>,
        super::session::AttachError,
    > {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineCommand::SessionPrompt {
                client_id: client_id.to_string(),
                attach_id: attach_id.map(str::to_string),
                prompt: prompt.to_string(),
                reply,
            })
            .map_err(|_| super::session::AttachError::Unavailable)?;
        Ok(rx)
    }

    pub fn session_interrupt(&self, client_id: &str, attach_id: Option<&str>) {
        let _ = self.tx.send(EngineCommand::SessionInterrupt {
            client_id: client_id.to_string(),
            attach_id: attach_id.map(str::to_string),
        });
    }

    pub fn session_effect(
        &self,
        client_id: &str,
        attach_id: Option<&str>,
        effect: crate::tui::Effect,
    ) {
        let _ = self.tx.send(EngineCommand::SessionEffect {
            client_id: client_id.to_string(),
            attach_id: attach_id.map(str::to_string),
            effect,
        });
    }
}

/// Handle to the dedicated engine thread. Dropping it (without
/// [`EngineHandle::shutdown`]) still asks the engine to stop; the thread
/// is detached rather than joined in that case.
pub struct EngineHandle {
    control: EngineControl,
    join: Option<std::thread::JoinHandle<Result<(), String>>>,
    status: EngineStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShutdownAck {
    Delivered,
    ReplyDropped,
    SendFailed,
    TimedOut,
}

impl ShutdownAck {
    pub(super) fn acknowledged(self) -> bool {
        self == Self::Delivered
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::ReplyDropped => "reply_dropped",
            Self::SendFailed => "send_failed",
            Self::TimedOut => "timed_out",
        }
    }
}

pub(super) struct ShutdownReport {
    pub(super) ack: ShutdownAck,
    pub(super) cleanup: Cleanup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cleanup {
    Clean,
    Failed,
    Panicked,
    JoinFailed,
}

impl Cleanup {
    pub(super) fn log_failure(self, logger: &mut super::logging::JsonLogger) {
        use super::logging::{FieldValue, Level};
        let outcome = match self {
            Self::Clean => return,
            Self::Failed => "failed",
            Self::Panicked => "panicked",
            Self::JoinFailed => "join_failed",
        };
        logger.log(
            Level::Error,
            "daemon.engine.cleanup",
            &[("outcome", FieldValue::Text(outcome))],
        );
    }
}

impl EngineHandle {
    /// Root thread the engine's session owns (known since startup).
    pub fn status(&self) -> &EngineStatus {
        &self.status
    }

    /// A cloneable control handle for the control socket.
    pub fn control(&self) -> EngineControl {
        self.control.clone()
    }

    /// Ask the engine for its live status through the channel.
    pub async fn request_status(&self) -> Result<EngineStatus, EngineError> {
        self.control.request_status().await
    }

    /// Send the shutdown command, wait at most `timeout` for the engine
    /// to wind the session down, then join the thread. Returns whether
    /// the engine acknowledged in time.
    pub async fn shutdown(self, timeout: Duration) -> bool {
        self.shutdown_report(timeout).await.ack.acknowledged()
    }

    pub(super) async fn shutdown_report(self, timeout: Duration) -> ShutdownReport {
        self.shutdown_supervised(timeout, ENGINE_CLEANUP_WARNING, |_| {})
            .await
    }

    pub(super) async fn shutdown_supervised(
        mut self,
        timeout: Duration,
        cleanup_budget: Duration,
        mut warn: impl FnMut(&'static str),
    ) -> ShutdownReport {
        let (reply, rx) = oneshot::channel();
        let ack = if self
            .control
            .tx
            .send(EngineCommand::Shutdown { reply })
            .is_err()
        {
            ShutdownAck::SendFailed
        } else {
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(())) => ShutdownAck::Delivered,
                Ok(Err(_)) => ShutdownAck::ReplyDropped,
                Err(_) => {
                    warn("reply");
                    ShutdownAck::TimedOut
                }
            }
        };

        let task = self.join_thread();
        tokio::pin!(task);
        let cleanup = match tokio::time::timeout(cleanup_budget, &mut task).await {
            Ok(result) => result,
            Err(_) => {
                warn("cleanup");
                task.await
            }
        };
        ShutdownReport { ack, cleanup }
    }

    async fn join_thread(&mut self) -> Cleanup {
        let Some(join) = self.join.take() else {
            return Cleanup::JoinFailed;
        };
        tokio::task::spawn_blocking(move || match join.join() {
            Ok(Ok(())) => Cleanup::Clean,
            Ok(Err(_)) => Cleanup::Failed,
            Err(_) => Cleanup::Panicked,
        })
        .await
        .unwrap_or(Cleanup::JoinFailed)
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        // Best effort: a daemon that returns early must not leave the
        // engine thread running with a live Infinity session.
        self.control.send_shutdown();
    }
}

/// Production [`super::control::TurnRunner`]: forwards the control
/// socket's pause strengths to the D2 engine actor, which owns the
/// `!Send` session. Nothing here touches the session directly — every
/// interrupt crosses the same `mpsc` boundary as status/shutdown.
pub struct EngineTurnRunner {
    control: EngineControl,
    active: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl EngineTurnRunner {
    pub fn new(control: EngineControl) -> Self {
        EngineTurnRunner {
            control,
            active: None,
        }
    }

    /// Runner whose `turn_active` reads the session actor's flag.
    pub fn new_with_flag(
        control: EngineControl,
        active: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        EngineTurnRunner {
            control,
            active: Some(active),
        }
    }
}

#[async_trait::async_trait]
impl super::control::TurnRunner for EngineTurnRunner {
    fn turn_active(&self) -> bool {
        self.active
            .as_ref()
            .map(|f| f.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(false)
    }

    async fn interrupt_soft(&self) -> Result<(), String> {
        self.control
            .request_interrupt(false)
            .await
            .map_err(|e| e.to_string())
    }

    async fn interrupt_now(&self) -> Result<(), String> {
        self.control
            .request_interrupt(true)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Spawn the dedicated engine thread and block until its session is up.
pub fn spawn_engine(
    config: AppConfig,
    approver: Arc<dyn Approver>,
) -> Result<EngineHandle, EngineError> {
    spawn_engine_with_hub(
        config,
        approver,
        Arc::new(super::session::SessionHub::new()),
    )
}

/// As [`spawn_engine`], but the caller supplies the [`super::session::SessionHub`]
/// its approver and control socket share.
pub fn spawn_engine_with_hub(
    config: AppConfig,
    approver: Arc<dyn Approver>,
    hub: Arc<super::session::SessionHub>,
) -> Result<EngineHandle, EngineError> {
    spawn_supervised(config, approver, hub, None, |_| {})
}

pub(super) fn spawn_supervised(
    config: AppConfig,
    approver: Arc<dyn Approver>,
    hub: Arc<super::session::SessionHub>,
    owner: Option<Arc<super::lock::InstanceLock>>,
    warn: impl FnOnce(&'static str),
) -> Result<EngineHandle, EngineError> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String, String>>();
    let join = std::thread::Builder::new()
        .name(ENGINE_THREAD_NAME.to_string())
        .spawn(move || {
            // Startup or listener errors may drop the daemon before the
            // engine. Keep the instance lock through runtime teardown.
            let _owner = owner;
            engine_main(config, approver, cmd_rx, ready_tx, hub)
        })
        .map_err(|_| EngineError::Spawn)?;
    await_ready(cmd_tx, &ready_rx, join, ENGINE_READY_TIMEOUT, warn)
}

fn await_ready(
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    ready_rx: &std::sync::mpsc::Receiver<Result<String, String>>,
    join: std::thread::JoinHandle<Result<(), String>>,
    timeout: Duration,
    warn: impl FnOnce(&'static str),
) -> Result<EngineHandle, EngineError> {
    match ready_rx.recv_timeout(timeout) {
        Ok(Ok(root_thread_id)) => Ok(EngineHandle {
            control: EngineControl { tx: cmd_tx },
            join: Some(join),
            status: EngineStatus {
                root_thread_id: Some(root_thread_id),
            },
        }),
        Ok(Err(message)) => {
            let _ = join.join();
            Err(EngineError::Startup(message))
        }
        Err(reason) => {
            if reason == std::sync::mpsc::RecvTimeoutError::Timeout {
                warn("readiness");
            }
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
    commands: mpsc::UnboundedReceiver<EngineCommand>,
    ready: std::sync::mpsc::Sender<Result<String, String>>,
    hub: Arc<super::session::SessionHub>,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async move {
        // Constructed *and* used here: the session's Infinity system
        // lives in this LocalSet for the daemon's lifetime.
        let session = match Session::start_for_tui(config, approver, None, None).await {
            Ok(session) => session,
            Err(e) => {
                let message = e.to_string();
                let _ = ready.send(Err(message.clone()));
                return Err(message);
            }
        };
        let root_thread_id = session.thread_id();
        let _ = ready.send(Ok(root_thread_id));
        let workflow_db = session.db.clone();
        let jobs = tokio::task::spawn_local(super::workflow_agents::drive(
            session.db.clone(),
            session.config.clone(),
        ));
        super::session::run_actor(session, hub, commands).await;
        jobs.abort();
        workflow_db
            .interrupt_started_agents()
            .map_err(|_| "workflow shutdown failed".to_string())?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approver::{Decision, PolicyApprover};
    use std::path::PathBuf;

    pub(super) fn test_config(dir: &std::path::Path) -> AppConfig {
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

#[cfg(test)]
mod supervision_tests;

#[cfg(test)]
mod cleanup_tests;
#[cfg(test)]
#[path = "shutdown_tests.rs"]
mod shutdown_tests;
