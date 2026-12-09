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

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::events::UiEvent;

/// Time source for the state machine (ctrl+c double-press window etc.).
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// Production clock.
#[derive(Debug, Default)]
pub struct RealClock;

impl Clock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Deterministic clock for tests: time only moves when advanced.
#[derive(Debug)]
pub struct FakeClock {
    now: Mutex<Instant>,
}

impl FakeClock {
    pub fn new() -> Self {
        Self {
            now: Mutex::new(Instant::now()),
        }
    }

    pub fn advance(&self, d: Duration) {
        if let Ok(mut g) = self.now.lock() {
            *g += d;
        }
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.now.lock().expect("fake clock poisoned")
    }
}

/// One selectable model row in the `/model` overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelItem {
    pub provider_id: String,
    pub model_id: String,
    /// Extra tag after the id (`128k ctx · $0.14/$0.28 · recent`);
    /// empty renders as nothing.
    pub meta: String,
    pub context_limit: Option<usize>,
}

impl ModelItem {
    pub fn new(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        meta: impl Into<String>,
        context_limit: Option<usize>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            meta: meta.into(),
            context_limit,
        }
    }
}

/// Side effects the host loop performs after [`App::update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Send this prompt as a user turn.
    SendPrompt(String),
    /// Persist the `/model` pick (host writes settings + live
    /// selection; applies from the next round, as before).
    PersistModel {
        provider_id: String,
        model_id: String,
        context_limit: Option<usize>,
    },
    /// Exit the TUI.
    Quit,
}

/// Input to the state machine.
#[derive(Clone, Debug)]
pub enum AppInput {
    Key(KeyEvent),
    Ui(UiEvent),
}

/// One buffered transcript entry. Assistant text accumulates per
/// turn-segment in a single entry so markdown rendering sees whole
/// paragraphs; the render layer wraps/splits it.
#[derive(Clone, Debug)]
pub enum TranscriptLine {
    User(String),
    /// Raw streamed markdown for one assistant segment.
    Assistant(String),
    /// Collapsed one-line tool call. `ok` is `None` while pending.
    Tool {
        name: String,
        summary: String,
        ok: Option<bool>,
    },
    Notice(String),
}

impl TranscriptLine {
    /// Short one-line form of a tool summary: the driver's summary is
    /// truncated JSON debug text; show the first quoted payload
    /// (usually a path / command) when present, else the raw text.
    pub fn short_summary(summary: &str) -> String {
        let s = summary.trim();
        if let Some(start) = s.find('"') {
            if let Some(end_rel) = s[start + 1..].find('"') {
                let inner = &s[start + 1..start + 1 + end_rel];
                if !inner.is_empty() && inner.len() <= 80 {
                    return inner.replace("\\n", " ").replace('\n', " ");
                }
            }
        }
        s.chars().take(80).collect()
    }
}

#[derive(Clone, Debug)]
pub struct ModelPicker {
    pub items: Vec<ModelItem>,
    pub query: String,
    /// Indices into `items` passing the fuzzy filter, in display order.
    pub filtered: Vec<usize>,
    pub selected: usize,
}

impl ModelPicker {
    pub fn new(items: Vec<ModelItem>, selected_id: Option<&str>) -> Self {
        let filtered: Vec<usize> = (0..items.len()).collect();
        let selected = items
            .iter()
            .position(|i| Some(i.model_id.as_str()) == selected_id)
            .unwrap_or(0);
        Self {
            items,
            query: String::new(),
            filtered,
            selected,
        }
    }

    pub fn selected_item(&self) -> Option<&ModelItem> {
        self.filtered
            .get(self.selected)
            .and_then(|&i| self.items.get(i))
    }

    pub fn refilter(&mut self) {
        self.filtered = fuzzy_filter(&self.items, &self.query);
        // Typing changes the candidate set: highlight the first hit
        // (r3 S5 golden: filtered list shows the top match selected).
        self.selected = 0;
    }
}

/// Fuzzy match: case-insensitive subsequence over `model_id` +
/// provider + meta, plus plain substring hits first (stable order).
fn fuzzy_filter(items: &[ModelItem], query: &str) -> Vec<usize> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return (0..items.len()).collect();
    }
    let mut substring = Vec::new();
    let mut subsequence = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let hay = format!("{} {} {}", it.model_id, it.provider_id, it.meta).to_lowercase();
        if hay.contains(&q) {
            substring.push(i);
        } else if is_subsequence(&q, &hay) {
            subsequence.push(i);
        }
    }
    substring.extend(subsequence);
    substring
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut it = haystack.chars();
    for nc in needle.chars() {
        match it.find(|c| *c == nc) {
            Some(_) => {}
            None => return false,
        }
    }
    true
}

/// Full-screen overlays (max depth 1: `App::overlay` is a single slot).
#[derive(Clone, Debug)]
pub enum Overlay {
    Help { scroll: u16 },
    Model(ModelPicker),
}

/// `/help` content (P4 §5 commands table, r3 goldens).
pub const HELP_COMMANDS: &[&str] = &[
    "/model",
    "/context",
    "/usage",
    "/sessions",
    "/memory",
    "/tools",
    "/skills",
    "/status",
    "/stop <id>",
    "/purge <id>",
    "/new",
    "/clear",
    "/help",
    "/quit, /exit",
];

pub const HELP_SHORTCUTS: &[&str] = &[
    "enter send",
    "shift+enter newline",
    "ctrl+c stop/exit",
    "ctrl+g thinking",
    "ctrl+o tool detail",
    "ctrl+l clear view",
    "alt+m/c/u/s/r overlays",
    "esc close",
];

#[derive(Clone, Debug)]
pub struct AppConfig {
    /// Bottom-line model label (already `provider/model`-shaped when
    /// the provider knows one; a bare provider id otherwise).
    pub model_label: String,
    /// Known context limit in tokens (D2: `Some` ⇒ meter from
    /// session start at 0%; `None` ⇒ ctx segment absent).
    pub context_limit: Option<usize>,
}

pub struct App {
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) no_color: bool,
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
}

impl App {
    pub fn new(config: AppConfig, clock: Arc<dyn Clock>, no_color: bool) -> Self {
        Self {
            clock,
            no_color,
            model_label: config.model_label,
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
        }
    }

    pub fn with_real_clock(config: AppConfig, no_color: bool) -> Self {
        Self::new(config, Arc::new(RealClock), no_color)
    }

    /// Supply/refresh the `/model` catalogue (host-side fetch).
    pub fn set_model_items(&mut self, items: Vec<ModelItem>) {
        self.model_items = items;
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

    pub fn update_ui(&mut self, event: UiEvent) -> Vec<Effect> {
        const MAX_LINES: usize = 10_000;
        match event {
            UiEvent::TextDelta(text) => match self.transcript.last_mut() {
                Some(TranscriptLine::Assistant(buf)) => buf.push_str(&text),
                _ => self.transcript.push(TranscriptLine::Assistant(text)),
            },
            UiEvent::ToolCall { name, summary } => {
                self.transcript.push(TranscriptLine::Tool {
                    name,
                    summary: TranscriptLine::short_summary(&summary),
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
            UiEvent::RoundFinished { usage, .. } => {
                if let Some(u) = usage {
                    self.ctx_used_tokens = u.total_tokens;
                }
            }
            UiEvent::TurnFinished => {
                self.busy = false;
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

    fn open_help(&mut self) {
        if self.overlay.is_none() {
            self.overlay = Some(Overlay::Help { scroll: 0 });
        }
    }

    fn open_model(&mut self) {
        if self.overlay.is_none() {
            let label = self.model_label.clone();
            self.overlay = Some(Overlay::Model(ModelPicker::new(
                self.model_items.clone(),
                Some(label.as_str()),
            )));
        }
    }

    pub fn update_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        // Overlay keys first (depth 1; esc always returns).
        if self.overlay.is_some() {
            return self.update_overlay_key(key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        // While a turn streams, keys are inert (interrupt is M3);
        // the host keeps draining UiEvents into the transcript.
        if self.busy {
            return Vec::new();
        }

        if alt {
            match key.code {
                KeyCode::Char('m') | KeyCode::Char('M') => {
                    self.open_model();
                    return Vec::new();
                }
                _ => return Vec::new(),
            }
        }

        match key.code {
            KeyCode::Char('c') if ctrl => {
                let now = self.clock.now();
                let second = self
                    .last_ctrl_c
                    .map(|t| now.duration_since(t) <= Duration::from_secs(1))
                    .unwrap_or(false);
                if second {
                    return vec![Effect::Quit];
                }
                self.last_ctrl_c = Some(now);
                self.input.clear();
                self.cursor = 0;
                Vec::new()
            }
            KeyCode::Char('d') if ctrl && self.input.is_empty() => vec![Effect::Quit],
            KeyCode::Char('l') if ctrl => {
                self.transcript.clear();
                self.scroll = 0;
                Vec::new()
            }
            KeyCode::Char('g') if ctrl => {
                self.show_thinking = !self.show_thinking;
                Vec::new()
            }
            KeyCode::Char('o') if ctrl => {
                self.show_tool_detail = !self.show_tool_detail;
                Vec::new()
            }
            KeyCode::Char('?') if self.input.is_empty() && !ctrl => {
                self.open_help();
                Vec::new()
            }
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.insert_str("\n");
                    return Vec::new();
                }
                self.submit()
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let prev = self.input[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    self.input.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                }
                Vec::new()
            }
            KeyCode::Delete => {
                if self.cursor < self.input.len() {
                    let next = self.input[self.cursor..]
                        .char_indices()
                        .nth(1)
                        .map(|(i, _)| self.cursor + i)
                        .unwrap_or(self.input.len());
                    self.input.replace_range(self.cursor..next, "");
                }
                Vec::new()
            }
            KeyCode::Left => {
                if self.cursor > 0 {
                    self.cursor = self.input[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                }
                Vec::new()
            }
            KeyCode::Right => {
                if self.cursor < self.input.len() {
                    self.cursor += self.input[self.cursor..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(0);
                }
                Vec::new()
            }
            KeyCode::Home => {
                self.cursor = 0;
                Vec::new()
            }
            KeyCode::End => {
                self.cursor = self.input.len();
                Vec::new()
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(10);
                Vec::new()
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(10);
                Vec::new()
            }
            KeyCode::Up => {
                if self.input.is_empty() {
                    self.scroll = self.scroll.saturating_add(1);
                } else {
                    self.history_move(-1);
                }
                Vec::new()
            }
            KeyCode::Down => {
                if self.input.is_empty() {
                    self.scroll = self.scroll.saturating_sub(1);
                } else {
                    self.history_move(1);
                }
                Vec::new()
            }
            KeyCode::Char(c) if !ctrl => {
                self.insert_char(c);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
    fn update_overlay_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.overlay {
            Some(Overlay::Help { scroll }) => match key.code {
                KeyCode::Esc => self.overlay = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                KeyCode::Char('c') if ctrl => self.overlay = None,
                _ => {}
            },
            Some(Overlay::Model(picker)) => match key.code {
                KeyCode::Esc => self.overlay = None,
                KeyCode::Enter => {
                    if let Some(item) = picker.selected_item().cloned() {
                        self.overlay = None;
                        self.model_label = item.model_id.clone();
                        self.context_limit = item.context_limit.filter(|&n| n > 0);
                        return vec![Effect::PersistModel {
                            provider_id: item.provider_id,
                            model_id: item.model_id,
                            context_limit: item.context_limit,
                        }];
                    }
                }
                KeyCode::Up | KeyCode::Char('k')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    picker.selected = picker.selected.saturating_sub(1);
                }
                KeyCode::Up => {
                    picker.selected = picker.selected.saturating_sub(1);
                }
                KeyCode::Down => {
                    if picker.selected + 1 < picker.filtered.len() {
                        picker.selected += 1;
                    }
                }
                KeyCode::Backspace => {
                    picker.query.pop();
                    picker.refilter();
                }
                KeyCode::Char(c) if !ctrl => {
                    picker.query.push(c);
                    picker.refilter();
                }
                _ => {}
            },
            None => {}
        }
        Vec::new()
    }

    fn submit(&mut self) -> Vec<Effect> {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return Vec::new();
        }
        self.history.push(text.clone());
        self.history_idx = None;
        self.input.clear();
        self.cursor = 0;
        self.scroll = 0;
        match text.as_str() {
            "/help" => {
                self.open_help();
                Vec::new()
            }
            "/model" => {
                self.open_model();
                Vec::new()
            }
            "/quit" | "/exit" => vec![Effect::Quit],
            "/clear" => {
                self.transcript.clear();
                Vec::new()
            }
            _ if text.starts_with('/') => {
                self.transcript
                    .push(TranscriptLine::Notice(format!("unknown command '{text}'")));
                Vec::new()
            }
            _ => {
                self.transcript.push(TranscriptLine::User(text.clone()));
                self.busy = true;
                vec![Effect::SendPrompt(text)]
            }
        }
    }

    fn history_move(&mut self, dir: i32) {
        if self.history.is_empty() {
            return;
        }
        let cur = self.history_idx.unwrap_or(self.history.len());
        let next = (cur as i32 + dir).clamp(0, self.history.len() as i32) as usize;
        self.history_idx = if next >= self.history.len() {
            None
        } else {
            Some(next)
        };
        self.input = self
            .history_idx
            .map(|i| self.history[i].clone())
            .unwrap_or_default();
        self.cursor = self.input.len();
    }

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn insert_str(&mut self, s: &str) {
        self.input.insert_str(self.cursor, s);
        self.cursor += s.len();
    }
}

/// `128000 -> "128k"`, `1_000_000 -> "1M"` (picker meta helper).
pub fn format_context_len(n: usize) -> String {
    if n >= 1_000_000 && n.is_multiple_of(1_000_000) {
        format!("{}M", n / 1_000_000)
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}
