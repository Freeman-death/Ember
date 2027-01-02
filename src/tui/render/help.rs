use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::{COMMANDS, HELP_COMMANDS, HELP_SHORTCUTS};

use super::palette::Palette;
use super::put_line;
use super::wrap::width_of;

// Leave space for a 14-cell command, 24-cell description and 27-cell shortcut.
const GUIDE_WIDTH: u16 = 74;

fn guide_rows(pal: Palette) -> Vec<Line<'static>> {
    let mut rows = vec![
        Line::styled("  /help", pal.white_bold()),
        Line::raw(""),
        Line::styled(format!("  {:44}shortcuts", "commands"), pal.white_bold()),
        Line::styled(
            format!("  {}    {}", pal.rule().repeat(40), pal.rule().repeat(27)),
            pal.hairline(),
        ),
    ];
    for (i, (cmd, desc, _)) in COMMANDS.iter().enumerate() {
        let mut spans = vec![
            Span::styled(format!("  {cmd:<15}"), pal.white()),
            Span::styled(format!("{desc:<29}"), pal.muted()),
        ];
        if let Some((key, action)) = HELP_SHORTCUTS.get(i).and_then(|s| s.split_once(' ')) {
            spans.push(Span::styled(key, pal.white_bold()));
            spans.push(Span::styled(format!(" {action}"), pal.muted()));
        }
        rows.push(Line::from(spans));
    }
    rows
}

pub(super) fn help_row_count(width: u16) -> usize {
    if width >= 100 {
        3 + HELP_COMMANDS.len().max(HELP_SHORTCUTS.len())
    } else if width >= GUIDE_WIDTH {
        4 + COMMANDS.len()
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
    } else if area.width >= GUIDE_WIDTH {
        content = guide_rows(pal);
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
    let body_h = (area.height.saturating_sub(1)) as usize;
    let foot = if !wide && content.len() <= body_h {
        "  esc close"
    } else {
        scroll_hint(area.width, pal)
    };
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

pub(super) fn scroll_hint(width: u16, pal: Palette) -> &'static str {
    if !pal.unicode {
        return match width {
            37.. => "esc close | Up/Dn or PgUp/PgDn scroll",
            24.. => "esc close | Up/Dn scroll",
            _ => "esc | Up/Dn",
        };
    }
    let full = "esc close · ↑/↓ or PgUp/PgDn scroll";
    if usize::from(width) >= width_of(full) {
        full
    } else if width >= 22 {
        "esc close · ↑/↓ scroll"
    } else {
        "esc · ↑/↓"
    }
}
