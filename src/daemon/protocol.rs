//! Control-socket wire protocol (T01 slice 5, step 1).
//!
//! One request or response is one JSON object on one line (`\n`
//! terminated, no embedded newlines): plain JSON Lines, so a human can
//! `printf '{"v":1,…}\n' | nc -U <socket>` and read the answer. Every
//! envelope carries:
//!
//! * `v` — the protocol version ([`PROTOCOL_VERSION`]); a client and a
//!   daemon that disagree refuse with [`ErrorCode::VersionMismatch`]
//!   instead of guessing.
//! * `id` — a caller-supplied correlation id, echoed verbatim on every
//!   frame of that request. A streaming request (`events.tail` with
//!   `follow`) emits many frames, all sharing the one `id`, then a
//!   terminal `end` frame; a client therefore multiplexes by `id`.
//!
//! Authentication is the socket file's ownership/permissions (see
//! `control.rs`), not a token in the payload — nothing here carries or
//! checks a secret. A request line longer than [`MAX_REQUEST_BYTES`] is
//! rejected with [`ErrorCode::PayloadTooLarge`] rather than buffered
//! without bound.

use serde::{Deserialize, Serialize};

/// Wire version. Bumped only for an incompatible envelope change.
pub const PROTOCOL_VERSION: u32 = 1;

/// Largest accepted request line, in bytes. Wider than any real
/// command; bounds a client that never sends `\n`.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Concurrent connections a daemon serves before refusing new ones.
pub const MAX_CONNECTIONS: usize = 32;

/// A request line: version + caller id + the command.
///
/// Serialised flat, e.g.
/// `{"v":1,"id":"a1","cmd":"status"}` or
/// `{"v":1,"id":"a2","cmd":"run.pause","run_id":"r1","now":true}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    pub v: u32,
    pub id: String,
    #[serde(flatten)]
    pub cmd: Request,
}

impl RequestEnvelope {
    /// Build a request at the current [`PROTOCOL_VERSION`].
    pub fn new(id: impl Into<String>, cmd: Request) -> Self {
        RequestEnvelope {
            v: PROTOCOL_VERSION,
            id: id.into(),
            cmd,
        }
    }
}

/// The command vocabulary (T01 slice 5). `cmd` values are dotted and
/// stable — they are the public contract `ember status|pause|resume|
/// events` speak.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd")]
pub enum Request {
    /// Daemon health + pause state (read-only).
    #[serde(rename = "status")]
    Status,
    /// Known runs. Empty until T03/#28 lands the `runs` table; the
    /// shape (`{"runs": []}`) is stable now so clients can ship.
    #[serde(rename = "runs.list")]
    RunsList,
    /// Pause one run's queue (D5 filter, not a kill). `now = true` is
    /// the hard strength (`--now`).
    #[serde(rename = "run.pause")]
    RunPause {
        run_id: String,
        #[serde(default)]
        now: bool,
    },
    /// Resume one run's queue.
    #[serde(rename = "run.resume")]
    RunResume { run_id: String },
    /// Pause every run (blocks all claims).
    #[serde(rename = "global.pause")]
    GlobalPause,
    /// Resume every run.
    #[serde(rename = "global.resume")]
    GlobalResume,
    /// Tail events. With `follow` the daemon streams frames for the
    /// same `id` until the client disconnects.
    #[serde(rename = "events.tail")]
    EventsTail {
        #[serde(default)]
        run_id: Option<String>,
        #[serde(default)]
        follow: bool,
    },
    /// Ask the daemon to stop (clean drain).
    #[serde(rename = "shutdown")]
    Shutdown,
}

/// A response frame: version + echoed `id` + a body whose `kind`
/// discriminates reply / error / stream / end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    pub v: u32,
    pub id: String,
    #[serde(flatten)]
    pub body: Response,
}

impl ResponseEnvelope {
    pub fn reply(id: impl Into<String>, result: serde_json::Value) -> Self {
        ResponseEnvelope {
            v: PROTOCOL_VERSION,
            id: id.into(),
            body: Response::Reply { result },
        }
    }

    pub fn error(id: impl Into<String>, code: ErrorCode, message: impl Into<String>) -> Self {
        ResponseEnvelope {
            v: PROTOCOL_VERSION,
            id: id.into(),
            body: Response::Error {
                code,
                message: message.into(),
            },
        }
    }

    pub fn stream(id: impl Into<String>, event: EventView) -> Self {
        ResponseEnvelope {
            v: PROTOCOL_VERSION,
            id: id.into(),
            body: Response::Stream { event },
        }
    }

    pub fn end(id: impl Into<String>) -> Self {
        ResponseEnvelope {
            v: PROTOCOL_VERSION,
            id: id.into(),
            body: Response::End,
        }
    }

    pub fn is_end(&self) -> bool {
        matches!(self.body, Response::End)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    /// A terminal answer to a non-streaming request.
    Reply { result: serde_json::Value },
    /// A terminal failure; `code` is machine-readable, `message` is a
    /// sanitized human string (never a raw path, SQL, or secret).
    Error { code: ErrorCode, message: String },
    /// One streamed frame for a `follow` request (same `id`).
    Stream { event: EventView },
    /// Terminal frame of a stream (same `id`).
    End,
}

/// Machine-readable failure codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The line was not valid UTF-8 or not a well-formed request.
    BadRequest,
    /// The request line exceeded [`MAX_REQUEST_BYTES`].
    PayloadTooLarge,
    /// The `v` field disagrees with [`PROTOCOL_VERSION`].
    VersionMismatch,
    /// The daemon failed to act (store error, engine unavailable…).
    Internal,
    /// The daemon is shutting down and is not accepting commands.
    ShuttingDown,
}

/// Stable JSON view of one `events` row for `events.tail`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventView {
    pub id: i64,
    pub run_id: Option<String>,
    pub kind: String,
    pub status: String,
    pub attempts: i64,
    pub available_at: i64,
    pub created_at: i64,
    pub last_error: Option<String>,
    pub payload_json: String,
}

impl EventView {
    pub fn from_record(ev: &crate::store::EventRecord) -> Self {
        EventView {
            id: ev.id,
            run_id: ev.run_id.clone(),
            kind: ev.kind.clone(),
            status: ev.status.clone(),
            attempts: ev.attempts,
            available_at: ev.available_at,
            created_at: ev.created_at,
            last_error: ev.last_error.clone(),
            payload_json: ev.payload_json.clone(),
        }
    }
}

/// `status` reply body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    pub pid: u32,
    pub daemon_version: String,
    pub protocol_version: u32,
    pub socket: String,
    pub global_paused: bool,
    pub paused_runs: Vec<String>,
    pub turn_active: bool,
    pub events: EventCounts,
}

/// Per-status event tallies (`status.events`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventCounts {
    pub pending: i64,
    pub claimed: i64,
    pub done: i64,
    pub failed: i64,
    pub dead: i64,
}

/// `runs.list` reply body. Empty until T03/#28.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunsListResult {
    pub runs: Vec<serde_json::Value>,
}

impl RunsListResult {
    /// The stable empty result shipped before the `runs` table exists.
    pub fn empty() -> Self {
        RunsListResult { runs: Vec::new() }
    }
}

/// Serialise any frame to one JSON line (with trailing `\n`).
pub fn to_line<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// Parse one request line and check its version. A version other than
/// [`PROTOCOL_VERSION`] is a distinct error so the daemon can answer
/// [`ErrorCode::VersionMismatch`] instead of a generic bad request.
pub fn parse_request(line: &str) -> Result<RequestEnvelope, IncomingError> {
    if line.len() > MAX_REQUEST_BYTES {
        return Err(IncomingError::TooLarge);
    }
    let env: RequestEnvelope = serde_json::from_str(line).map_err(|_| IncomingError::Malformed)?;
    if env.v != PROTOCOL_VERSION {
        return Err(IncomingError::VersionMismatch(env.v));
    }
    Ok(env)
}

/// Why a request line could not be accepted. Everything here is a
/// client-side error; the daemon answers and keeps the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncomingError {
    Malformed,
    TooLarge,
    VersionMismatch(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trips_flat_with_version_and_id() {
        let req = RequestEnvelope::new("a1", Request::Status);
        let line = to_line(&req).expect("serialize");
        assert_eq!(line.trim_end(), r#"{"v":1,"id":"a1","cmd":"status"}"#);
        let back = parse_request(line.trim_end()).expect("parse");
        assert_eq!(back, req);
    }

    #[test]
    fn run_pause_defaults_now_false_and_keeps_run_id() {
        let line = r#"{"v":1,"id":"p1","cmd":"run.pause","run_id":"r1"}"#;
        let back = parse_request(line).expect("parse");
        assert_eq!(
            back.cmd,
            Request::RunPause {
                run_id: "r1".into(),
                now: false
            }
        );
        let line = r#"{"v":1,"id":"p2","cmd":"run.pause","run_id":"r1","now":true}"#;
        let back = parse_request(line).expect("parse");
        assert_eq!(
            back.cmd,
            Request::RunPause {
                run_id: "r1".into(),
                now: true
            }
        );
    }

    #[test]
    fn events_tail_optional_fields_default() {
        let back = parse_request(r#"{"v":1,"id":"e","cmd":"events.tail"}"#).expect("parse");
        assert_eq!(
            back.cmd,
            Request::EventsTail {
                run_id: None,
                follow: false
            }
        );
        let back =
            parse_request(r#"{"v":1,"id":"e","cmd":"events.tail","run_id":"r","follow":true}"#)
                .expect("parse");
        assert_eq!(
            back.cmd,
            Request::EventsTail {
                run_id: Some("r".into()),
                follow: true
            }
        );
    }

    #[test]
    fn malformed_and_oversized_and_mismatched_lines_are_classified() {
        assert_eq!(
            parse_request("not json"),
            Err(IncomingError::Malformed),
            "garbage is a malformed request"
        );
        assert_eq!(
            parse_request(r#"{"v":1,"id":"x","cmd":"nope"}"#),
            Err(IncomingError::Malformed),
            "unknown command is malformed"
        );
        let big = "x".repeat(MAX_REQUEST_BYTES + 1);
        assert_eq!(parse_request(&big), Err(IncomingError::TooLarge));
        assert_eq!(
            parse_request(r#"{"v":99,"id":"x","cmd":"status"}"#),
            Err(IncomingError::VersionMismatch(99))
        );
    }

    #[test]
    fn response_frames_share_the_request_id() {
        let reply = ResponseEnvelope::reply("a1", serde_json::json!({ "ok": true }));
        let line = to_line(&reply).expect("serialize");
        assert!(line.contains(r#""id":"a1""#));
        assert!(line.contains(r#""kind":"reply""#));

        let stream = ResponseEnvelope::stream(
            "a1",
            EventView {
                id: 7,
                run_id: Some("r1".into()),
                kind: "node.completed".into(),
                status: "pending".into(),
                attempts: 0,
                available_at: 1,
                created_at: 1,
                last_error: None,
                payload_json: "{}".into(),
            },
        );
        assert!(to_line(&stream)
            .expect("serialize")
            .contains(r#""id":"a1""#));
        let end = ResponseEnvelope::end("a1");
        assert!(end.is_end());
        assert!(to_line(&end)
            .expect("serialize")
            .contains(r#""kind":"end""#));
    }

    #[test]
    fn error_code_names_are_stable() {
        let err = ResponseEnvelope::error("a1", ErrorCode::VersionMismatch, "bad version");
        let line = to_line(&err).expect("serialize");
        assert!(line.contains(r#""code":"version_mismatch""#), "{line}");
        assert!(line.contains(r#""kind":"error""#), "{line}");
    }

    #[test]
    fn runs_list_is_stably_empty() {
        let result = serde_json::to_value(RunsListResult::empty()).expect("serialize");
        assert_eq!(result, serde_json::json!({ "runs": [] }));
    }
}
