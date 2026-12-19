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
        let count = format!("{} msgs", item.msg_count);
        let title = if item.title == count { "" } else { &item.title };
        let updated = if item.updated_label == count {
            ""
        } else {
            &item.updated_label
        };
        let details = [title, updated, count.as_str()]
            .into_iter()
            .filter(|field| !field.is_empty())
            .collect::<Vec<_>>()
            .join("  ");
        let text = format!("{short}{cur}  {details}");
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
            "enter open · esc close".to_string(),
            pal.muted(),
        )),
    );
}

pub(super) fn render_profiles(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    ids: &[String],
    active: &str,
    selected: usize,
) {
    if area.height == 0 {
        return;
    }
    let title = if ids.is_empty() {
        "/profile   loading…"
    } else {
        "/profile   ↑↓ select · enter switch · esc cancel"
    };
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        &Line::styled(title, pal.white_bold()),
    );
    let height = area.height.saturating_sub(1) as usize;
    let start = (selected + 1).saturating_sub(height);
    for (row, id) in ids.iter().enumerate().skip(start).take(height) {
        let status = if id == active { " (active)" } else { "" };
        let (prefix, style) = if row == selected {
            ("› ", pal.reversed())
        } else {
            ("  ", pal.white())
        };
        let text = format!("{prefix}{}{status}", id.escape_debug());
        put_line(
            buf,
            area.x,
            area.y + 1 + (row - start) as u16,
            area.width,
            &Line::styled(text, style),
        );
    }
}
