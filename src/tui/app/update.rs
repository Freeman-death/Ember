use std::time::Duration;

use crate::tui::events::UiEvent;

use super::{Effect, ModelPicker, Overlay, RoundRecord, TranscriptLine};

impl super::App {
    pub fn update_ui(&mut self, event: UiEvent) -> Vec<Effect> {
        const MAX_LINES: usize = 10_000;
        match event {
            UiEvent::TextDelta(text) => {
                self.note_first_content();
                match self.transcript.last_mut() {
                    Some(TranscriptLine::Assistant(buf)) => buf.push_str(&text),
                    _ => self.transcript.push(TranscriptLine::Assistant(text)),
                }
            }
            UiEvent::ToolCall { name, summary } => {
                self.note_first_content();
                self.transcript.push(TranscriptLine::Tool {
                    name,
                    summary: TranscriptLine::short_summary(&summary),
                    detail: summary,
                    ok: None,
                });
            }
            UiEvent::ToolResult { name, summary, ok } => {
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
            UiEvent::ThinkingDelta(text) => self.thinking.push_str(&text),
            UiEvent::Notice(text) => {
                self.transcript.push(TranscriptLine::Notice(text));
            }
            UiEvent::SubscriptionNotice { name, text } => {
                self.transcript
                    .push(TranscriptLine::Notice(format!("{name} {text}")));
            }
            UiEvent::CompactionApplied => {
                self.transcript
                    .push(TranscriptLine::Notice("· history compacted".into()));
            }
            UiEvent::UserChoiceRequired { prompt } => {
                self.transcript.push(TranscriptLine::Notice(prompt));
            }
            UiEvent::OAuthRequired { url } => {
                self.transcript
                    .push(TranscriptLine::Notice(format!("oauth: {url}")));
            }
            UiEvent::RoundFinished {
                usage,
                ttft,
                stream,
            } => {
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
            UiEvent::TurnFinished => {
                self.busy = false;
                self.awaiting_first = false;
                // Assistant segment closed: next TextDelta starts fresh.
                if matches!(self.transcript.last(), Some(TranscriptLine::Assistant(_))) {
                    // keep as-is; render separates segments by entry
                    // boundaries created after non-text lines. A bare
                    // marker keeps consecutive turns from merging.
                    self.transcript.push(TranscriptLine::Notice(String::new()));
                }
            }
        }
        if self.transcript.len() > MAX_LINES {
            let excess = self.transcript.len() - MAX_LINES;
            self.transcript.drain(..excess);
        }
        Vec::new()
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
