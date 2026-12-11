use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::App;

use super::palette::Palette;
use super::put_line;
use super::wrap::wrap_plain;

pub(super) fn render_memory(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    app: &App,
    selected: usize,
    expanded: bool,
) {
    if area.height == 0 {
        return;
    }
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        Line::from(Span::styled("/memory".to_string(), pal.white_bold())),
    );
    if app.memory_items.is_empty() && area.height > 2 {
        put_line(
            buf,
            area.x,
            area.y + 2,
            area.width,
            Line::from(Span::styled("(no memory rows)".to_string(), pal.muted())),
        );
    }
    let body_h = area.height.saturating_sub(3) as usize;
    let start = if app.memory_items.len() > body_h && body_h > 0 {
        selected.min(app.memory_items.len() - body_h)
    } else {
        0
    };
    let mut row = 0usize;
    for (idx, item) in app.memory_items.iter().enumerate().skip(start) {
        if row >= body_h {
            break;
        }
        let preview: String = item
            .value
            .chars()
            .take(48)
            .collect::<String>()
            .replace('\n', " ");
        let text = format!("{}  {}  {}", item.key, preview, item.age_label);
        if idx == selected {
            put_line(
                buf,
                area.x,
                area.y + 2 + row as u16,
                area.width,
                Line::from(vec![
                    Span::styled("› ".to_string(), pal.reversed()),
                    Span::styled(text, pal.reversed()),
                ]),
            );
        } else {
            put_line(
                buf,
                area.x,
                area.y + 2 + row as u16,
                area.width,
                Line::from(Span::styled(format!("  {text}"), pal.muted())),
            );
        }
        row += 1;
        if idx == selected && expanded {
            for l in wrap_plain(&item.value, area.width as usize) {
                if row >= body_h {
                    break;
                }
                put_line(
                    buf,
                    area.x,
                    area.y + 2 + row as u16,
                    area.width,
                    Line::from(Span::styled(format!("  {l}"), pal.muted())),
                );
                row += 1;
            }
        }
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        Line::from(Span::styled(
            "enter expand · p purge · esc close".to_string(),
            pal.muted(),
        )),
    );
}
