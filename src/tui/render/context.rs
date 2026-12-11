use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::{App, ContextSnapshot};

use super::palette::Palette;
use super::prompt::fmt_num;
use super::put_line;
use super::wrap::wrap_plain;

pub(super) fn render_context(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    app: &App,
    snapshot: &ContextSnapshot,
    scroll: u16,
) {
    if area.height == 0 {
        return;
    }
    let wide = area.width >= 100;
    let total = snapshot.total_bytes();
    let mut content: Vec<Line<'static>> = Vec::new();
    content.push(Line::from(Span::styled(
        "/context".to_string(),
        pal.white_bold(),
    )));
    content.push(Line::from(Span::styled(
        "esc to return — transcript and scroll preserved".to_string(),
        pal.muted(),
    )));
    content.push(Line::raw(""));
    // Segmented proportional bar (last segment absorbs drift).
    let bar_w = (area.width as usize).saturating_sub(4);
    let glyphs = ['█', '▓', '▒', '░', '█', '▓'];
    let mut spans = vec![Span::styled("  ".to_string(), pal.white())];
    if total > 0 && bar_w > 0 {
        let mut used = 0usize;
        for (i, seg) in snapshot.segments.iter().enumerate() {
            let w = if i + 1 == snapshot.segments.len() {
                bar_w - used
            } else {
                // Round-half-up per segment (matches S4 goldens); the
                // last segment absorbs any remaining drift.
                ((2 * bar_w * seg.bytes + total) / (2 * total)).min(bar_w - used)
            };
            used += w;
            let glyph = glyphs[i % glyphs.len()];
            let style = if seg.bytes * 2 > total && total > 0 {
                pal.inverted_bar()
            } else {
                pal.seg_grey(i)
            };
            spans.push(Span::styled(glyph.to_string().repeat(w), style));
        }
    }
    content.push(Line::from(spans));
    content.push(Line::raw(""));
    for seg in &snapshot.segments {
        let pct = if total > 0 {
            seg.bytes as f64 * 100.0 / total as f64
        } else {
            0.0
        };
        let row = format!(
            "{:<36}{:>6} B  ≈ {:>5} tok {:>6}",
            seg.label,
            fmt_num(seg.bytes),
            fmt_num(ContextSnapshot::approx_tokens(seg.bytes)),
            format!("{pct:.1}%"),
        );
        content.push(Line::from(Span::styled(row, pal.muted())));
    }
    if snapshot.compacted_away_bytes > 0 {
        let row = format!(
            "{:<36}{:>6} B  ≈ {:>5} tok",
            "Compacted away",
            fmt_num(snapshot.compacted_away_bytes),
            fmt_num(ContextSnapshot::approx_tokens(
                snapshot.compacted_away_bytes
            )),
        );
        content.push(Line::from(Span::styled(row, pal.muted())));
    }
    content.push(Line::raw(""));
    let approx_total = ContextSnapshot::approx_tokens(total);
    let headroom = match app.context_limit {
        Some(limit) if limit > 0 => {
            let pct = approx_total as f64 * 100.0 / limit as f64;
            format!(
                "limit {} tok (provider) · used ≈{} tok est · {:.1}%",
                fmt_num(limit),
                fmt_num(approx_total),
                pct
            )
        }
        _ => "context limit unknown for this model".to_string(),
    };
    // F1 (QA rework): headroom + ≈ footnote must never clip mid-word
    // at 80 cols. At wide widths both fit on one line (golden shape);
    // below that, word-wrap to the overlay width so every word renders
    // and the footnote is always present (§3 labeling is not optional).
    let headroom_line = format!("{:<35}{}", "Headroom", headroom);
    for l in wrap_plain(&headroom_line, area.width as usize) {
        content.push(Line::from(Span::styled(l, pal.muted())));
    }
    let foot_note = " bytes exact · ≈tokens estimated at 4 chars/token; provider-reported usage is exact in /usage";
    for l in wrap_plain(foot_note, area.width as usize) {
        content.push(Line::from(Span::styled(l, pal.muted())));
    }
    let foot = if wide {
        "esc close · alt+c · /usage for exact provider numbers"
    } else {
        "esc close · alt+c"
    };
    let body_h = (area.height.saturating_sub(1)) as usize;
    let start = (scroll as usize).min(content.len());
    for (i, line) in content.into_iter().skip(start).take(body_h).enumerate() {
        put_line(buf, area.x, area.y + i as u16, area.width, line);
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        Line::from(Span::styled(foot.to_string(), pal.muted())),
    );
}
