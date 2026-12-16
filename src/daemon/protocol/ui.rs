use super::UsageWire;
use crate::tui::{HistoryMessage, UiEvent, UsageExtra};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Wire form of one [`UiEvent`]. Durations ride as whole milliseconds
/// (the only precision the TUI displays); every other field is exact,
/// so a daemon-streamed turn and an in-process turn produce identical
/// client-side `UiEvent` sequences (modulo those display durations).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum UiEventWire {
    TextDelta {
        text: String,
    },
    ToolCall {
        name: String,
        summary: String,
    },
    ToolResult {
        name: String,
        summary: String,
        ok: bool,
    },
    ThinkingDelta {
        text: String,
    },
    Notice {
        text: String,
    },
    SubscriptionNotice {
        name: String,
        text: String,
    },
    CompactionApplied,
    UserChoiceRequired {
        prompt: String,
    },
    OAuthRequired {
        url: String,
    },
    RoundFinished {
        usage: Option<UsageWire>,
        ttft_ms: u64,
        stream_ms: u64,
    },
    TurnFinished,
    ProfileResult {
        result: crate::tui::profile_action::ProfileResult,
    },
    ProfilesUnavailable,
    Profiles {
        ids: Vec<String>,
        active: String,
    },
    SessionHistory {
        messages: Vec<HistoryMessage>,
    },
    TurnFailed {
        message: String,
    },
    TurnCancelled,
}

impl UiEventWire {
    pub fn from_event(ev: &UiEvent) -> Self {
        match ev {
            UiEvent::TextDelta(t) => UiEventWire::TextDelta { text: t.clone() },
            UiEvent::ToolCall { name, summary } => UiEventWire::ToolCall {
                name: name.clone(),
                summary: summary.clone(),
            },
            UiEvent::ToolResult { name, summary, ok } => UiEventWire::ToolResult {
                name: name.clone(),
                summary: summary.clone(),
                ok: *ok,
            },
            UiEvent::ThinkingDelta(t) => UiEventWire::ThinkingDelta { text: t.clone() },
            UiEvent::Notice(t) => UiEventWire::Notice { text: t.clone() },
            UiEvent::SubscriptionNotice { name, text } => UiEventWire::SubscriptionNotice {
                name: name.clone(),
                text: text.clone(),
            },
            UiEvent::CompactionApplied => UiEventWire::CompactionApplied,
            UiEvent::UserChoiceRequired { prompt } => UiEventWire::UserChoiceRequired {
                prompt: prompt.clone(),
            },
            UiEvent::OAuthRequired { url } => UiEventWire::OAuthRequired { url: url.clone() },
            UiEvent::RoundFinished {
                usage,
                ttft,
                stream,
            } => UiEventWire::RoundFinished {
                usage: usage.map(UsageWire::from),
                ttft_ms: ttft.as_millis() as u64,
                stream_ms: stream.as_millis() as u64,
            },
            UiEvent::TurnFinished => UiEventWire::TurnFinished,
            UiEvent::ProfileResult(result) => Self::ProfileResult {
                result: result.clone(),
            },
            UiEvent::ProfilesUnavailable => Self::ProfilesUnavailable,
            UiEvent::Profiles { ids, active } => Self::Profiles {
                ids: ids.clone(),
                active: active.clone(),
            },
            UiEvent::SessionHistory(messages) => UiEventWire::SessionHistory {
                messages: messages.clone(),
            },
            UiEvent::TurnFailed(message) => UiEventWire::TurnFailed {
                message: message.clone(),
            },
            UiEvent::TurnCancelled => UiEventWire::TurnCancelled,
        }
    }

    pub fn to_event(self) -> UiEvent {
        match self {
            UiEventWire::TextDelta { text } => UiEvent::TextDelta(text),
            UiEventWire::ToolCall { name, summary } => UiEvent::ToolCall { name, summary },
            UiEventWire::ToolResult { name, summary, ok } => {
                UiEvent::ToolResult { name, summary, ok }
            }
            UiEventWire::ThinkingDelta { text } => UiEvent::ThinkingDelta(text),
            UiEventWire::Notice { text } => UiEvent::Notice(text),
            UiEventWire::SubscriptionNotice { name, text } => {
                UiEvent::SubscriptionNotice { name, text }
            }
            UiEventWire::CompactionApplied => UiEvent::CompactionApplied,
            UiEventWire::UserChoiceRequired { prompt } => UiEvent::UserChoiceRequired { prompt },
            UiEventWire::OAuthRequired { url } => UiEvent::OAuthRequired { url },
            UiEventWire::RoundFinished {
                usage,
                ttft_ms,
                stream_ms,
            } => UiEvent::RoundFinished {
                usage: usage.map(UsageExtra::from),
                ttft: Duration::from_millis(ttft_ms),
                stream: Duration::from_millis(stream_ms),
            },
            UiEventWire::TurnFinished => UiEvent::TurnFinished,
            UiEventWire::ProfileResult { result } => UiEvent::ProfileResult(result),
            UiEventWire::ProfilesUnavailable => UiEvent::ProfilesUnavailable,
            UiEventWire::Profiles { ids, active } => UiEvent::Profiles { ids, active },
            UiEventWire::SessionHistory { messages } => UiEvent::SessionHistory(messages),
            UiEventWire::TurnFailed { message } => UiEvent::TurnFailed(message),
            UiEventWire::TurnCancelled => UiEvent::TurnCancelled,
        }
    }
}
