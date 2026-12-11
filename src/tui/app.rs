//! Pure TUI state machine (P4 M2): no I/O, no printing.
//!
//! `App::update` consumes key / UI events and returns [`Effect`]s for
//! the embedding loop (in `main.rs`) to perform. Time comes through
//! the [`Clock`] trait so tests inject a [`FakeClock`].
//!
//! Binding r3 contract (owner overrides): monochrome only, ASCII
//! EMBER logo only (handled in `render`), bare `› ` prompt (no
//! placeholder), bottom line is model + ctx meter only (no right-side
//! hint), overlays are full-screen takeovers at max depth 1.

use std::sync::Arc;
use std::time::{Duration, Instant};

mod clock;
mod keys;
mod overlay;
mod submit;
mod types;
mod update;

pub use clock::{Clock, FakeClock, RealClock};
pub use overlay::{
    AppInput, Effect, Overlay, COMMANDS, COMMANDS_WITH_ARGS, HELP_COMMANDS, HELP_SHORTCUTS,
};
pub use types::{
    format_context_len, ApprovalView, ContextSegment, ContextSnapshot, MemoryItem, ModelItem,
    ModelPicker, RoundRecord, SessionItem, TranscriptLine,
};

use types::is_subsequence;

#[derive(Clone, Debug)]
pub struct AppConfig {
    /// Bottom-line model label (already `provider/model`-shaped when
    /// the provider knows one; a bare provider id otherwise).
    pub model_label: String,
    /// Known context limit in tokens (D2: `Some` ⇒ meter from
    /// session start at 0%; `None` ⇒ ctx segment absent).
    pub context_limit: Option<usize>,
    /// §4/F2: scripted (`--fake`) provider reports synthetic usage, so
    /// tok/s derived from it is meaningless — suppress TPS entirely
    /// (bottom line and `/usage` rounds) while still recording usage.
    pub suppress_tps: bool,
}

pub struct App {
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) no_color: bool,
    /// Unicode-capable terminal (host-set from locale; glyphs in
    /// `crate::ascii` fall back to ASCII twins when false).
    pub(crate) unicode: bool,
    /// Turn-completion stamp for the Done glyph / task-done flicker.
    pub(crate) done_at: Option<Instant>,
    /// Failed-turn stamp for the Error glyph (sticky until the next
    /// prompt is submitted).
    pub(crate) error_at: Option<Instant>,
    /// Set when the host reports `turn failed: …` during this turn.
    pub(crate) turn_failed: bool,
    pub(crate) model_label: String,
    pub(crate) context_limit: Option<usize>,
    /// Approx used tokens for the ctx meter (0 at session start).
    pub(crate) ctx_used_tokens: u64,
    pub(crate) transcript: Vec<TranscriptLine>,
    /// Buffered thinking text (hidden unless `show_thinking`).
    pub(crate) thinking: String,
    pub(crate) show_thinking: bool,
    pub(crate) show_tool_detail: bool,
    pub(crate) overlay: Option<Overlay>,
    /// Model catalogue for `/model`; supplied by the host (it owns
    /// the live provider). Empty until supplied.
    pub(crate) model_items: Vec<ModelItem>,
    pub(crate) input: String,
    pub(crate) cursor: usize, // byte index into `input`
    pub(crate) history: Vec<String>,
    pub(crate) history_idx: Option<usize>,
    pub(crate) scroll: u16,
    pub(crate) busy: bool,
    last_ctrl_c: Option<Instant>,
    // M3 state -----------------------------------------------------
    pub(crate) context_snapshot: Option<ContextSnapshot>,
    pub(crate) usage_lines: Vec<String>,
    pub(crate) sessions: Vec<SessionItem>,
    pub(crate) memory_items: Vec<MemoryItem>,
    pub(crate) tools_lines: Vec<String>,
    pub(crate) skills_lines: Vec<String>,
    pub(crate) approval: Option<ApprovalView>,
    pub(crate) menu_dismissed: bool,
    pub(crate) menu_selected: usize,
    /// Clock stamp of turn start (§4 TTFT), while `awaiting_first`.
    pub(crate) turn_started_at: Option<Instant>,
    pub(crate) awaiting_first: bool,
    pub(crate) last_ttft: Option<Duration>,
    /// Last round's TPS (provider tokens only); `None` = absent.
    pub(crate) last_tps: Option<f64>,
    pub(crate) suppress_tps: bool,
    pub(crate) rounds: Vec<RoundRecord>,
}

impl App {
    pub fn new(config: AppConfig, clock: Arc<dyn Clock>, no_color: bool) -> Self {
        Self {
            clock,
            no_color,
            unicode: true,
            done_at: None,
            error_at: None,
            turn_failed: false,
            model_label: config.model_label,
            suppress_tps: config.suppress_tps,
            context_limit: config.context_limit.filter(|&n| n > 0),
            ctx_used_tokens: 0,
            transcript: Vec::new(),
            thinking: String::new(),
            show_thinking: false,
            show_tool_detail: false,
            overlay: None,
            model_items: Vec::new(),
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            scroll: 0,
            busy: false,
            last_ctrl_c: None,
            context_snapshot: None,
            usage_lines: Vec::new(),
            sessions: Vec::new(),
            memory_items: Vec::new(),
            tools_lines: Vec::new(),
            skills_lines: Vec::new(),
            approval: None,
            menu_dismissed: false,
            menu_selected: 0,
            turn_started_at: None,
            awaiting_first: false,
            last_ttft: None,
            last_tps: None,
            rounds: Vec::new(),
        }
    }

    pub fn with_real_clock(config: AppConfig, no_color: bool) -> Self {
        Self::new(config, Arc::new(RealClock), no_color)
    }

    /// Supply/refresh the `/model` catalogue (host-side fetch).
    pub fn set_model_items(&mut self, items: Vec<ModelItem>) {
        self.model_items = items;
    }

    pub fn set_context_snapshot(&mut self, snapshot: ContextSnapshot) {
        self.context_snapshot = Some(snapshot);
    }

    pub fn set_usage_lines(&mut self, lines: Vec<String>) {
        self.usage_lines = lines;
    }

    pub fn set_sessions(&mut self, sessions: Vec<SessionItem>) {
        self.sessions = sessions;
    }

    pub fn set_memory_items(&mut self, items: Vec<MemoryItem>) {
        self.memory_items = items;
    }

    pub fn set_tools_lines(&mut self, lines: Vec<String>) {
        self.tools_lines = lines;
    }

    pub fn set_skills_lines(&mut self, lines: Vec<String>) {
        self.skills_lines = lines;
    }

    /// Raise the approval dialog (host feeds this from `TuiApprover`).
    pub fn show_approval(&mut self, view: ApprovalView) {
        self.approval = Some(view);
    }

    pub fn approval_active(&self) -> bool {
        self.approval.is_some()
    }

    pub fn last_tps(&self) -> Option<f64> {
        self.last_tps
    }

    pub fn rounds(&self) -> &[RoundRecord] {
        &self.rounds
    }

    /// Host-set unicode capability (locale detection lives host-side).
    pub fn set_unicode(&mut self, unicode: bool) {
        self.unicode = unicode;
    }

    /// Bottom-line state segment after a turn completes: the
    /// task-done flicker/Done glyph, or the Error glyph after a
    /// failed turn. While a turn is waiting for first content the
    /// Thinking spinner rides the `thinking mm:ss` segment instead
    /// (see render); streaming turns keep their existing bottom
    /// line. `None` before the first turn.
    pub(crate) fn state_segment(&self) -> Option<String> {
        use crate::ascii::{task_done_flicker, Glyph};
        if self.busy {
            return None;
        }
        if self.error_at.is_some() {
            return Some(format!("{} error", Glyph::Error.as_str(self.unicode)));
        }
        let done_at = self.done_at?;
        let elapsed = self.clock.now().saturating_duration_since(done_at);
        match task_done_flicker(elapsed, self.unicode) {
            Some(frame) => Some(frame.trim().to_string()),
            None => Some(format!("{} done", Glyph::Done.as_str(self.unicode))),
        }
    }

    /// Elapsed waiting-for-first-content time (the §4 ticking TTFT
    /// timer), only while busy and before first text/tool content.
    pub fn waiting_elapsed(&self) -> Option<Duration> {
        if self.busy && self.awaiting_first {
            self.turn_started_at
                .map(|t| self.clock.now().saturating_duration_since(t))
        } else {
            None
        }
    }

    /// Fuzzy matches for the slash-command menu over the current
    /// input (first word only). Empty when the menu is inactive.
    pub fn menu_matches(&self) -> Vec<&'static str> {
        if self.menu_dismissed || !self.input.starts_with('/') || self.input.contains(' ') {
            return Vec::new();
        }
        let q = self.input[1..].to_lowercase();
        COMMANDS
            .iter()
            .filter(|(name, desc, _)| {
                q.is_empty()
                    || is_subsequence(&q, &name.to_lowercase())
                    || is_subsequence(&q, &format!("{name} {desc}").to_lowercase())
            })
            .map(|(name, _, _)| *name)
            .collect()
    }

    pub fn menu_active(&self) -> bool {
        !self.menu_matches().is_empty() && self.overlay.is_none() && !self.busy
    }

    fn note_first_content(&mut self) {
        if self.awaiting_first {
            if let Some(start) = self.turn_started_at {
                self.last_ttft = Some(self.clock.now().saturating_duration_since(start));
            }
            self.awaiting_first = false;
        }
    }

    pub fn set_model(&mut self, label: String, context_limit: Option<usize>) {
        self.model_label = label;
        self.context_limit = context_limit.filter(|&n| n > 0);
    }

    pub fn model_label(&self) -> &str {
        &self.model_label
    }

    pub fn input(&self) -> &str {
        &self.input
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    pub fn overlay_is_model(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Model(_)))
    }

    pub fn overlay_is_help(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Help { .. }))
    }

    pub fn transcript_len(&self) -> usize {
        self.transcript.len()
    }

    pub fn update(&mut self, input: AppInput) -> Vec<Effect> {
        match input {
            AppInput::Key(k) => self.update_key(k),
            AppInput::Ui(e) => self.update_ui(e),
        }
    }
}
