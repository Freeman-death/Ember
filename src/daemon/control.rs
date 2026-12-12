//! Daemon control socket (T01 slice 5, step 2).
//!
//! The daemon is the single writer of queue state (T01 D1), so clients
//! do not open the database for mutation — they send commands over a
//! Unix domain socket. This module is the server half:
//!
//! * **Ownership = authentication.** The socket lives at
//!   `<data-dir>/ember.sock` and is `chmod 0600` after `bind`, so only
//!   the owning user can `connect`. There is no token or password in
//!   the payload; a non-owner is refused by the kernel at `connect`.
//! * **Flock before cleanup.** Binding happens *after* the caller holds
//!   the instance `flock` (`daemon::lock`), so a leftover socket file
//!   (`<data-dir>/ember.sock` from a daemon that died between `bind` and
//!   exit) can only be stale and is safe to unlink. A live daemon's
//!   socket is never touched: a second instance fails at the lock and
//!   never reaches this module.
//! * **Bounded.** One request is one line, at most
//!   [`protocol::MAX_REQUEST_BYTES`]; concurrent connections are capped
//!   at [`protocol::MAX_CONNECTIONS`]. A malformed or oversized line is
//!   answered with a typed error frame and the connection stays usable.
//! * **Owned cleanup.** Only the socket this process bound is unlinked
//!   on drop (matched by device + inode), so a restart that lost the
//!   race can never delete a successor's socket.
//!
//! Pause is queue filtering (T01 D5), never an event status: a
//! `run.pause` sets the `run_paused:<run_id>` flag the dispatcher already
//! reads, and — per the D5 strengths — asks the [`TurnRunner`] seam to
//! interrupt the active turn softly (let the in-flight tool call finish,
//! then `Session::request_interrupt`) or hard (`--now`: cancel now and
//! persist the interruption). The `TurnRunner` is a seam because the
//! turn executor arrives with T02/T03; the production implementation
//! forwards to the D2 engine actor.

use crate::daemon::protocol::{
    self, ErrorCode, EventView, Request, RequestEnvelope, ResponseEnvelope, RunsListResult,
    StatusResult, MAX_CONNECTIONS, MAX_REQUEST_BYTES, PROTOCOL_VERSION,
};
use crate::daemon::session_conn::is_session_request;
use crate::store::{now_unix, Db};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::net::UnixStream;
use tokio::sync::{watch, Mutex, Semaphore};

pub use async_trait::async_trait;

use std::os::unix::net::UnixListener as StdUnixListener;

/// Socket file name inside the data dir (T01 D1, card Ops).
pub const SOCKET_FILE_NAME: &str = "ember.sock";

/// `EMBER_DAEMON_SOCKET` override (card Config); falls back to
/// `<data-dir>/ember.sock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlConfig {
    pub socket_path: PathBuf,
}

impl ControlConfig {
    pub fn resolve(data_dir: &Path) -> ControlConfig {
        ControlConfig::from_lookup(data_dir, |name| std::env::var(name).ok())
    }

    /// Pure constructor: a non-empty `EMBER_DAEMON_SOCKET` wins, else
    /// `<data-dir>/ember.sock`.
    pub fn from_lookup<F>(data_dir: &Path, mut lookup: F) -> ControlConfig
    where
        F: FnMut(&str) -> Option<String>,
    {
        let override_path = lookup("EMBER_DAEMON_SOCKET")
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);
        ControlConfig {
            socket_path: override_path.unwrap_or_else(|| data_dir.join(SOCKET_FILE_NAME)),
        }
    }
}

#[derive(Debug)]
pub enum ControlError {
    /// The socket's parent directory could not be created.
    Path,
    /// A stale socket file could not be unlinked.
    StaleUnlink,
    /// `bind` failed (e.g. a live socket already answers).
    Bind,
    /// The socket could not be `chmod 0600`.
    Permissions,
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ControlError::Path => f.write_str("cannot create the control socket directory"),
            ControlError::StaleUnlink => f.write_str("cannot clear the stale control socket"),
            ControlError::Bind => f.write_str("cannot bind the control socket"),
            ControlError::Permissions => {
                f.write_str("cannot restrict the control socket to the owner")
            }
        }
    }
}

impl std::error::Error for ControlError {}

/// The turn-interrupt seam (T01 D5 pause strengths). The production
/// implementation forwards to the D2 engine actor; tests inject a fake
/// that simulates an in-flight tool so the soft/hard ordering is
/// provable over the real socket.
#[async_trait]
pub trait TurnRunner: Send + Sync {
    /// Is a turn currently in flight?
    fn turn_active(&self) -> bool;

    /// Soft pause: finish the in-flight tool call, then deliver
    /// `Session::request_interrupt`.
    async fn interrupt_soft(&self) -> Result<(), String>;

    /// Hard pause (`--now`): cancel the active turn immediately.
    async fn interrupt_now(&self) -> Result<(), String>;
}

/// State the connection handlers share. Built by the daemon once the
/// database and engine are up.
pub struct ControlState {
    db: Db,
    runner: Arc<dyn TurnRunner>,
    socket_path: PathBuf,
    daemon_version: String,
    shutdown: watch::Sender<bool>,
    session_engine: Option<crate::daemon::runtime::EngineControl>,
    session_hub: Option<Arc<crate::daemon::session::SessionHub>>,
}

impl ControlState {
    pub fn new(
        db: Db,
        runner: Arc<dyn TurnRunner>,
        socket_path: PathBuf,
        daemon_version: impl Into<String>,
    ) -> Arc<ControlState> {
        ControlState::new_with_session(db, runner, socket_path, daemon_version, None, None)
    }

    /// As [`ControlState::new`], plus the slice-6 session engine/hub.
    pub fn new_with_session(
        db: Db,
        runner: Arc<dyn TurnRunner>,
        socket_path: PathBuf,
        daemon_version: impl Into<String>,
        session_engine: impl Into<Option<crate::daemon::runtime::EngineControl>>,
        session_hub: impl Into<Option<Arc<crate::daemon::session::SessionHub>>>,
    ) -> Arc<ControlState> {
        let (shutdown, _rx) = watch::channel(false);
        Arc::new(ControlState {
            db,
            runner,
            socket_path,
            daemon_version: daemon_version.into(),
            shutdown,
            session_engine: session_engine.into(),
            session_hub: session_hub.into(),
        })
    }

    pub fn session_engine(&self) -> Option<&crate::daemon::runtime::EngineControl> {
        self.session_engine.as_ref()
    }

    pub fn session_hub(&self) -> Option<&Arc<crate::daemon::session::SessionHub>> {
        self.session_hub.as_ref()
    }

    /// Path of the control socket (for operator output/tests).
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Wait until a client asked for `shutdown` (returns immediately if
    /// it already did).
    pub async fn wait_for_shutdown(&self) {
        let mut rx = self.shutdown.subscribe();
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Ask the daemon to stop: the accept loop and any `follow` stream
    /// end, and the daemon's claim loop drains like a SIGTERM.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }
}

/// A bound control socket: it owns the listener and removes *its* file
/// on drop.
pub struct ControlServer {
    /// The std listener, taken by [`ControlServer::serve`] and converted
    /// to a tokio listener inside the daemon's runtime. `None` once
    /// serving has begun.
    listener: Option<StdUnixListener>,
    socket_path: PathBuf,
    /// `(device, inode)` of the socket we bound — proves ownership
    /// before unlinking on drop.
    owned: (u64, u64),
    state: Arc<ControlState>,
}

impl ControlServer {
    /// Bind `<config.socket_path>` and restrict it to `0600`.
    ///
    /// The caller MUST already hold the instance flock (the daemon takes
    /// it in `lock.rs` before this runs), which is what makes removing
    /// an existing socket file safe: no other live daemon can own it.
    pub fn bind(
        config: &ControlConfig,
        state: Arc<ControlState>,
    ) -> Result<ControlServer, ControlError> {
        let path = &config.socket_path;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|_| ControlError::Path)?;
            }
        }
        if path.exists() {
            // Flock is already held ⇒ any existing socket is stale.
            std::fs::remove_file(path).map_err(|_| ControlError::StaleUnlink)?;
        }
        let listener = StdUnixListener::bind(path).map_err(|_| ControlError::Bind)?;
        set_owner_only(path)?;
        let owned = socket_identity(path).map_err(|_| ControlError::Path)?;
        Ok(ControlServer {
            listener: Some(listener),
            socket_path: path.clone(),
            owned,
            state,
        })
    }

    /// The socket path this server owns.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Shared state (so the daemon can await `shutdown`).
    pub fn state(&self) -> &Arc<ControlState> {
        &self.state
    }

    /// Serve connections until the daemon stops. The accept loop races
    /// `shutdown` against new connections; the connection count is
    /// capped by [`MAX_CONNECTIONS`] and the body of this future can be
    /// selected against the daemon's signal handling.
    pub async fn serve(mut self) {
        let std_listener = match self.listener.take() {
            Some(listener) => listener,
            None => return,
        };
        if std_listener.set_nonblocking(true).is_err() {
            return;
        }
        let listener = match tokio::net::UnixListener::from_std(std_listener) {
            Ok(listener) => listener,
            Err(_) => return,
        };
        let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            tokio::select! {
                _ = self.state.wait_for_shutdown() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _addr)) = accepted else {
                        // A transient accept error must not tear the
                        // listener down; try again on the next tick.
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        continue;
                    };
                    let permit = match Arc::clone(&permits).try_acquire_owned() {
                        Ok(permit) => permit,
                        // At capacity: refuse by dropping the stream.
                        Err(_) => continue,
                    };
                    let state = Arc::clone(&self.state);
                    tokio::spawn(async move {
                        let _permit = permit;
                        handle_connection(stream, state).await;
                    });
                }
            }
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        // Only unlink the socket this process bound.
        match socket_identity(&self.socket_path) {
            Ok(id) if id == self.owned => {
                let _ = std::fs::remove_file(&self.socket_path);
            }
            _ => {}
        }
    }
}

fn set_owner_only(path: &Path) -> Result<(), ControlError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| ControlError::Permissions)
}

fn socket_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

// ------------------------------------------------------------ connection

async fn handle_connection(stream: UnixStream, state: Arc<ControlState>) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(read_half);
    let writer: crate::daemon::session::ConnWriter =
        Arc::new(Mutex::new(BufWriter::new(write_half)));
    let mut attached: Option<crate::daemon::session::Attached> = None;
    loop {
        let line = match read_line_bounded(&mut reader).await {
            Ok(LineRead::Eof) => break,
            Ok(LineRead::Line(bytes)) => bytes,
            Err(LineError::TooLarge) => {
                let frame = ResponseEnvelope::error(
                    "",
                    ErrorCode::PayloadTooLarge,
                    "request line exceeds the maximum size",
                );
                let _ = write_frame(&writer, &frame).await;
                // The stream is out of sync; close rather than guess.
                break;
            }
            Err(LineError::Io) => break,
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue; // tolerate blank keep-alive lines
        }
        let text = match std::str::from_utf8(&line) {
            Ok(text) => text,
            Err(_) => {
                let frame =
                    ResponseEnvelope::error("", ErrorCode::BadRequest, "request is not UTF-8");
                if write_frame(&writer, &frame).await.is_err() {
                    break;
                }
                continue;
            }
        };
        match protocol::parse_request(text.trim_end()) {
            Ok(env) => {
                if is_session_request(&env.cmd) {
                    match (state.session_engine(), state.session_hub()) {
                        (Some(engine), Some(hub)) => {
                            let engine = engine.clone();
                            let hub = Arc::clone(hub);
                            match crate::daemon::session::dispatch_session(
                                &env,
                                &engine,
                                &hub,
                                writer.clone(),
                                &attached,
                            )
                            .await
                            {
                                Ok(Some(new_attached)) => {
                                    if let Some(old) = attached.take() {
                                        crate::daemon::session::detach_on_disconnect(
                                            &engine, &hub, &old,
                                        );
                                    }
                                    attached = Some(new_attached);
                                }
                                Ok(None) => {}
                                Err(_) => break,
                            }
                        }
                        _ => {
                            let frame = ResponseEnvelope::error(
                                &env.id,
                                ErrorCode::Internal,
                                "session engine is not available",
                            );
                            if write_frame(&writer, &frame).await.is_err() {
                                break;
                            }
                        }
                    }
                } else if dispatch(&env, &mut reader, &writer, &state).await.is_err() {
                    break;
                }
            }
            Err(protocol::IncomingError::VersionMismatch(got)) => {
                let id = best_effort_id(text);
                let frame = ResponseEnvelope::error(
                    id,
                    ErrorCode::VersionMismatch,
                    format!(
                        "protocol version {got} is not supported (expected {PROTOCOL_VERSION})"
                    ),
                );
                if write_frame(&writer, &frame).await.is_err() {
                    break;
                }
            }
            Err(protocol::IncomingError::TooLarge) => {
                let frame = ResponseEnvelope::error(
                    best_effort_id(text),
                    ErrorCode::PayloadTooLarge,
                    "request line exceeds the maximum size",
                );
                if write_frame(&writer, &frame).await.is_err() {
                    break;
                }
            }
            Err(protocol::IncomingError::Malformed) => {
                let frame = ResponseEnvelope::error(
                    best_effort_id(text),
                    ErrorCode::BadRequest,
                    "malformed request line",
                );
                if write_frame(&writer, &frame).await.is_err() {
                    break;
                }
            }
        }
    }
    if let Some(att) = attached.take() {
        if let (Some(engine), Some(hub)) = (state.session_engine(), state.session_hub()) {
            crate::daemon::session::detach_on_disconnect(engine, hub, &att);
        }
    }
}

/// Best-effort `id` for an error frame whose envelope did not parse —
/// so a client can still correlate the failure.
fn best_effort_id(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("id").and_then(|id| id.as_str()).map(str::to_string))
        .unwrap_or_default()
}

async fn dispatch<R, W>(
    env: &RequestEnvelope,
    reader: &mut R,
    writer: &Arc<Mutex<W>>,
    state: &Arc<ControlState>,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match &env.cmd {
        Request::Status => {
            let result = status_result(state)?;
            write_frame(writer, &ResponseEnvelope::reply(&env.id, result)).await
        }
        Request::RunsList => {
            let result =
                serde_json::to_value(RunsListResult::empty()).unwrap_or(serde_json::Value::Null);
            write_frame(writer, &ResponseEnvelope::reply(&env.id, result)).await
        }
        Request::RunPause { run_id, now } => {
            let result = pause_run(state, run_id, *now).await?;
            write_frame(writer, &ResponseEnvelope::reply(&env.id, result)).await
        }
        Request::RunResume { run_id } => {
            let result = resume_run(state, run_id)?;
            write_frame(writer, &ResponseEnvelope::reply(&env.id, result)).await
        }
        Request::GlobalPause => {
            let result = set_global_pause(state, true)?;
            write_frame(writer, &ResponseEnvelope::reply(&env.id, result)).await
        }
        Request::GlobalResume => {
            let result = set_global_pause(state, false)?;
            write_frame(writer, &ResponseEnvelope::reply(&env.id, result)).await
        }
        Request::EventsTail { run_id, follow } => {
            if *follow {
                stream_events(reader, writer, state, &env.id, run_id.as_deref()).await
            } else {
                let result = read_events(state, run_id.as_deref())?;
                write_frame(writer, &ResponseEnvelope::reply(&env.id, result)).await
            }
        }
        Request::Shutdown => {
            state.shutdown();
            let result = serde_json::json!({ "stopping": true });
            write_frame(writer, &ResponseEnvelope::reply(&env.id, result)).await
        }
        // Session commands are intercepted in `handle_connection`
        // (they need the concrete connection writer for streaming);
        // reaching this generic dispatch means no session engine.
        Request::SessionInit { .. }
        | Request::SessionAttach { .. }
        | Request::SessionDetach { .. }
        | Request::SessionPrompt { .. }
        | Request::SessionInterrupt { .. }
        | Request::SessionEffect { .. }
        | Request::ApprovalDecide { .. } => {
            write_frame(
                writer,
                &ResponseEnvelope::error(
                    &env.id,
                    ErrorCode::Internal,
                    "session engine is not available",
                ),
            )
            .await
        }
    }
}

fn status_result(state: &Arc<ControlState>) -> io::Result<serde_json::Value> {
    let counts = state.db.event_status_counts().map_err(internal)?;
    let paused = state.db.paused_runs().map_err(internal)?;
    let global = state.db.is_global_paused().map_err(internal)?;
    let result = StatusResult {
        pid: std::process::id(),
        daemon_version: state.daemon_version.clone(),
        protocol_version: PROTOCOL_VERSION,
        socket: state.socket_path.display().to_string(),
        global_paused: global,
        paused_runs: paused,
        turn_active: state.runner.turn_active(),
        events: crate::daemon::protocol::EventCounts {
            pending: counts.pending,
            claimed: counts.claimed,
            done: counts.done,
            failed: counts.failed,
            dead: counts.dead,
        },
    };
    serde_json::to_value(result).map_err(internal)
}

async fn pause_run(
    state: &Arc<ControlState>,
    run_id: &str,
    now: bool,
) -> io::Result<serde_json::Value> {
    state.db.set_run_paused(run_id, true).map_err(internal)?;
    if now {
        // Hard strength: persist the interruption and cancel the turn.
        state
            .db
            .set_daemon_state(
                &format!("run_interrupted:{run_id}"),
                &now_unix().to_string(),
            )
            .map_err(internal)?;
        state.runner.interrupt_now().await.map_err(internal_msg)?;
    } else {
        // Soft strength: let the in-flight tool finish, then interrupt.
        state.runner.interrupt_soft().await.map_err(internal_msg)?;
    }
    Ok(serde_json::json!({ "run_id": run_id, "paused": true, "now": now }))
}

fn resume_run(state: &Arc<ControlState>, run_id: &str) -> io::Result<serde_json::Value> {
    state.db.set_run_paused(run_id, false).map_err(internal)?;
    // Clear any persisted hard-pause interruption.
    state
        .db
        .set_daemon_state(&format!("run_interrupted:{run_id}"), "0")
        .map_err(internal)?;
    Ok(serde_json::json!({ "run_id": run_id, "paused": false }))
}

fn set_global_pause(state: &Arc<ControlState>, paused: bool) -> io::Result<serde_json::Value> {
    state.db.set_global_paused(paused).map_err(internal)?;
    Ok(serde_json::json!({ "global_paused": paused }))
}

fn read_events(state: &Arc<ControlState>, run_id: Option<&str>) -> io::Result<serde_json::Value> {
    let events = state.db.list_events(run_id, 200).map_err(internal)?;
    let views: Vec<EventView> = events.iter().map(EventView::from_record).collect();
    Ok(serde_json::json!({ "events": views }))
}

async fn stream_events<R, W>(
    reader: &mut R,
    writer: &Arc<Mutex<W>>,
    state: &Arc<ControlState>,
    id: &str,
    run_id: Option<&str>,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // First frame: everything matching now, then poll for new rows.
    let mut last_id: i64 = 0;
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(50));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = state.wait_for_shutdown() => {
                return write_frame(writer, &ResponseEnvelope::end(id)).await;
            }
            incoming = reader.fill_buf() => {
                match incoming {
                    // EOF: the client disconnected — stop streaming.
                    Ok([]) => return Ok(()),
                    // Any bytes on a follow stream are unexpected; consume
                    // and ignore them so a chatty client cannot spin us.
                    Ok(buf) => {
                        let n = buf.len();
                        reader.consume(n);
                        continue;
                    }
                    Err(_) => return Ok(()),
                }
            }
            _ = ticker.tick() => {
                let rows = match state.db.list_events_after(run_id, last_id, 200) {
                    Ok(rows) => rows,
                    Err(_) => continue,
                };
                for row in &rows {
                    last_id = last_id.max(row.id);
                    let frame = ResponseEnvelope::stream(id, EventView::from_record(row));
                    if write_frame(writer, &frame).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &Arc<Mutex<W>>,
    frame: &ResponseEnvelope,
) -> io::Result<()> {
    let line = protocol::to_line(frame).map_err(|_| io::Error::other("encode response"))?;
    let mut g = writer.lock().await;
    g.write_all(line.as_bytes()).await?;
    g.flush().await
}

fn internal<E: std::fmt::Display>(_e: E) -> io::Error {
    io::Error::other("control command failed")
}

fn internal_msg(message: String) -> io::Error {
    if message.is_empty() {
        io::Error::other("control command failed")
    } else {
        io::Error::other(message)
    }
}

// ----------------------------------------------------------- line reader

enum LineRead {
    Line(Vec<u8>),
    Eof,
}

enum LineError {
    TooLarge,
    Io,
}

/// Read one `\n`-terminated line, bounded to [`MAX_REQUEST_BYTES`] + 1.
/// A line that never terminates within the bound is [`LineError::TooLarge`].
async fn read_line_bounded<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<LineRead, LineError> {
    let limit = MAX_REQUEST_BYTES;
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    loop {
        let available = match reader.fill_buf().await {
            Ok(chunk) => chunk,
            Err(_) => return Err(LineError::Io),
        };
        if available.is_empty() {
            return Ok(if buf.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line(buf)
            });
        }
        if let Some(pos) = available.iter().position(|b| *b == b'\n') {
            buf.extend_from_slice(&available[..pos]);
            let consumed = pos + 1;
            reader.consume(consumed);
            return Ok(LineRead::Line(buf));
        }
        buf.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
        if buf.len() > limit {
            return Err(LineError::TooLarge);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeRunner;

    #[async_trait]
    impl TurnRunner for FakeRunner {
        fn turn_active(&self) -> bool {
            false
        }
        async fn interrupt_soft(&self) -> Result<(), String> {
            Ok(())
        }
        async fn interrupt_now(&self) -> Result<(), String> {
            Ok(())
        }
    }

    fn test_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("t.db")).expect("open");
        (dir, db)
    }

    #[test]
    fn socket_path_honours_env_override_then_default() {
        let data = PathBuf::from("/tmp/ember-data");
        let default = ControlConfig::from_lookup(&data, |_| None);
        assert_eq!(default.socket_path, data.join("ember.sock"));
        let overridden = ControlConfig::from_lookup(&data, |name| {
            (name == "EMBER_DAEMON_SOCKET").then(|| "/run/ember.sock".to_string())
        });
        assert_eq!(overridden.socket_path, PathBuf::from("/run/ember.sock"));
        // Empty override falls back to the default.
        let blank = ControlConfig::from_lookup(&data, |name| {
            (name == "EMBER_DAEMON_SOCKET").then(String::new)
        });
        assert_eq!(blank.socket_path, data.join("ember.sock"));
    }

    #[tokio::test]
    async fn bind_sets_owner_only_mode_and_drop_unlinks() {
        let (dir, db) = test_db();
        let config = ControlConfig {
            socket_path: dir.path().join("ember.sock"),
        };
        let state = ControlState::new(db, Arc::new(FakeRunner), config.socket_path.clone(), "test");
        let server = ControlServer::bind(&config, state).expect("bind");
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&config.socket_path)
                .expect("stat socket")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode, 0o600, "socket must be owner-only");
        drop(server);
        assert!(
            !config.socket_path.exists(),
            "the owned socket is unlinked on drop"
        );
    }

    #[tokio::test]
    async fn bind_replaces_a_stale_socket_file() {
        let (dir, db) = test_db();
        let config = ControlConfig {
            socket_path: dir.path().join("ember.sock"),
        };
        // A leftover socket from a dead daemon: bind then abandon the
        // listener by leaking it into a path we cannot clean via Drop.
        {
            let listener = StdUnixListener::bind(&config.socket_path).expect("stale bind");
            std::mem::forget(listener);
        }
        assert!(config.socket_path.exists());
        let state = ControlState::new(db, Arc::new(FakeRunner), config.socket_path.clone(), "test");
        let server = ControlServer::bind(&config, state).expect("bind over stale");
        assert_eq!(server.socket_path(), config.socket_path.as_path());
    }
}
