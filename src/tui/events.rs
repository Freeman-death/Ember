//! Presentation events emitted by the agent driver (P4 §2).
//!
//! `drive_turn` used to `print!`/`eprintln!` directly; it now emits
//! [`UiEvent`]s through a [`UiSink`] so the plain terminal, the future
//! ratatui TUI (M2+), and tests all consume the same stream. M1 is a
//! pure extraction: [`crate::tui::plain_sink::PlainSink`] reproduces the
//! pre-P4 stdout/stderr bytes exactly (T7 parity fixtures).
//!
//! Deviations from the §2 sketch, recorded deliberately:
//! - `SubscriptionNotice` and `CompactionApplied` are separate variants
//!   (not folded into `Notice`) because the legacy plain rendering gives
//!   them distinct prefixes (`[event:<name>] …`, `[history compacted]`),
//!   and byte parity (T7) requires keeping that distinction structured
//!   rather than string-matching inside the sink.
//! - `UsageExtra` is defined here as the plain token counts from the
//!   upstream `Usage` reported on round completion. The richer provider
//!   extras (`ProviderUsageExtra`, drained by the counting provider
//!   inside the provider layer) are not visible to the turn driver and
//!   are out of scope for M1; `/usage` (M3) reads persisted rows.
//! - `ToolResult::ok` has no upstream source flag: upstream
//!   `AgentEvent::ToolResult` carries only display segments. The driver
//!   derives it heuristically from the result text (see
//!   `tool_result_ok` in `agent.rs`); it is presentational only in M1
//!   (`PlainSink` ignores it) and M2/M3 must revisit it if a real status
//!   becomes available.

use std::time::Duration;

/// Token usage for one completion round, as reported by the provider
/// (never estimated). Mirrors the upstream `Usage` fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageExtra {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_input_tokens: u64,
}

impl From<infinity_provider_protocol::Usage> for UsageExtra {
    fn from(u: infinity_provider_protocol::Usage) -> Self {
        Self {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            total_tokens: u.total_tokens,
            cached_input_tokens: u.cached_input_tokens,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HistoryMessage {
    pub is_user: bool,
    pub text: String,
}

/// One presentation event from a turn in progress. Summaries follow the
/// driver's existing 400-char truncation; full payloads stay in the
/// store, not the event.
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    /// A chunk of assistant text, exactly as streamed.
    TextDelta(String),
    /// A tool was called. `summary` is the truncated JSON args rendering
    /// the legacy CLI printed after the tool name.
    ToolCall {
        name: String,
        summary: String,
    },
    /// A tool produced a result. `name` is the oldest still-pending tool
    /// call's name (empty when none is tracked); `summary` is the
    /// truncated debug rendering of the display segments; `ok` is the
    /// documented heuristic in `agent.rs::tool_result_ok`.
    ToolResult {
        name: String,
        summary: String,
        ok: bool,
    },
    /// A chunk of model reasoning. Buffered/hidden by UIs by default;
    /// discarded by `PlainSink` (as the legacy CLI discarded it).
    ThinkingDelta(String),
    /// A one-line informational notice (already 400-char truncated by
    /// the producer, matching the legacy `[info]` line body).
    Notice(String),
    /// A subscription event / injected thread report line.
    SubscriptionNotice {
        name: String,
        text: String,
    },
    /// History compaction was applied mid-turn.
    CompactionApplied,
    /// A tool server requested a user choice (the v1 CLI cannot answer).
    UserChoiceRequired {
        prompt: String,
    },
    /// A tool server requires OAuth authorization.
    OAuthRequired {
        url: String,
    },
    /// One completion round finished. `ttft` is round-start →
    /// first text/tool content; `stream` is first content → round end.
    /// Both are `Duration::ZERO` when the round produced no content.
    RoundFinished {
        usage: Option<UsageExtra>,
        ttft: Duration,
        stream: Duration,
    },
    /// The turn ended (final round with no pending tool call). The
    /// legacy CLI rendered this as a single stdout newline.
    TurnFinished,
    ProfileResult(crate::tui::profile_action::ProfileResult),
    ProfilesUnavailable,
    Profiles {
        ids: Vec<String>,
        active: String,
    },
    SessionHistory(Vec<HistoryMessage>),
    TurnFailed(String),
    TurnCancelled,
}

/// Consumer of [`UiEvent`]s. Object-safe by design: the driver holds one
/// `Box<dyn UiSink>` for the session (plain sink by default, TUI sink
/// from M2). Implementations must not panic on any event.
pub trait UiSink: Send {
    fn emit(&mut self, event: UiEvent);
}
