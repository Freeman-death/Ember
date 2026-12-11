use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::App;

use super::palette::Palette;
use super::wrap::width_of;
use super::wrap::wrap_plain;

/// Input wrapped height (1..=5) for a given inner width.
pub fn input_line_count(app: &App, width: u16) -> usize {
    let inner = (width as usize).saturating_sub(2).max(1);
    wrap_plain(&app.input, inner).len().clamp(1, 5)
}

/// Cursor cell for the host terminal (frame coordinates), if visible.
pub fn cursor_position(app: &App, area: Rect) -> Option<(u16, u16)> {
    if app.overlay.is_some() || area.width == 0 || area.height == 0 {
        return None;
    }
    let input_rows = input_line_count(app, area.width) as u16;
    let block_top = area
        .y
        .saturating_add(area.height.saturating_sub(input_rows + 3));
    // Cursor line/col within the (possibly internally scrolled) input.
    let inner = (area.width as usize).saturating_sub(2).max(1);
    let before = &app.input[..app.cursor.min(app.input.len())];
    let logical_line = before.matches('\n').count();
    let col_in_line = width_of(before.rsplit('\n').next().unwrap_or(""));
    let wrapped_before = wrap_plain(before, inner).len().saturating_sub(1);
    let row_off = logical_line + wrapped_before;
    let total = wrap_plain(&app.input, inner);
    let shown = (input_rows as usize).min(total.len());
    let start_row = if total.len() > shown {
        (row_off + 1).saturating_sub(shown).min(total.len() - shown)
    } else {
        0
    };
    let y = block_top + 1 + (row_off.saturating_sub(start_row) as u16);
    let x = area.x + 2 + (col_in_line % inner) as u16;
    Some((x.min(area.x + area.width.saturating_sub(1)), y))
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

pub(super) fn bottom_line(app: &App, pal: Palette) -> Line<'static> {
    let mut segments: Vec<Vec<Span<'static>>> = Vec::new();
    if !app.model_label.is_empty() {
        segments.push(vec![Span::styled(
            app.model_label.clone(),
            pal.white_bold(),
        )]);
    }
    // Post-turn state glyph segment: Done flicker/glyph, or Error
    // after a failed turn (thinking spinner rides the segment below).
    if let Some(state) = app.state_segment() {
        segments.push(vec![Span::styled(state, pal.white())]);
    }
    // §4 waiting TTFT timer (absent once first content arrives),
    // led by the Thinking spinner glyph next to the active turn.
    if let Some(wait) = app.waiting_elapsed() {
        let glyph = crate::ascii::Glyph::thinking_at(wait, app.unicode);
        segments.push(vec![Span::styled(
            format!("{glyph} thinking {}", fmt_waiting(wait)),
            pal.muted(),
        )]);
    }
    // §4 TPS: provider-reported only; absent otherwise (never filler).
    if let Some(tps) = app.last_tps {
        segments.push(vec![Span::styled(
            format!("{} tok/s", fmt_tps(tps)),
            pal.muted(),
        )]);
    }
    if let Some(limit) = app.context_limit {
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
            .map(|i| if i < filled { "▓" } else { "░" })
            .collect::<Vec<_>>()
            .join("");
        let bar_style = if pct > 80 {
            pal.inverted_bar()
        } else {
            pal.white()
        };
        segments.push(vec![
            Span::styled("ctx ".to_string(), pal.muted()),
            Span::styled(bar, bar_style),
            Span::styled(format!(" {pct}%"), pal.muted()),
        ]);
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, seg) in segments.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ".to_string(), pal.muted()));
        }
        spans.extend(seg);
    }
    Line::from(spans)
}
