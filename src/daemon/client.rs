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
        let mut line = String::new();
        let n = self
            .reader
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
