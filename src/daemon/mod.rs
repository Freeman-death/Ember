//! `ember daemon` — the long-lived process that owns the database, the
//! Infinity agent system and the durable event queue (T01 slice 4).
//!
//! Slice 1 shipped migrations (`crate::migrate`), slice 2 the event
//! store (`crate::store::events`), slice 3 the dispatcher
//! (`crate::dispatcher`). This module is the process around them:
//!
//! * **Single instance** — [`lock::InstanceLock`] flock on
//!   `<data-dir>/ember.lock` taken *before* the database is opened, plus
//!   informational `daemon_state.instance_pid` / `instance_started_at`
//!   (T01 D1: the queue's only writer).
//! * **Runtime split (D2)** — [`runtime::spawn_engine`] owns a
//!   dedicated OS thread with a current-thread runtime + `LocalSet`
//!   that constructs and uses the `!Send` Infinity `Session`; the
//!   dispatcher loop below runs on a multi-threaded tokio runtime and
//!   talks to it only over `mpsc`.
//! * **Logging** — [`logging::JsonLogger`] JSON lines in
//!   `<data-dir>/logs/daemon.log` with bounded rotation, never carrying
//!   payloads, prompts or credentials.
//! * **Graceful shutdown** — SIGTERM/SIGINT stop claiming; an in-flight
//!   tick is given up to [`DaemonConfig::drain_timeout`] (≤30 s by
//!   default) to finish, then the engine is stopped and the lock
//!   released. Abandoned claims keep their leases, so a later daemon
//!   reclaims them (at-least-once + idempotent handlers, T01 D3).
//!
//! Not here (by design): control socket (#24), HTTP listener (#26),
//! `runs` table (#28), or any event handler kinds — those arrive with
//! slices 5–7 and T02/T03. The daemon runs a registry it is given, so
//! slice 5 can add handlers without changing this process shell.

pub mod client;
pub mod control;
pub mod lock;
pub mod logging;
pub mod protocol;
pub mod runtime;
pub mod session;
pub mod session_conn;
pub mod snapshot;

use crate::approver::Approver;
use crate::config::AppConfig;
use crate::dispatcher::{DispatchReport, Dispatcher, DispatcherConfig, HandlerRegistry};
use crate::store::{now_unix, Db, SqliteStoreError};
use control::{ControlConfig, ControlError, ControlServer, ControlState, TurnRunner};
use lock::{InstanceLock, LockError};
use logging::{FieldValue, JsonLogger, Level, LogConfig};
use runtime::{EngineHandle, EngineTurnRunner, DEFAULT_ENGINE_STOP_TIMEOUT};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{signal, Signal, SignalKind};

/// SIGTERM drain budget (card: "wait for in-flight handlers up to 30 s").
pub const DEFAULT_DRAIN_SECS: u64 = 30;
/// Current log file size cap before rotation.
pub const DEFAULT_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Rotated log files kept.
pub const DEFAULT_LOG_BACKUPS: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonConfig {
    pub data_dir: PathBuf,
    pub drain_timeout: Duration,
    pub dispatcher: DispatcherConfig,
    pub log: LogConfig,
    pub control: ControlConfig,
    /// Parsed but not bound: the HTTP ingress listener is #26's concern.
    /// Stored so `ember daemon --http` is accepted and reported, never
    /// silently ignored.
    pub http_bind: Option<String>,
}

impl DaemonConfig {
    /// Daemon knobs from the environment, with the dispatcher tier
    /// (`EMBER_DISPATCH_CONCURRENCY`, `EMBER_EVENT_LEASE_SECS`) passed
    /// in by the caller from [`DispatcherConfig::from_env`].
    pub fn from_env(data_dir: PathBuf, dispatcher: DispatcherConfig) -> DaemonConfig {
        let lookup = |name: &str| std::env::var(name).ok();
        DaemonConfig::from_lookup(data_dir, dispatcher, lookup)
    }

    /// Pure, testable constructor: `EMBER_DAEMON_DRAIN_SECS` (30),
    /// `EMBER_DAEMON_LOG_MAX_BYTES` (4 MiB), `EMBER_DAEMON_LOG_BACKUPS` (3).
    pub fn from_lookup<F>(
        data_dir: PathBuf,
        dispatcher: DispatcherConfig,
        mut lookup: F,
    ) -> DaemonConfig
    where
        F: FnMut(&str) -> Option<String>,
    {
        let drain_secs = setting_u64(lookup("EMBER_DAEMON_DRAIN_SECS"), DEFAULT_DRAIN_SECS);
        let max_bytes = setting_u64(lookup("EMBER_DAEMON_LOG_MAX_BYTES"), DEFAULT_LOG_MAX_BYTES);
        let backups = setting_u64(
            lookup("EMBER_DAEMON_LOG_BACKUPS"),
            DEFAULT_LOG_BACKUPS as u64,
        );
        DaemonConfig {
            log: LogConfig::in_data_dir(&data_dir, max_bytes, backups as usize),
            control: ControlConfig::from_lookup(&data_dir, &mut lookup),
            http_bind: lookup("EMBER_DAEMON_HTTP").filter(|v| !v.trim().is_empty()),
            data_dir,
            drain_timeout: Duration::from_secs(drain_secs),
            dispatcher,
        }
    }
}

/// Missing, unparsable or negative settings fall back to the default.
fn setting_u64(value: Option<String>, fallback: u64) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(fallback)
}

#[derive(Debug)]
pub enum DaemonError {
    AlreadyRunning { pid: Option<i32> },
    Lock,
    Store(SqliteStoreError),
    Log,
    Engine(runtime::EngineError),
    Runtime,
    Signals,
    Control(ControlError),
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DaemonError::AlreadyRunning { pid: Some(pid) } => write!(
                f,
                "another ember daemon is already running for this data dir (pid {pid})"
            ),
            DaemonError::AlreadyRunning { pid: None } => {
                f.write_str("another ember daemon is already running for this data dir")
            }
            DaemonError::Lock => f.write_str("cannot take the daemon instance lock"),
            DaemonError::Store(e) => write!(f, "{e}"),
            DaemonError::Log => f.write_str("cannot open the daemon log"),
            DaemonError::Engine(e) => write!(f, "{e}"),
            DaemonError::Runtime => f.write_str("cannot start the daemon I/O runtime"),
            DaemonError::Signals => f.write_str("cannot install the daemon signal handlers"),
            DaemonError::Control(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DaemonError {}

impl From<SqliteStoreError> for DaemonError {
    fn from(e: SqliteStoreError) -> Self {
        DaemonError::Store(e)
    }
}

impl From<LockError> for DaemonError {
    fn from(e: LockError) -> Self {
        match e {
            LockError::AlreadyRunning { pid } => DaemonError::AlreadyRunning { pid },
            LockError::Io => DaemonError::Lock,
        }
    }
}

impl From<runtime::EngineError> for DaemonError {
    fn from(e: runtime::EngineError) -> Self {
        DaemonError::Engine(e)
    }
}

impl From<ControlError> for DaemonError {
    fn from(e: ControlError) -> Self {
        DaemonError::Control(e)
    }
}

/// How the daemon stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonExit {
    /// Signalled; no work was in flight (or it finished inside budget).
    Drained,
    /// Signalled with work in flight that exceeded the drain budget; its
    /// claims keep their leases for the next daemon to reclaim.
    DrainTimeout,
}

impl DaemonExit {
    pub fn as_str(self) -> &'static str {
        match self {
            DaemonExit::Drained => "drained",
            DaemonExit::DrainTimeout => "drain_timeout",
        }
    }
}

/// One running daemon: lock + log + database + engine + control socket
/// + dispatcher.
pub struct Daemon {
    config: DaemonConfig,
    db: Db,
    registry: HandlerRegistry,
    logger: JsonLogger,
    engine: EngineHandle,
    /// The bound control socket; served for the daemon's lifetime and
    /// unlinked when the daemon is dropped ([`ControlServer::drop`]).
    control: Option<ControlServer>,
    /// Released when the daemon is dropped (flock closes with the fd).
    _lock: InstanceLock,
}

impl Daemon {
    /// Take ownership of the data dir (flock first), open the log and
    /// the database, record `instance_pid`/`instance_started_at`, bring
    /// up the engine thread, then bind the control socket. Returns a
    /// fail-closed [`DaemonError::AlreadyRunning`] if another daemon
    /// holds the lock.
    pub fn open(
        config: DaemonConfig,
        app: AppConfig,
        registry: HandlerRegistry,
        approver: Arc<dyn Approver>,
    ) -> Result<Daemon, DaemonError> {
        Daemon::open_with_runner(config, app, registry, approver, None)
    }

    /// As [`Daemon::open`], but with an explicit [`TurnRunner`] seam. The
    /// production daemon passes `None` (the engine-actor runner); tests
    /// pass a fake that simulates an in-flight tool.
    pub fn open_with_runner(
        config: DaemonConfig,
        app: AppConfig,
        registry: HandlerRegistry,
        approver: Arc<dyn Approver>,
        runner: Option<Arc<dyn TurnRunner>>,
    ) -> Result<Daemon, DaemonError> {
        Daemon::open_with_runner_and_hub(config, app, registry, approver, runner, None)
    }

    /// As [`Daemon::open_with_runner`], but the caller supplies the
    /// [`session::SessionHub`] its approver (a
    /// [`session::DaemonApprover`]) and the control socket share.
    pub fn open_with_runner_and_hub(
        config: DaemonConfig,
        app: AppConfig,
        registry: HandlerRegistry,
        approver: Arc<dyn Approver>,
        runner: Option<Arc<dyn TurnRunner>>,
        hub: Option<Arc<session::SessionHub>>,
    ) -> Result<Daemon, DaemonError> {
        // Flock *before* the database is opened and before the control
        // socket's stale-cleanup runs (T01 D1): a second instance fails
        // here and never touches a live daemon's socket or DB.
        let lock = InstanceLock::acquire(&config.data_dir, std::process::id())?;
        let mut logger = JsonLogger::open(config.log.clone()).map_err(|_| DaemonError::Log)?;
        let db = Db::open(&app.db_path)?;
        let pid = std::process::id();
        let started_at = now_unix();
        db.set_daemon_state("instance_pid", &pid.to_string())?;
        db.set_daemon_state("instance_started_at", &started_at.to_string())?;
        logger.log(
            Level::Info,
            "daemon.open",
            &[
                ("pid", FieldValue::Number(i64::from(pid))),
                ("started_at", FieldValue::Number(started_at)),
            ],
        );
        let hub = hub.unwrap_or_else(|| Arc::new(session::SessionHub::new()));
        let engine = runtime::spawn_engine_with_hub(app, approver, hub.clone())?;
        let runner = runner.unwrap_or_else(|| {
            Arc::new(EngineTurnRunner::new_with_flag(
                engine.control(),
                hub.turn_active_flag(),
            ))
        });
        let state = ControlState::new_with_session(
            db.clone(),
            runner,
            config.control.socket_path.clone(),
            env!("CARGO_PKG_VERSION"),
            engine.control(),
            hub,
        );
        let control = ControlServer::bind(&config.control, state)?;
        let socket = control.socket_path().display().to_string();
        logger.log(
            Level::Info,
            "daemon.control.listen",
            &[("socket", FieldValue::Text(&socket))],
        );
        Ok(Daemon {
            config,
            db,
            registry,
            logger,
            engine,
            control: Some(control),
            _lock: lock,
        })
    }

    /// Path of the instance lock file (for operator output/tests).
    pub fn lock_path(&self) -> &std::path::Path {
        self._lock.path()
    }

    /// Path of the daemon log.
    pub fn log_path(&self) -> &std::path::Path {
        self.logger.path()
    }

    /// Path of the bound control socket (for operator output/tests).
    pub fn socket_path(&self) -> &Path {
        &self.config.control.socket_path
    }

    /// Run until SIGTERM/SIGINT (or an engine/store failure). Blocks;
    /// the caller's process is the foreground daemon.
    pub fn run(mut self) -> Result<DaemonExit, DaemonError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ember-daemon-io")
            .enable_all()
            .build()
            .map_err(|_| DaemonError::Runtime)?;
        let registry = std::mem::take(&mut self.registry);
        let control = self.control.take();
        let exit = runtime.block_on(run_loop(
            &self.config,
            &self.db,
            registry,
            &mut self.logger,
            self.engine,
            control,
        ))?;
        self.logger.log(
            Level::Info,
            "daemon.exit",
            &[("exit", FieldValue::Text(exit.as_str()))],
        );
        Ok(exit)
    }
}

async fn run_loop(
    config: &DaemonConfig,
    db: &Db,
    registry: HandlerRegistry,
    logger: &mut JsonLogger,
    engine: EngineHandle,
    control: Option<ControlServer>,
) -> Result<DaemonExit, DaemonError> {
    let dispatcher = Dispatcher::new(db.clone(), registry, config.dispatcher.clone());
    let mut sigterm = signal(SignalKind::terminate()).map_err(|_| DaemonError::Signals)?;
    let mut sigint = signal(SignalKind::interrupt()).map_err(|_| DaemonError::Signals)?;
    // The control socket is served for the daemon's lifetime; a client
    // `shutdown` drains exactly like SIGTERM.
    let control_state = control.as_ref().map(|c| Arc::clone(c.state()));
    let control_task = control.map(|c| tokio::spawn(c.serve()));
    let root_thread = engine.status().root_thread_id.clone().unwrap_or_default();
    logger.log(
        Level::Info,
        "daemon.start",
        &[
            ("pid", FieldValue::Number(i64::from(std::process::id()))),
            ("root_thread", FieldValue::Text(&root_thread)),
            (
                "drain_secs",
                FieldValue::Number(config.drain_timeout.as_secs() as i64),
            ),
        ],
    );
    // Startup lease reclaim, explicitly before the first claim
    // (acceptance: a SIGKILLed claim is recovered on restart).
    match db.reclaim_expired_leases(now_unix()) {
        Ok(reclaimed) => logger.log(
            Level::Info,
            "startup.reclaim",
            &[("reclaimed", FieldValue::Number(reclaimed as i64))],
        ),
        Err(_) => logger.log(Level::Error, "startup.reclaim.error", &[]),
    }
    let exit = claim_loop(
        config,
        &dispatcher,
        logger,
        &mut sigterm,
        &mut sigint,
        control_state.as_deref(),
    )
    .await?;
    // Stop the control listener (a signal-initiated drain must not leave
    // it accepting) and let any in-flight connection handler finish.
    if let Some(state) = &control_state {
        state.shutdown();
    }
    if let Some(task) = control_task {
        let _ = task.await;
    }
    let acknowledged = engine.shutdown(DEFAULT_ENGINE_STOP_TIMEOUT).await;
    logger.log(
        if acknowledged {
            Level::Info
        } else {
            Level::Warn
        },
        "daemon.engine.stop",
        &[(
            "acknowledged",
            FieldValue::Number(if acknowledged { 1 } else { 0 }),
        )],
    );
    Ok(exit)
}

enum TickOutcome {
    Processed(DispatchReport),
    Drained(DispatchReport),
    DrainTimeout,
}

/// Claim/dispatch loop: one tick at a time, abandoned at the drain
/// deadline once a stop signal has been seen.
async fn claim_loop(
    config: &DaemonConfig,
    dispatcher: &Dispatcher,
    logger: &mut JsonLogger,
    sigterm: &mut Signal,
    sigint: &mut Signal,
    control: Option<&ControlState>,
) -> Result<DaemonExit, DaemonError> {
    loop {
        match tick_with_signals(config, dispatcher, logger, sigterm, sigint, control).await? {
            TickOutcome::Processed(report) => {
                log_report(logger, &report);
                if let Some(exit) =
                    wait_poll_or_signal(config, logger, sigterm, sigint, control).await
                {
                    return Ok(exit);
                }
            }
            TickOutcome::Drained(report) => {
                log_report(logger, &report);
                logger.log(Level::Info, "daemon.drain.done", &[]);
                return Ok(DaemonExit::Drained);
            }
            TickOutcome::DrainTimeout => {
                logger.log(
                    Level::Warn,
                    "daemon.drain.timeout",
                    &[(
                        "drain_secs",
                        FieldValue::Number(config.drain_timeout.as_secs() as i64),
                    )],
                );
                return Ok(DaemonExit::DrainTimeout);
            }
        }
    }
}

/// Resolve when a control-socket `shutdown` arrives; never when there is
/// no control socket.
async fn control_shutdown(control: Option<&ControlState>) {
    match control {
        Some(state) => state.wait_for_shutdown().await,
        None => std::future::pending::<()>().await,
    }
}

async fn tick_with_signals(
    config: &DaemonConfig,
    dispatcher: &Dispatcher,
    logger: &mut JsonLogger,
    sigterm: &mut Signal,
    sigint: &mut Signal,
    control: Option<&ControlState>,
) -> Result<TickOutcome, DaemonError> {
    let tick = dispatcher.tick(now_unix());
    tokio::pin!(tick);
    let mut drain_deadline: Option<tokio::time::Instant> = None;
    loop {
        let at =
            drain_deadline.unwrap_or_else(|| tokio::time::Instant::now() + config.drain_timeout);
        tokio::select! {
            result = &mut tick => {
                let report = result.map_err(DaemonError::Store)?;
                return Ok(if drain_deadline.is_some() {
                    TickOutcome::Drained(report)
                } else {
                    TickOutcome::Processed(report)
                });
            }
            _ = sigterm.recv() => {
                if drain_deadline.is_none() {
                    drain_deadline = Some(at);
                    log_signal(logger, "SIGTERM");
                }
            }
            _ = sigint.recv() => {
                if drain_deadline.is_none() {
                    drain_deadline = Some(at);
                    log_signal(logger, "SIGINT");
                }
            }
            _ = control_shutdown(control) => {
                if drain_deadline.is_none() {
                    drain_deadline = Some(at);
                    log_signal(logger, "control.shutdown");
                }
            }
            _ = tokio::time::sleep_until(at), if drain_deadline.is_some() => {
                return Ok(TickOutcome::DrainTimeout);
            }
        }
    }
}

/// Between ticks: sleep out the poll interval, but stop immediately on
/// a signal (nothing is in flight, so this is a clean drain).
async fn wait_poll_or_signal(
    config: &DaemonConfig,
    logger: &mut JsonLogger,
    sigterm: &mut Signal,
    sigint: &mut Signal,
    control: Option<&ControlState>,
) -> Option<DaemonExit> {
    if config.dispatcher.poll_interval.is_zero() {
        return None;
    }
    tokio::select! {
        _ = tokio::time::sleep(config.dispatcher.poll_interval) => None,
        _ = sigterm.recv() => {
            log_signal(logger, "SIGTERM");
            Some(DaemonExit::Drained)
        }
        _ = sigint.recv() => {
            log_signal(logger, "SIGINT");
            Some(DaemonExit::Drained)
        }
        _ = control_shutdown(control) => {
            log_signal(logger, "control.shutdown");
            Some(DaemonExit::Drained)
        }
    }
}

fn log_signal(logger: &mut JsonLogger, name: &str) {
    logger.log(
        Level::Info,
        "daemon.signal",
        &[("signal", FieldValue::Text(name))],
    );
}

fn log_report(logger: &mut JsonLogger, report: &DispatchReport) {
    logger.log(
        Level::Info,
        "dispatch.tick",
        &[
            ("reclaimed", FieldValue::Number(report.reclaimed as i64)),
            ("claimed", FieldValue::Number(report.claimed as i64)),
            (
                "skipped_paused",
                FieldValue::Number(report.skipped_paused as i64),
            ),
            ("completed", FieldValue::Number(report.completed as i64)),
            ("retried", FieldValue::Number(report.retried as i64)),
            ("failed", FieldValue::Number(report.failed as i64)),
            (
                "dead_lettered",
                FieldValue::Number(report.dead_lettered as i64),
            ),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_of(pairs: &[(&str, &str)]) -> impl FnMut(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn config_defaults_and_overrides() {
        let dir = PathBuf::from("/tmp/ember-data");
        let config =
            DaemonConfig::from_lookup(dir.clone(), DispatcherConfig::default(), lookup_of(&[]));
        assert_eq!(config.drain_timeout, Duration::from_secs(30));
        assert_eq!(config.log.max_bytes, 4 * 1024 * 1024);
        assert_eq!(config.log.backups, 3);
        assert_eq!(config.log.path, dir.join("logs").join("daemon.log"));

        let config = DaemonConfig::from_lookup(
            dir.clone(),
            DispatcherConfig::default(),
            lookup_of(&[
                ("EMBER_DAEMON_DRAIN_SECS", "1"),
                ("EMBER_DAEMON_LOG_MAX_BYTES", "512"),
                ("EMBER_DAEMON_LOG_BACKUPS", "0"),
            ]),
        );
        assert_eq!(config.drain_timeout, Duration::from_secs(1));
        assert_eq!(config.log.max_bytes, 512);
        assert_eq!(config.log.backups, 0);

        // Garbage and negatives fall back per setting.
        let config = DaemonConfig::from_lookup(
            dir,
            DispatcherConfig::default(),
            lookup_of(&[
                ("EMBER_DAEMON_DRAIN_SECS", "-5"),
                ("EMBER_DAEMON_LOG_MAX_BYTES", "big"),
                ("EMBER_DAEMON_LOG_BACKUPS", ""),
            ]),
        );
        assert_eq!(config.drain_timeout, Duration::from_secs(30));
        assert_eq!(config.log.max_bytes, 4 * 1024 * 1024);
        assert_eq!(config.log.backups, 3);
    }

    #[test]
    fn exit_names_are_stable() {
        assert_eq!(DaemonExit::Drained.as_str(), "drained");
        assert_eq!(DaemonExit::DrainTimeout.as_str(), "drain_timeout");
    }
}
