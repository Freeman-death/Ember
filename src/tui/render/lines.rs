use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use super::palette::Palette;
use super::put_line;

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
    let body_h = (area.height.saturating_sub(3)) as usize;
    let start = (scroll as usize).min(lines.len().saturating_sub(body_h));
    for (i, l) in lines.iter().skip(start).take(body_h).enumerate() {
        put_line(
            buf,
            area.x,
            area.y + 2 + i as u16,
            area.width,
            &Line::from(Span::styled(l.clone(), pal.muted())),
        );
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        &Line::from(Span::styled("esc close".to_string(), pal.muted())),
    );
}
