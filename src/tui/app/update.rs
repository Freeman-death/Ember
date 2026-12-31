use std::time::Duration;

use crate::tui::events::{HistoryMessage, UiEvent, UsageExtra};

use super::{Effect, ModelPicker, Overlay, RoundRecord, TranscriptLine};

impl super::App {
    pub fn update_ui(&mut self, event: UiEvent) -> Vec<Effect> {
        match event {
            UiEvent::TextDelta(text) => {
                self.on_text_delta(text);
            }
            UiEvent::ToolCall { name, summary } => {
                self.on_tool_call_event(name, summary);
            }
            UiEvent::ToolResult { name, summary, ok } => {
                self.on_tool_result_event(name, summary, ok);
            }
            UiEvent::ThinkingDelta(text) => self.thinking.push_str(&text),
            UiEvent::Notice(text) => self.push_notice(text),
            UiEvent::SubscriptionNotice { name, text } => {
                self.push_notice(format!("{name} {text}"));
            }
            UiEvent::CompactionApplied => self.push_notice("· history compacted".into()),
            UiEvent::UserChoiceRequired { prompt } => self.push_notice(prompt),
            UiEvent::OAuthRequired { url } => self.push_notice(format!("oauth: {url}")),
            UiEvent::RoundFinished {
                usage,
                ttft,
                stream,
            } => self.on_round_finished(usage, ttft, stream),
            UiEvent::TurnFinished => {
                self.done_at = Some(self.clock.now());
                self.on_turn_finished();
            }
            UiEvent::ProfilesUnavailable => {
                if matches!(self.overlay, Some(Overlay::Profiles { .. })) {
                    self.overlay = None;
                    self.push_notice(
                        "Could not load profiles. Check the database and picker limits.".into(),
                    );
                }
            }
            UiEvent::Profiles { ids, active } => {
                if matches!(self.overlay, Some(Overlay::Profiles { .. })) {
                    if ids.is_empty() {
                        self.overlay = None;
                        self.push_notice(
                            "No profiles available. Check the profile database.".into(),
                        );
                    } else {
                        let selected = ids.iter().position(|id| id == &active).unwrap_or(0);
                        self.overlay = Some(Overlay::Profiles {
                            ids,
                            active,
                            selected,
                        });
                    }
                }
            }
            UiEvent::SessionHistory(messages) => self.replace_history(messages),
            UiEvent::TurnFailed(message) => {
                self.error_at = Some(self.clock.now());
                if self.input.is_empty() {
                    self.input = self.submitted_prompt.take().unwrap_or_default();
                    self.cursor = self.input.len();
                }
                self.on_turn_finished();
                self.transcript.push(TranscriptLine::Failure(message));
            }
            UiEvent::TurnCancelled => {
                self.on_turn_finished();
                self.push_notice("Cancelled".into());
            }
        }
        self.trim_transcript();
        Vec::new()
    }

    fn replace_history(&mut self, messages: Vec<HistoryMessage>) {
        self.transcript.clear();
        self.history.clear();
        self.history_draft.clear();
        self.history_idx = None;
        self.scroll = 0;
        self.menu_dismissed = false;
        self.menu_selected = 0;
        self.thinking.clear();
        self.rounds.clear();
        self.last_tps = None;
        self.last_ttft = None;
        self.ctx_used_tokens = 0;
        for message in messages {
            self.transcript.push(if message.is_user {
                self.history.push(message.text.clone());
                TranscriptLine::User(message.text)
            } else {
                TranscriptLine::Assistant(message.text)
            });
        }
        if let Some(prompt) = &self.submitted_prompt {
            self.history.push(prompt.clone());
            self.transcript.push(TranscriptLine::User(prompt.clone()));
        }
    }

    fn on_text_delta(&mut self, text: String) {
        self.note_first_content();
        match self.transcript.last_mut() {
            Some(TranscriptLine::Assistant(buf)) => buf.push_str(&text),
            _ => self.transcript.push(TranscriptLine::Assistant(text)),
        }
    }

    fn on_tool_call_event(&mut self, name: String, summary: String) {
        self.note_first_content();
        self.transcript.push(TranscriptLine::Tool {
            summary: tool_target(&name, &summary),
            name,
            detail: summary,
            ok: None,
        });
    }

    fn on_tool_result_event(&mut self, name: String, summary: String, ok: bool) {
        // Resolve the oldest still-pending tool line (by name
        // when tracked); otherwise append the result line.
        let pending = self.transcript.iter_mut().rev().find(|l| {
            matches!(l, TranscriptLine::Tool { ok: None, name: n, .. }
                if name.is_empty() || *n == name)
        });
        match pending {
            Some(TranscriptLine::Tool {
                ok: slot,
                summary: s,
                ..
            }) => {
                *slot = Some(ok);
                if s.is_empty() {
                    *s = TranscriptLine::short_summary(&summary);
                }
            }
            _ => self.transcript.push(TranscriptLine::Tool {
                name,
                summary: TranscriptLine::short_summary(&summary),
                detail: summary,
                ok: Some(ok),
            }),
        }
    }

    pub(super) fn push_notice(&mut self, text: String) {
        self.transcript.push(TranscriptLine::Notice(text));
    }

    fn on_round_finished(&mut self, usage: Option<UsageExtra>, ttft: Duration, stream: Duration) {
        // §4 TPS: provider-reported output tokens ÷ stream
        // duration only. Zero tokens or zero stream ⇒ absent.
        // F2: scripted/--fake ⇒ absent regardless of synthetic
        // usage (docs/P4.md §4: "TPS absent in --fake").
        let tps = match usage {
            Some(u) if u.output_tokens > 0 && !stream.is_zero() && !self.suppress_tps => {
                Some(u.output_tokens as f64 / stream.as_secs_f64())
            }
            _ => None,
        };
        if tps.is_some() {
            self.last_tps = tps;
        }
        let effective_ttft = if !ttft.is_zero() {
            ttft
        } else {
            self.last_ttft.unwrap_or(Duration::ZERO)
        };
        if !effective_ttft.is_zero() {
            self.last_ttft = Some(effective_ttft);
        }
        self.awaiting_first = false;
        self.rounds.push(RoundRecord {
            ttft: effective_ttft,
            stream,
            tps,
            usage,
        });
        if let Some(u) = usage {
            self.ctx_used_tokens = u.total_tokens;
        }
    }

    fn on_turn_finished(&mut self) {
        self.busy = false;
        self.cancelling = false;
        self.submitted_prompt = None;
        self.awaiting_first = false;
        // Assistant segment closed: next TextDelta starts fresh.
        if matches!(self.transcript.last(), Some(TranscriptLine::Assistant(_))) {
            // keep as-is; render separates segments by entry
            // boundaries created after non-text lines. A bare
            // marker keeps consecutive turns from merging.
            self.transcript.push(TranscriptLine::Notice(String::new()));
        }
    }

    fn trim_transcript(&mut self) {
        const MAX_LINES: usize = 10_000;
        if self.transcript.len() > MAX_LINES {
            let excess = self.transcript.len() - MAX_LINES;
            self.transcript.drain(..excess);
        }
    }

    pub(super) fn open_help(&mut self) {
        if self.overlay.is_none() {
            self.overlay = Some(Overlay::Help { scroll: 0 });
        }
    }

    pub(super) fn open_model(&mut self) {
        if self.overlay.is_none() {
            let label = self.model_label.clone();
            self.overlay = Some(Overlay::Model(ModelPicker::new(
                self.model_items.clone(),
                Some(label.as_str()),
            )));
        }
    }

    pub(super) fn open_context(&mut self) {
        if self.overlay.is_none() {
            if self.context_snapshot.is_some() {
                self.overlay = Some(Overlay::Context { scroll: 0 });
            } else {
                self.transcript
                    .push(TranscriptLine::Notice("context unavailable".into()));
            }
        }
    }

    pub(super) fn open_usage(&mut self) {
        if self.overlay.is_none() {
            self.overlay = Some(Overlay::Usage { scroll: 0 });
        }
    }

    pub(super) fn open_sessions(&mut self) {
        if self.overlay.is_none() {
            let selected = self.sessions.iter().position(|s| s.is_current).unwrap_or(0);
            self.overlay = Some(Overlay::Sessions { selected });
        }
    }

    pub(super) fn open_memory(&mut self) {
        if self.overlay.is_none() {
            self.overlay = Some(Overlay::Memory {
                selected: 0,
                expanded: false,
            });
        }
    }

    pub(super) fn open_lines(&mut self, title: &str, lines: Vec<String>) {
        if self.overlay.is_none() {
            self.overlay = Some(Overlay::Lines {
                title: title.into(),
                lines,
                scroll: 0,
            });
        }
    }
}

fn tool_target(name: &str, summary: &str) -> String {
    if name == "run_delayed_job" {
        if let Some(label) = serde_json::from_str::<serde_json::Value>(summary)
            .ok()
            .and_then(|args| args.get("label")?.as_str().map(str::to_owned))
        {
            return label;
        }
        return String::new();
    }
    TranscriptLine::short_summary(summary)
}
