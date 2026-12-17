//! Control-socket wire protocol (T01 slice 5, step 1).
//!
//! Each wire frame is one JSON object on one line (`\n`
//! terminated, no embedded newlines): plain JSON Lines, so a human can
//! `printf '{"v":3,…}\n' | nc -U <socket>` and read the answer. Every
//! envelope carries:
//!
//! * `v` — the protocol version ([`PROTOCOL_VERSION`]); a client and a
//!   daemon that disagree refuse with [`ErrorCode::VersionMismatch`]
//!   instead of guessing.
//! * `id` — a caller-supplied correlation id, echoed verbatim on every
//!   frame of that request. A streaming request (`events.tail` with
//!   `follow`) emits many frames, all sharing the one `id`, then a
//!   terminal `end` frame. Large responses use correlated transport chunks.
//!
//! Authentication is the socket file's ownership/permissions (see
//! `control.rs`), not a token in the payload — nothing here carries or
//! checks a secret. A request line longer than [`MAX_REQUEST_BYTES`] is
//! rejected with [`ErrorCode::PayloadTooLarge`] rather than buffered
//! without bound.

use serde::{Deserialize, Serialize};

/// Wire version. Incompatible envelope or streamed event changes require a bump.
pub const PROTOCOL_VERSION: u32 = 3;

/// Largest accepted request line, in bytes. Wider than any real
/// command; bounds a client that never sends `\n`.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Concurrent connections a daemon serves before refusing new ones.
pub const MAX_CONNECTIONS: usize = 32;

/// A request line: version + caller id + the command.
///
/// Serialised flat, e.g.
/// `{"v":3,"id":"a1","cmd":"status"}` or
/// `{"v":3,"id":"a2","cmd":"run.pause","run_id":"r1","now":true}`.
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

fn empty_input() -> serde_json::Value {
    serde_json::json!({})
}

fn auto_mode() -> String {
    "auto".into()
}

/// Stable dotted command vocabulary (T01 slice 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd")]
pub enum Request {
    #[serde(rename = "workflow.defs")]
    WorkflowDefs {
        request: super::workflow_defs::WorkflowDefsRequest,
    },
    /// Daemon health and pause state.
    #[serde(rename = "status")]
    Status,
    #[serde(rename = "run.start")]
    RunStart {
        def_id: String,
        #[serde(default = "empty_input")]
        input: serde_json::Value,
        #[serde(default = "auto_mode")]
        mode: String,
    },
    #[serde(rename = "run.approvals")]
    RunApprovals,
    #[serde(rename = "run.decide")]
    RunDecide { request_id: String, allow: bool },
    #[serde(rename = "run.status")]
    RunStatus { run_id: String },
    #[serde(rename = "run.continue")]
    RunContinue {
        run_id: String,
        node_key: Option<String>,
        branch_id: Option<String>,
    },
    #[serde(rename = "run.rerun")]
    RunRerun {
        run_id: String,
        node_key: String,
        branch_id: Option<String>,
        prompt_override: Option<String>,
        role_version: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model_override: Option<String>,
    },
    #[serde(rename = "run.skip")]
    RunSkip {
        run_id: String,
        node_key: String,
        branch_id: Option<String>,
        port: String,
    },
    #[serde(rename = "run.mode")]
    RunMode { run_id: String, mode: String },
    #[serde(rename = "run.cancel")]
    RunCancel { run_id: String },
    #[serde(rename = "run.graph")]
    RunGraph { run_id: String },
    #[serde(rename = "run.logs")]
    RunLogs { run_id: String, node_key: String },
    #[serde(rename = "workflow.pause")]
    WorkflowPause { run_id: String },
    #[serde(rename = "workflow.resume")]
    WorkflowResume { run_id: String },
    /// Most recent workflow runs.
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
    // --- TUI session driving (T01 slice 6): one turn-driving owner,
    // frames on the attach id; disconnect/re-attach preserves the session.
    /// Handshake/probe only: reports the daemon can drive a session
    /// (and its protocol version) without claiming driver ownership.
    #[serde(rename = "session.init")]
    SessionInit { client_id: String },
    /// Claim turn-driving ownership and stream `UiEvent`s.
    #[serde(rename = "session.attach")]
    SessionAttach { client_id: String },
    /// Release ownership (the session survives). A stale attach id
    /// cannot clear a newer reconnect. A missing id falls back only to
    /// this connection's attach; the reply reports the actual outcome.
    #[serde(rename = "session.detach")]
    SessionDetach {
        client_id: String,
        #[serde(default)]
        attach_id: Option<String>,
    },
    /// Queue/send one user prompt (serialized server-side). The current
    /// attach id is required; an omitted or superseded id is rejected.
    #[serde(rename = "session.prompt")]
    SessionPrompt {
        client_id: String,
        #[serde(default)]
        attach_id: Option<String>,
        prompt: String,
    },
    /// Interrupt the streaming turn (between events, as in-process).
    #[serde(rename = "session.interrupt")]
    SessionInterrupt {
        client_id: String,
        #[serde(default)]
        attach_id: Option<String>,
    },
    /// A non-turn `Effect` (persist model, stop child, …) to apply
    /// against the daemon session while it is idle.
    #[serde(rename = "session.effect")]
    SessionEffect {
        client_id: String,
        #[serde(default)]
        attach_id: Option<String>,
        effect: EffectWire,
    },
    /// Answer a correlated approval request. Carries the request id,
    /// bound hash and current attach id, never a bare boolean alone.
    #[serde(rename = "approval.decide")]
    ApprovalDecide {
        client_id: String,
        #[serde(default)]
        attach_id: Option<String>,
        request_id: String,
        bound_hash: String,
        allow: bool,
    },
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

    pub fn ui(id: impl Into<String>, event: UiEventWire) -> Self {
        ResponseEnvelope {
            v: PROTOCOL_VERSION,
            id: id.into(),
            body: Response::Ui { event },
        }
    }

    pub fn approval_request(id: impl Into<String>, request: ApprovalRequestView) -> Self {
        ResponseEnvelope {
            v: PROTOCOL_VERSION,
            id: id.into(),
            body: Response::ApprovalRequest { request },
        }
    }

    pub fn snapshot(id: impl Into<String>, snapshot: SessionSnapshot) -> Self {
        ResponseEnvelope {
            v: PROTOCOL_VERSION,
            id: id.into(),
            body: Response::Snapshot { snapshot },
        }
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
    /// One streamed `UiEvent` for an attached TUI driver (same `id`
    /// as the `session.attach` request).
    Ui { event: UiEventWire },
    /// A correlated approval request for the attached driver only.
    ApprovalRequest { request: ApprovalRequestView },
    /// Fresh session snapshot (attach reply is a `Reply`; after each
    /// turn the actor pushes one of these so overlays stay current).
    Snapshot { snapshot: SessionSnapshot },
}

/// Machine-readable failure codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The line was not valid UTF-8 or not a well-formed request.
    BadRequest,
    /// A request line or logical response exceeded its byte budget.
    PayloadTooLarge,
    /// The `v` field disagrees with [`PROTOCOL_VERSION`].
    VersionMismatch,
    /// The daemon failed to act (store error, engine unavailable…).
    Internal,
    /// The daemon is shutting down and is not accepting commands.
    ShuttingDown,
    /// A TUI driver already owns the session (slice 6): a second
    /// active turn-driving owner is rejected, never queued silently.
    SessionBusy,
    /// The caller does not own the session (never attached, or its
    /// ownership was released).
    NotAttached,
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

/// `runs.list` reply body. An empty store returns an empty array.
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

// ------------------------------------------------------- TUI session wire

use crate::tui::{Effect, HistoryMessage, UsageExtra};

/// Wire form of [`UsageExtra`] (plain counts, exactly as reported).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWire {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_input_tokens: u64,
}

impl From<UsageExtra> for UsageWire {
    fn from(u: UsageExtra) -> Self {
        UsageWire {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            total_tokens: u.total_tokens,
            cached_input_tokens: u.cached_input_tokens,
        }
    }
}

impl From<UsageWire> for UsageExtra {
    fn from(u: UsageWire) -> Self {
        UsageExtra {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            total_tokens: u.total_tokens,
            cached_input_tokens: u.cached_input_tokens,
        }
    }
}

mod ui;
pub use ui::UiEventWire;

/// Wire form of a TUI [`Effect`] a client asks the daemon to apply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum EffectWire {
    SendPrompt {
        prompt: String,
    },
    PersistModel {
        provider_id: String,
        model_id: String,
        #[serde(default)]
        context_limit: Option<usize>,
    },
    Quit,
    Interrupt,
    ApprovalDecision {
        allow: bool,
    },
    ProfileAction {
        action: crate::tui::profile_action::ProfileAction,
    },
    ListProfiles,
    SwitchProfile {
        id: String,
    },
    ResumeSession {
        id: String,
    },
    NewThread,
    StopChild {
        id: String,
    },
    PurgeThread {
        id: String,
    },
    ActivateSkill {
        name: String,
    },
    PurgeMemory {
        id: i64,
    },
}

impl From<&Effect> for EffectWire {
    fn from(eff: &Effect) -> Self {
        match eff {
            Effect::SendPrompt(p) => EffectWire::SendPrompt { prompt: p.clone() },
            Effect::PersistModel {
                provider_id,
                model_id,
                context_limit,
            } => EffectWire::PersistModel {
                provider_id: provider_id.clone(),
                model_id: model_id.clone(),
                context_limit: *context_limit,
            },
            Effect::Quit => EffectWire::Quit,
            Effect::Interrupt => EffectWire::Interrupt,
            Effect::ApprovalDecision(allow) => EffectWire::ApprovalDecision { allow: *allow },
            Effect::ProfileAction(action) => Self::ProfileAction {
                action: action.clone(),
            },
            Effect::ListProfiles => Self::ListProfiles,
            Effect::SwitchProfile(id) => Self::SwitchProfile { id: id.clone() },
            Effect::ResumeSession(id) => EffectWire::ResumeSession { id: id.clone() },
            Effect::NewThread => EffectWire::NewThread,
            Effect::StopChild(id) => EffectWire::StopChild { id: id.clone() },
            Effect::PurgeThread(id) => EffectWire::PurgeThread { id: id.clone() },
            Effect::ActivateSkill(name) => EffectWire::ActivateSkill { name: name.clone() },
            Effect::PurgeMemory(id) => EffectWire::PurgeMemory { id: *id },
        }
    }
}

impl From<EffectWire> for Effect {
    fn from(w: EffectWire) -> Self {
        match w {
            EffectWire::SendPrompt { prompt } => Effect::SendPrompt(prompt),
            EffectWire::PersistModel {
                provider_id,
                model_id,
                context_limit,
            } => Effect::PersistModel {
                provider_id,
                model_id,
                context_limit,
            },
            EffectWire::Quit => Effect::Quit,
            EffectWire::Interrupt => Effect::Interrupt,
            EffectWire::ApprovalDecision { allow } => Effect::ApprovalDecision(allow),
            EffectWire::ProfileAction { action } => Self::ProfileAction(action),
            EffectWire::ListProfiles => Self::ListProfiles,
            EffectWire::SwitchProfile { id } => Self::SwitchProfile(id),
            EffectWire::ResumeSession { id } => Effect::ResumeSession(id),
            EffectWire::NewThread => Effect::NewThread,
            EffectWire::StopChild { id } => Effect::StopChild(id),
            EffectWire::PurgeThread { id } => Effect::PurgeThread(id),
            EffectWire::ActivateSkill { name } => Effect::ActivateSkill(name),
            EffectWire::PurgeMemory { id } => Effect::PurgeMemory(id),
        }
    }
}

/// One `/model` row in a [`SessionSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelItemView {
    pub provider_id: String,
    pub model_id: String,
    pub meta: String,
    #[serde(default)]
    pub context_limit: Option<usize>,
}

/// One `/sessions` row in a [`SessionSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionItemView {
    pub id: String,
    pub title: String,
    pub updated_label: String,
    pub msg_count: usize,
    pub is_current: bool,
}

/// One `/memory` row in a [`SessionSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryItemView {
    pub id: i64,
    pub key: String,
    pub value: String,
    pub age_label: String,
}

/// Everything the TUI host needs to (re)build its overlays, built by
/// the daemon from the live session (measured data only — the same
/// sources `refresh_tui_snapshots` reads in-process).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub root_thread_id: String,
    pub model_label: String,
    #[serde(default)]
    pub context_limit: Option<usize>,
    pub suppress_tps: bool,
    pub turn_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<HistoryMessage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_notice: Option<String>,
    #[serde(default)]
    pub model_items: Vec<ModelItemView>,
    /// `(label, bytes)` measured `/context` sections.
    #[serde(default)]
    pub context_segments: Vec<(String, usize)>,
    #[serde(default)]
    pub compacted_away_bytes: usize,
    #[serde(default)]
    pub usage_lines: Vec<String>,
    #[serde(default)]
    pub sessions: Vec<SessionItemView>,
    #[serde(default)]
    pub memory_items: Vec<MemoryItemView>,
    #[serde(default)]
    pub tools_lines: Vec<String>,
    #[serde(default)]
    pub skills_lines: Vec<String>,
}

/// A correlated approval request. `request_id` is daemon-minted per
/// prompt; the decision must echo it together with `bound_hash`
/// (the exact-call bound hash over tool+args+thread+call-id).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequestView {
    pub request_id: String,
    pub tool: String,
    pub summary: String,
    pub thread_id: String,
    pub tool_call_id: String,
    pub bound_hash: String,
    pub bound: bool,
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
    // Flattened envelopes cannot use serde deny_unknown_fields. For new
    // workflow operations, never discard a typo in an optional selector.
    if matches!(
        env.cmd,
        Request::RunStart { .. }
            | Request::RunApprovals
            | Request::RunDecide { .. }
            | Request::RunStatus { .. }
            | Request::RunContinue { .. }
            | Request::RunSkip { .. }
            | Request::RunRerun { .. }
            | Request::RunMode { .. }
            | Request::RunCancel { .. }
            | Request::RunGraph { .. }
            | Request::RunLogs { .. }
            | Request::WorkflowPause { .. }
            | Request::WorkflowResume { .. }
    ) {
        let fields: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(line).map_err(|_| IncomingError::Malformed)?;
        let known = serde_json::to_value(&env).map_err(|_| IncomingError::Malformed)?;
        if fields.keys().any(|key| known.get(key).is_none()) {
            return Err(IncomingError::Malformed);
        }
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
        assert_eq!(line.trim_end(), r#"{"v":3,"id":"a1","cmd":"status"}"#);
        let back = parse_request(line.trim_end()).expect("parse");
        assert_eq!(back, req);
    }

    #[test]
    fn run_pause_defaults_now_false_and_keeps_run_id() {
        let line = r#"{"v":3,"id":"p1","cmd":"run.pause","run_id":"r1"}"#;
        let back = parse_request(line).expect("parse");
        assert_eq!(
            back.cmd,
            Request::RunPause {
                run_id: "r1".into(),
                now: false
            }
        );
        let line = r#"{"v":3,"id":"p2","cmd":"run.pause","run_id":"r1","now":true}"#;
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
        let back = parse_request(r#"{"v":3,"id":"e","cmd":"events.tail"}"#).expect("parse");
        assert_eq!(
            back.cmd,
            Request::EventsTail {
                run_id: None,
                follow: false
            }
        );
        let back =
            parse_request(r#"{"v":3,"id":"e","cmd":"events.tail","run_id":"r","follow":true}"#)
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
            parse_request(r#"{"v":3,"id":"x","cmd":"nope"}"#),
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
    fn old_session_client_is_rejected_before_attach() {
        let request = r#"{"v":2,"id":"old","cmd":"session.attach","client_id":"old-tui"}"#;
        assert_eq!(
            parse_request(request),
            Err(IncomingError::VersionMismatch(2))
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
