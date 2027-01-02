use std::time::Duration;

use crate::tui::events::UsageExtra;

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

/// One measured `/context` segment (bytes exact; ≈tokens derived).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextSegment {
    pub label: String,
    pub bytes: usize,
}

/// `/context` snapshot supplied by the host from the actual
/// resolve-time sections (agent `context_breakdown`). `None` limit
/// handling lives in `App::context_limit` (the model's); the overlay's
/// unknown-limit state is first-class (P4 §3, D2).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextSnapshot {
    pub segments: Vec<ContextSegment>,
    /// Bytes compacted away (present in store history but folded into
    /// the compaction summary); shown separately when > 0.
    pub compacted_away_bytes: usize,
}

impl ContextSnapshot {
    pub fn total_bytes(&self) -> usize {
        self.segments.iter().map(|s| s.bytes).sum()
    }
    /// ≈tokens estimate at 4 chars/token (labeled `≈` wherever shown).
    pub fn approx_tokens(bytes: usize) -> usize {
        bytes / 4
    }
}

/// One `/sessions` row (host-supplied from the store).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionItem {
    pub id: String,
    pub title: String,
    pub updated_label: String,
    pub msg_count: usize,
    pub is_current: bool,
}

/// One `/memory` row (host-supplied from `recall_memory`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryItem {
    pub id: i64,
    pub key: String,
    pub value: String,
    pub age_label: String,
}

/// One finished round's metrics (App-local, for `/usage`).
#[derive(Clone, Debug)]
pub struct RoundRecord {
    pub ttft: Duration,
    pub stream: Duration,
    /// Provider-reported output tokens ÷ stream duration (§4); `None`
    /// when not honestly computable (zero tokens / zero stream).
    pub tps: Option<f64>,
    pub usage: Option<UsageExtra>,
}

/// Pending approval dialog state (set from `TuiApprover` via the host).
#[derive(Clone, Debug)]
pub struct ApprovalView {
    pub tool: String,
    /// Full args summary exactly as passed to `approve_bound`
    /// (never truncated in the dialog; ask-mode overlong args are
    /// denied before a dialog exists — `approver.rs` rule intact).
    pub summary: String,
    pub thread_id: String,
    pub tool_call_id: String,
    pub bound_hash: String,
}

/// One buffered transcript entry. Assistant text accumulates per
/// turn-segment in a single entry so markdown rendering sees whole
/// paragraphs; the render layer wraps/splits it.
#[derive(Clone, Debug)]
pub enum TranscriptLine {
    User(String),
    /// Raw streamed markdown for one assistant segment.
    Assistant(String),
    /// Collapsed one-line tool call. `detail` is the full (driver-
    /// truncated) summary shown by the `ctrl+o` toggle.
    Tool {
        name: String,
        summary: String,
        detail: String,
        ok: Option<bool>,
    },
    Notice(String),
    Failure(String),
}

impl TranscriptLine {
    /// Short one-line form of a tool summary: the driver's summary is
    /// truncated JSON debug text; show the first quoted payload
    /// (usually a path / command) when present, else the raw text.
    pub fn short_summary(summary: &str) -> String {
        let s = summary.trim();
        // JSON args (`{"path":"Cargo.toml"}`): show the value of the
        // most identifying key, not the first quoted key name.
        for key in ["path", "command", "file", "pattern", "query", "name"] {
            let needle = format!("\"{key}\"");
            if let Some(pos) = s.find(&needle) {
                let rest = s[pos + needle.len()..].trim_start();
                if let Some(rest) = rest.strip_prefix(':') {
                    let rest = rest.trim_start();
                    if let Some(rest) = rest.strip_prefix('"') {
                        if let Some(end) = rest.find('"') {
                            let inner = &rest[..end];
                            if !inner.is_empty() && inner.len() <= 80 {
                                return inner.replace("\\n", " ").replace('\n', " ");
                            }
                        }
                    }
                }
            }
        }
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

pub(super) fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut it = haystack.chars();
    for nc in needle.chars() {
        match it.find(|c| *c == nc) {
            Some(_) => {}
            None => return false,
        }
    }
    true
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
