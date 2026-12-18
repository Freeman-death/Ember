use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::{HELP_COMMANDS, HELP_SHORTCUTS};

use super::palette::Palette;
use super::put_line;
use super::wrap::width_of;

pub(super) fn help_row_count(width: u16) -> usize {
    if width >= 100 {
        3 + HELP_COMMANDS.len().max(HELP_SHORTCUTS.len())
    } else {
        4 + HELP_COMMANDS.len() + HELP_SHORTCUTS.len()
    }
}

pub(super) fn render_help(buf: &mut Buffer, area: Rect, pal: Palette, scroll: u16) {
    let wide = area.width >= 100;
    let mut content: Vec<Line<'static>> = Vec::new();
    content.push(Line::from(Span::styled(
        "/help".to_string(),
        pal.white_bold(),
    )));
    content.push(Line::raw(""));
    if wide {
        let col = 56usize;
        content.push(Line::from(vec![
            Span::styled("commands".to_string(), pal.white_bold()),
            Span::styled(" ".repeat(col - "commands".len()), pal.white()),
            Span::styled("shortcuts".to_string(), pal.white_bold()),
        ]));
        let rows = HELP_COMMANDS.len().max(HELP_SHORTCUTS.len());
        for i in 0..rows {
            let left = HELP_COMMANDS.get(i).copied().unwrap_or("");
            let right = HELP_SHORTCUTS.get(i).copied().unwrap_or("");
            let mut spans = vec![Span::styled(left.to_string(), pal.muted())];
            if !right.is_empty() {
                let pad = col.saturating_sub(width_of(left));
                spans.push(Span::styled(" ".repeat(pad), pal.muted()));
                spans.push(Span::styled(right.to_string(), pal.muted()));
            }
            content.push(Line::from(spans));
        }
    } else {
        content.push(Line::from(Span::styled(
            "commands".to_string(),
            pal.white_bold(),
        )));
        for c in HELP_COMMANDS {
            content.push(Line::from(Span::styled((*c).to_string(), pal.muted())));
        }
        content.push(Line::from(Span::styled(
            "shortcuts".to_string(),
            pal.white_bold(),
        )));
        for s in HELP_SHORTCUTS {
            content.push(Line::from(Span::styled((*s).to_string(), pal.muted())));
        }
    }
    let foot = scroll_hint(area.width);
    let body_h = (area.height.saturating_sub(1)) as usize;
    let start = (scroll as usize).min(content.len().saturating_sub(body_h));
    for (i, line) in content.into_iter().skip(start).take(body_h).enumerate() {
        put_line(buf, area.x, area.y + i as u16, area.width, &line);
    }
    if area.height > 0 {
        put_line(
            buf,
            area.x,
            area.y + area.height - 1,
            area.width,
            &Line::from(Span::styled(foot.to_string(), pal.muted())),
        );
    }
}

pub(super) fn scroll_hint(width: u16) -> &'static str {
    let full = "esc close · ↑/↓ or PgUp/PgDn scroll";
    if usize::from(width) >= width_of(full) {
        full
    } else if width >= 22 {
        "esc close · ↑/↓ scroll"
    } else {
        "esc · ↑/↓"
    }
}
