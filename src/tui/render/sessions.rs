use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::App;

use super::palette::Palette;
use super::put_line;

pub(super) fn render_sessions(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    app: &App,
    selected: usize,
) {
    if area.height == 0 {
        return;
    }
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        &Line::from(Span::styled("/sessions".to_string(), pal.white_bold())),
    );
    let body_h = area.height.saturating_sub(3) as usize;
    let start = if app.sessions.len() > body_h && body_h > 0 {
        selected.min(app.sessions.len() - body_h)
    } else {
        0
    };
    for (row, item) in app.sessions.iter().enumerate().skip(start).take(body_h) {
        let short: String = item.id.chars().take(8).collect();
        let cur = if item.is_current { " (current)" } else { "" };
        let text = format!(
            "{short}{cur}  {}  {}  {} msgs",
            item.title, item.updated_label, item.msg_count
        );
        let line = if row == selected {
            Line::from(vec![
                Span::styled("› ".to_string(), pal.reversed()),
                Span::styled(text, pal.reversed()),
            ])
        } else {
            Line::from(Span::styled(format!("  {text}"), pal.muted()))
        };
        put_line(
            buf,
            area.x,
            area.y + 2 + (row - start) as u16,
            area.width,
            &line,
        );
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        &Line::from(Span::styled(
            "enter save for restart · esc close (in-process switch not supported)".to_string(),
            pal.muted(),
        )),
    );
}
