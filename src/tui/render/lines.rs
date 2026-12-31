use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use super::palette::Palette;
use super::put_line;

pub(super) fn line_rows(lines: &[String], width: u16) -> Vec<String> {
    lines
        .iter()
        .flat_map(|line| super::wrap_plain(line, usize::from(width)))
        .collect()
}

pub(super) fn render_lines_overlay(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    title: &str,
    lines: &[String],
    scroll: u16,
) {
    if area.height == 0 {
        return;
    }
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        &Line::from(Span::styled(title.to_string(), pal.white_bold())),
    );
    let lines = line_rows(lines, area.width);
    let body_h = (area.height.saturating_sub(3)) as usize;
    let start = (scroll as usize).min(lines.len().saturating_sub(body_h));
    for (i, l) in lines.iter().skip(start).take(body_h).enumerate() {
        put_line(
            buf,
            area.x,
            area.y + 2 + i as u16,
            area.width,
            &Line::from(Span::styled(pal.chrome(l), pal.muted())),
        );
    }
    let footer = if lines.len() > body_h {
        super::help::scroll_hint(area.width, pal)
    } else {
        "esc close"
    };
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        &Line::from(Span::styled(footer, pal.muted())),
    );
}
