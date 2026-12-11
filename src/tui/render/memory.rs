use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::{App, MemoryItem};

use super::palette::Palette;
use super::put_line;
use super::wrap::wrap_plain;

fn memory_row_line(item: &MemoryItem, is_selected: bool, pal: Palette) -> Line<'static> {
    let preview: String = item
        .value
        .chars()
        .take(48)
        .collect::<String>()
        .replace('\n', " ");
    let text = format!("{}  {}  {}", item.key, preview, item.age_label);
    if is_selected {
        Line::from(vec![
            Span::styled("› ".to_string(), pal.reversed()),
            Span::styled(text, pal.reversed()),
        ])
    } else {
        Line::from(Span::styled(format!("  {text}"), pal.muted()))
    }
}

fn memory_expanded_lines(item: &MemoryItem, width: usize, pal: Palette) -> Vec<Line<'static>> {
    wrap_plain(&item.value, width)
        .into_iter()
        .map(|l| Line::from(Span::styled(format!("  {l}"), pal.muted())))
        .collect()
}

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
        &Line::from(Span::styled("/memory".to_string(), pal.white_bold())),
    );
    if app.memory_items.is_empty() && area.height > 2 {
        put_line(
            buf,
            area.x,
            area.y + 2,
            area.width,
            &Line::from(Span::styled("(no memory rows)".to_string(), pal.muted())),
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
        put_line(
            buf,
            area.x,
            area.y + 2 + row as u16,
            area.width,
            &memory_row_line(item, idx == selected, pal),
        );
        row += 1;
        if idx == selected && expanded {
            for line in memory_expanded_lines(item, area.width as usize, pal) {
                if row >= body_h {
                    break;
                }
                put_line(buf, area.x, area.y + 2 + row as u16, area.width, &line);
                row += 1;
            }
        }
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        &Line::from(Span::styled(
            "enter expand · p purge · esc close".to_string(),
            pal.muted(),
        )),
    );
}
