use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::App;

use super::palette::Palette;
use super::wrap::{width_of, wrap_plain_rows};

/// Input wrapped height (1..=5) for a given inner width.
pub fn input_line_count(app: &App, width: u16) -> usize {
    PromptLayout::new(app, width).height()
}

pub(super) struct PromptLayout {
    pub(super) rows: Vec<String>,
    pub(super) first: usize,
    cursor_row: usize,
    cursor_col: usize,
}

impl PromptLayout {
    pub(super) fn new(app: &App, width: u16) -> Self {
        let inner = (width as usize).saturating_sub(2).max(1);
        let cursor = app.cursor.min(app.input.len());
        // Wrapping only the prefix can leave a partially typed word on
        // the previous row even though the full word wraps to the next.
        let (mut cursor_row, mut start) = (0, 0);
        let rows = wrap_plain_rows(&app.input, inner, |row, offset| {
            if offset <= cursor {
                cursor_row = row;
                start = offset;
            }
        });
        Self {
            rows,
            first: (cursor_row + 1).saturating_sub(Self::MAX_ROWS),
            cursor_row,
            cursor_col: width_of(&app.input[start..cursor]),
        }
    }

    const MAX_ROWS: usize = 5;

    pub(super) fn height(&self) -> usize {
        self.rows.len().min(Self::MAX_ROWS)
    }
}

/// Cursor cell for the host terminal (frame coordinates), if visible.
pub fn cursor_position(app: &App, area: Rect) -> Option<(u16, u16)> {
    if app.overlay.is_some() || app.approval.is_some() || area.width == 0 || area.height < 4 {
        return None;
    }
    let layout = PromptLayout::new(app, area.width);
    let block_top = area.y + area.height.saturating_sub(layout.height() as u16 + 3);
    let y = block_top + 1 + (layout.cursor_row - layout.first) as u16;
    let x = area.x + (2 + layout.cursor_col).min(usize::from(area.width - 1)) as u16;
    Some((x, y))
}

/// Displayed clock-dependent text used to invalidate an otherwise unchanged frame.
pub fn waiting_label(app: &App) -> Option<String> {
    app.waiting_elapsed().map(|d| {
        format!(
            "{} thinking {}",
            crate::ascii::Glyph::thinking_at(d, app.unicode),
            fmt_waiting(d)
        )
    })
}

pub(super) fn fmt_waiting(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 10.0 {
        format!("{}:{:04.1}", (secs / 60.0) as u64, secs % 60.0)
    } else {
        format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60)
    }
}

pub(super) fn fmt_tps(tps: f64) -> String {
    if tps >= 10.0 {
        format!("{tps:.0}")
    } else {
        format!("{tps:.1}")
    }
}

pub(super) fn fmt_dur(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.1}s")
    } else {
        format!("{secs:.0}s")
    }
}

pub(super) fn fmt_num(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub(super) fn bottom_line(
    app: &App,
    pal: Palette,
    waiting: Option<&str>,
    width: u16,
) -> Line<'static> {
    if app.cancelling {
        return Line::from(Span::styled(
            if pal.unicode {
                "Cancelling…"
            } else {
                "Cancelling..."
            },
            pal.white_bold(),
        ));
    }
    if width < 60 {
        return compact_bottom_line(app, pal, waiting, width);
    }
    let mut segments: Vec<Vec<Span<'static>>> = Vec::new();
    if !app.model_label.is_empty() {
        segments.push(vec![Span::styled(
            app.model_label.clone(),
            pal.white_bold(),
        )]);
    }
    if let Some(state) = app.state_segment() {
        segments.push(vec![Span::styled(
            state,
            if app.error_at.is_some() {
                pal.failure()
            } else {
                pal.white()
            },
        )]);
    }
    // §4 waiting TTFT timer (absent once first content arrives).
    if let Some(wait) = waiting {
        segments.push(vec![Span::styled(wait.to_owned(), pal.muted())]);
    }
    // §4 TPS: provider-reported only; absent otherwise (never filler).
    if let Some(tps) = app.last_tps {
        segments.push(vec![Span::styled(
            format!("{} tok/s", fmt_tps(tps)),
            pal.muted(),
        )]);
    }
    if let Some(limit) = app.context_limit {
        segments.push(context_meter(app, pal, limit));
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, seg) in segments.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(pal.chrome(" · "), pal.muted()));
        }
        spans.extend(seg);
    }
    Line::from(spans)
}

fn context_meter(app: &App, pal: Palette, limit: usize) -> Vec<Span<'static>> {
    let used = app.ctx_used_tokens;
    let pct = if limit > 0 {
        used * 100 / limit as u64
    } else {
        0
    };
    let filled = if limit > 0 {
        ((used * 4 + (limit as u64) / 2) / limit as u64).min(4) as usize
    } else {
        0
    };
    let bar: String = (0..4)
        .map(|i| match (pal.unicode, i < filled) {
            (true, true) => "▓",
            (true, false) => "░",
            (false, true) => "#",
            (false, false) => "-",
        })
        .collect::<Vec<_>>()
        .join("");
    let bar_style = if pct > 80 {
        pal.inverted_bar()
    } else {
        pal.white()
    };
    vec![
        Span::styled("ctx ".to_string(), pal.muted()),
        Span::styled(bar, bar_style),
        Span::styled(format!(" {pct}%"), pal.muted()),
    ]
}

fn compact_bottom_line(
    app: &App,
    pal: Palette,
    waiting: Option<&str>,
    width: u16,
) -> Line<'static> {
    let status = if let Some(wait) = waiting {
        wait.to_owned()
    } else if let Some(limit) = app.context_limit {
        format!(
            "ctx {}%",
            app.ctx_used_tokens.saturating_mul(100) / limit as u64
        )
    } else {
        String::new()
    };
    let width = usize::from(width);
    if app.model_label.is_empty() || width <= width_of(&status) + 4 {
        return Line::from(Span::styled(status, pal.muted()));
    }
    let reserved = if status.is_empty() {
        0
    } else {
        width_of(&status) + 3
    };
    let model = super::wrap::wrap_plain(&app.model_label, width - reserved);
    let label = model.first().cloned().unwrap_or_default();
    let mut spans = vec![Span::styled(label, pal.white_bold())];
    if !status.is_empty() {
        spans.push(Span::styled(
            format!("{}{status}", pal.chrome(" · ")),
            pal.muted(),
        ));
    }
    Line::from(spans)
}
