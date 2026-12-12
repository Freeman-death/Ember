//! Control-socket client (T01 slice 5, step 5).
//!
//! The thin client `ember status|pause|resume|events` uses. It never
//! opens the database — every read and write goes through the daemon
//! over the control socket (T01 D1), so an operational command cannot
//! race the daemon's writes.
//!
//! Errors are typed and sanitized: the display text never embeds the raw
//! absolute socket path (a client is often run against a data dir it does
//! not own). "No daemon" and "incompatible daemon" are distinct so the
//! operator knows whether to start one or upgrade it.

use crate::daemon::protocol::{
    self, ErrorCode, Request, RequestEnvelope, Response, ResponseEnvelope, MAX_REQUEST_BYTES,
};
use std::fmt;
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

#[derive(Debug)]
pub enum ClientError {
    /// No daemon is listening (missing socket, or a stale one that
    /// refuses the connection).
    NotRunning,
    /// The socket exists but the connection could not be established.
    Connect,
    /// A read/write failed mid-conversation.
    Transport,
    /// The daemon answered an unsupported protocol version.
    Incompatible { daemon: u32, ours: u32 },
    /// The daemon reported a command failure.
    Daemon { code: ErrorCode, message: String },
    /// A response frame could not be understood.
    Protocol,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NotRunning => {
                f.write_str("no daemon is running (start one with `ember daemon`)")
            }
            ClientError::Connect => f.write_str("cannot connect to the daemon control socket"),
            ClientError::Transport => f.write_str("the daemon closed the connection"),
            ClientError::Incompatible { daemon, ours } => write!(
                f,
                "the running daemon speaks protocol {daemon}, this client speaks {ours} — \
                 upgrade one of them"
            ),
            ClientError::Daemon { code: _, message } => write!(f, "{message}"),
            ClientError::Protocol => f.write_str("the daemon sent an unreadable response"),
        }
    }
}

impl std::error::Error for ClientError {}

/// A connected control client.
pub struct ControlClient {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl fmt::Debug for ControlClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ControlClient")
    }
}

impl ControlClient {
    /// Connect to the control socket at `path`.
    ///
    /// A missing file (`NotFound`) or a refused connection
    /// (`ConnectionRefused`, i.e. a stale socket whose daemon died) both
    /// report [`ClientError::NotRunning`] — the operator action is the
    /// same: start a daemon.
    pub async fn connect(path: &Path) -> Result<ControlClient, ClientError> {
        let stream = match UnixStream::connect(path).await {
            Ok(stream) => stream,
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                    return Err(ClientError::NotRunning)
                }
                _ => return Err(ClientError::Connect),
            },
        };
        let (read_half, write_half) = stream.into_split();
        Ok(ControlClient {
            reader: BufReader::new(read_half),
            writer: write_half,
        })
    }

    /// Send one request envelope (one JSON line).
    pub async fn send(&mut self, env: &RequestEnvelope) -> Result<(), ClientError> {
        let line = protocol::to_line(env).map_err(|_| ClientError::Protocol)?;
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|_| ClientError::Transport)?;
        self.writer
            .flush()
            .await
            .map_err(|_| ClientError::Transport)
    }

    /// Read one response frame line (with its trailing newline).
    pub async fn read_frame(&mut self) -> Result<ResponseEnvelope, ClientError> {
        read_frame_from(&mut self.reader).await
    }
}

/// Read one response frame from a buffered reader half.
pub async fn read_frame_from(
    reader: &mut BufReader<OwnedReadHalf>,
) -> Result<ResponseEnvelope, ClientError> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|_| ClientError::Transport)?;
    if n == 0 {
        return Err(ClientError::Transport);
    }
    if line.len() > MAX_REQUEST_BYTES {
        return Err(ClientError::Protocol);
    }
    serde_json::from_str(line.trim_end()).map_err(|_| ClientError::Protocol)
}

/// Send one command and read frames until a terminal one (reply, error,
/// or end), returning every frame received in order. For a non-streaming
/// request this is exactly one frame.
pub async fn run_command(
    path: &Path,
    id: &str,
    cmd: Request,
) -> Result<Vec<ResponseEnvelope>, ClientError> {
    let mut client = ControlClient::connect(path).await?;
    client.send(&RequestEnvelope::new(id, cmd)).await?;
    let mut frames = Vec::new();
    loop {
        let frame = client.read_frame().await?;
        if frame.v != protocol::PROTOCOL_VERSION {
            return Err(ClientError::Incompatible {
                daemon: frame.v,
                ours: protocol::PROTOCOL_VERSION,
            });
        }
        let terminal =
            frame.is_end() || matches!(frame.body, Response::Reply { .. } | Response::Error { .. });
        frames.push(frame);
        if terminal {
            return Ok(frames);
        }
    }
}

/// Turn the (single) terminal frame of a `run_command` result into a
/// reply value, mapping a daemon error to [`ClientError::Daemon`].
pub fn reply_value(frames: &[ResponseEnvelope]) -> Result<serde_json::Value, ClientError> {
    match frames.last().map(|f| &f.body) {
        Some(Response::Reply { result }) => Ok(result.clone()),
        Some(Response::Error { code, message }) => Err(ClientError::Daemon {
            code: *code,
            message: message.clone(),
        }),
        _ => Err(ClientError::Protocol),
    }
}

// ------------------------------------------------------ TUI session client

use crate::daemon::protocol::{ApprovalRequestView, EffectWire, SessionSnapshot};
use crate::tui::{Effect, UiEvent};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

/// Command kind correlated with a post-handshake daemon error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionCommandKind {
    Prompt,
    Interrupt,
    Effect,
    Detach,
    ApprovalDecision,
    Unknown,
}

/// One pushed frame from the daemon session actor.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    Ui(UiEvent),
    Approval(ApprovalRequestView),
    Snapshot(SessionSnapshot),
    Error {
        command: SessionCommandKind,
        code: ErrorCode,
        message: String,
    },
}

/// A connected, attached TUI session client (slice 6). Outbound
/// commands go through [`SessionClient::prompt`] etc.; inbound
/// `UiEvent`s arrive on [`SessionClient::events`] in daemon order.
pub struct SessionClient {
    tx: mpsc::UnboundedSender<RequestEnvelope>,
    pub events: mpsc::UnboundedReceiver<SessionEvent>,
    client_id: String,
    attach_id: String,
    pending: PendingRequests,
}

type PendingRequests = Arc<std::sync::Mutex<HashMap<String, SessionCommandKind>>>;

impl fmt::Debug for SessionClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionClient")
    }
}

fn new_frame_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn command_kind(cmd: &Request) -> SessionCommandKind {
    match cmd {
        Request::SessionPrompt { .. } => SessionCommandKind::Prompt,
        Request::SessionInterrupt { .. } => SessionCommandKind::Interrupt,
        Request::SessionEffect { .. } => SessionCommandKind::Effect,
        Request::SessionDetach { .. } => SessionCommandKind::Detach,
        Request::ApprovalDecide { .. } => SessionCommandKind::ApprovalDecision,
        _ => SessionCommandKind::Unknown,
    }
}

fn lock_pending(
    pending: &PendingRequests,
) -> std::sync::MutexGuard<'_, HashMap<String, SessionCommandKind>> {
    match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn send_tracked(
    tx: &mpsc::UnboundedSender<RequestEnvelope>,
    pending: &PendingRequests,
    cmd: Request,
) -> Result<(), ClientError> {
    let env = RequestEnvelope::new(new_frame_id(), cmd);
    let id = env.id.clone();
    lock_pending(pending).insert(id.clone(), command_kind(&env.cmd));
    if tx.send(env).is_err() {
        lock_pending(pending).remove(&id);
        return Err(ClientError::Transport);
    }
    Ok(())
}

impl SessionClient {
    /// Connect and claim driver ownership for `client_id`. Returns
    /// the attach snapshot; a busy session is
    /// [`ClientError::Daemon`] with [`ErrorCode::SessionBusy`].
    pub async fn connect_attach(
        path: &Path,
        client_id: &str,
    ) -> Result<(SessionClient, SessionSnapshot), ClientError> {
        let conn = ControlClient::connect(path).await?;
        let ControlClient { reader, writer } = conn;
        let attach_id = new_frame_id();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<RequestEnvelope>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let (hs_tx, hs_rx) = oneshot::channel::<Result<SessionSnapshot, ClientError>>();
        let pending: PendingRequests = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let reader_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            let mut writer = writer;
            while let Some(env) = req_rx.recv().await {
                let Ok(line) = protocol::to_line(&env) else {
                    break;
                };
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
        });
        let hs_tx = Some(hs_tx);
        tokio::spawn(async move {
            // The reader correlates the handshake by kind: the first
            // Reply/Error after connect is the attach answer (nothing
            // else is sent before attaching).
            session_reader_loop(reader, hs_tx, ev_tx, reader_pending).await;
        });
        let env = RequestEnvelope::new(
            attach_id.clone(),
            Request::SessionAttach {
                client_id: client_id.to_string(),
            },
        );
        req_tx.send(env).map_err(|_| ClientError::Transport)?;
        let snapshot = hs_rx.await.map_err(|_| ClientError::Transport)??;
        Ok((
            SessionClient {
                tx: req_tx,
                events: ev_rx,
                client_id: client_id.to_string(),
                attach_id: attach_id.clone(),
                pending,
            },
            snapshot,
        ))
    }

    fn send_cmd(&self, cmd: Request) -> Result<(), ClientError> {
        send_tracked(&self.tx, &self.pending, cmd)
    }

    pub fn prompt(&self, prompt: &str) -> Result<(), ClientError> {
        self.send_cmd(Request::SessionPrompt {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
            prompt: prompt.to_string(),
        })
    }

    pub fn interrupt(&self) -> Result<(), ClientError> {
        self.send_cmd(Request::SessionInterrupt {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
        })
    }

    pub fn effect(&self, effect: &Effect) -> Result<(), ClientError> {
        self.send_cmd(Request::SessionEffect {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
            effect: EffectWire::from(effect),
        })
    }

    /// Answer an approval with its request identity + bound hash.
    pub fn decide(&self, request: &ApprovalRequestView, allow: bool) -> Result<(), ClientError> {
        self.send_cmd(Request::ApprovalDecide {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
            request_id: request.request_id.clone(),
            bound_hash: request.bound_hash.clone(),
            allow,
        })
    }

    pub fn detach(&self) -> Result<(), ClientError> {
        self.send_cmd(Request::SessionDetach {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
        })
    }

    /// Cloneable outbound handle (for the approval bridge thread).
    pub fn handle(&self) -> SessionClientHandle {
        SessionClientHandle {
            tx: self.tx.clone(),
            client_id: self.client_id.clone(),
            attach_id: self.attach_id.clone(),
            pending: Arc::clone(&self.pending),
        }
    }
}

/// Cloneable outbound half of a [`SessionClient`].
#[derive(Clone)]
pub struct SessionClientHandle {
    tx: mpsc::UnboundedSender<RequestEnvelope>,
    client_id: String,
    attach_id: String,
    pending: PendingRequests,
}

impl SessionClientHandle {
    fn send_cmd(&self, cmd: Request) -> Result<(), ClientError> {
        send_tracked(&self.tx, &self.pending, cmd)
    }

    pub fn prompt(&self, prompt: &str) -> Result<(), ClientError> {
        self.send_cmd(Request::SessionPrompt {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
            prompt: prompt.to_string(),
        })
    }

    pub fn interrupt(&self) -> Result<(), ClientError> {
        self.send_cmd(Request::SessionInterrupt {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
        })
    }

    pub fn effect(&self, effect: &Effect) -> Result<(), ClientError> {
        self.send_cmd(Request::SessionEffect {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
            effect: EffectWire::from(effect),
        })
    }

    pub fn detach(&self) -> Result<(), ClientError> {
        self.send_cmd(Request::SessionDetach {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
        })
    }

    pub fn decide(&self, request: &ApprovalRequestView, allow: bool) -> Result<(), ClientError> {
        self.send_cmd(Request::ApprovalDecide {
            client_id: self.client_id.clone(),
            attach_id: Some(self.attach_id.clone()),
            request_id: request.request_id.clone(),
            bound_hash: request.bound_hash.clone(),
            allow,
        })
    }
}

async fn session_reader_loop(
    mut reader: BufReader<OwnedReadHalf>,
    mut handshake: Option<oneshot::Sender<Result<SessionSnapshot, ClientError>>>,
    events: mpsc::UnboundedSender<SessionEvent>,
    pending: PendingRequests,
) {
    loop {
        let frame = match read_frame_from(&mut reader).await {
            Ok(f) => f,
            Err(e) => {
                if let Some(hs) = handshake.take() {
                    let _ = hs.send(Err(e));
                }
                return;
            }
        };
        if frame.v != protocol::PROTOCOL_VERSION {
            if let Some(hs) = handshake.take() {
                let _ = hs.send(Err(ClientError::Incompatible {
                    daemon: frame.v,
                    ours: protocol::PROTOCOL_VERSION,
                }));
                return;
            }
            return;
        }
        match frame.body {
            Response::Reply { result } => {
                if let Some(hs) = handshake.take() {
                    let parsed = serde_json::from_value::<SessionSnapshot>(result)
                        .map_err(|_| ClientError::Protocol);
                    let _ = hs.send(parsed);
                } else {
                    lock_pending(&pending).remove(&frame.id);
                }
            }
            Response::Error { code, message } => {
                if let Some(hs) = handshake.take() {
                    let _ = hs.send(Err(ClientError::Daemon { code, message }));
                    return;
                }
                let command = lock_pending(&pending)
                    .remove(&frame.id)
                    .unwrap_or(SessionCommandKind::Unknown);
                if events
                    .send(SessionEvent::Error {
                        command,
                        code,
                        message,
                    })
                    .is_err()
                {
                    return;
                }
            }
            Response::Ui { event } => {
                if events.send(SessionEvent::Ui(event.to_event())).is_err() {
                    return;
                }
            }
            Response::ApprovalRequest { request } => {
                if events.send(SessionEvent::Approval(request)).is_err() {
                    return;
                }
            }
            Response::Snapshot { snapshot } => {
                if events.send(SessionEvent::Snapshot(snapshot)).is_err() {
                    return;
                }
            }
            Response::Stream { .. } | Response::End => {}
        }
    }
}

/// Probe = connect + `session.init` handshake (slice 6 attach
/// policy). `Ok(())` means a compatible session-capable daemon
/// answered. Missing/stale sockets are [`ClientError::NotRunning`]
/// (caller may fall back in-process); a live peer that answers with
/// the wrong version or refuses the session handshake is
/// incompatible and must not be fallen back from silently.
pub async fn probe_session(path: &Path) -> Result<serde_json::Value, ClientError> {
    let mut client = ControlClient::connect(path).await?;
    let env = RequestEnvelope::new(
        new_frame_id(),
        Request::SessionInit {
            client_id: format!("probe-{}", new_frame_id()),
        },
    );
    client.send(&env).await?;
    let frame = tokio::time::timeout(std::time::Duration::from_secs(10), client.read_frame())
        .await
        .map_err(|_| ClientError::Transport)??;
    if frame.v != protocol::PROTOCOL_VERSION {
        return Err(ClientError::Incompatible {
            daemon: frame.v,
            ours: protocol::PROTOCOL_VERSION,
        });
    }
    match frame.body {
        Response::Reply { result } => Ok(result),
        Response::Error { code, message } => {
            if code == ErrorCode::VersionMismatch {
                Err(ClientError::Incompatible {
                    daemon: protocol::PROTOCOL_VERSION,
                    ours: protocol::PROTOCOL_VERSION,
                })
            } else {
                // A live daemon that cannot do the session handshake
                // is incompatible for client mode (no split-brain).
                Err(ClientError::Daemon { code, message })
            }
        }
        _ => Err(ClientError::Protocol),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn missing_socket_reports_not_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let path: PathBuf = dir.path().join("absent.sock");
        let err = rt
            .block_on(ControlClient::connect(&path))
            .expect_err("connect must fail");
        assert!(matches!(err, ClientError::NotRunning), "{err:?}");
        assert!(err.to_string().contains("no daemon is running"));
    }
}
