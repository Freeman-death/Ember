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
        "/profile  ↑↓ select · enter switch · n new · e edit · esc cancel"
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

pub(super) fn render_editor(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    form: &crate::tui::app::profile::Editor,
) {
    let title = if form.editing {
        "Edit profile"
    } else {
        "New profile"
    };
    let mut lines = vec![Line::styled(title, pal.white_bold())];
    let labels = ["ID", "Name", "System prompt", "Worker preamble"];
    for (i, label) in labels.iter().enumerate() {
        let text = &form.fields[i];
        let preview = if text.is_empty() {
            match i {
                1 if !form.editing => "(defaults to ID)".into(),
                3 if !form.editing => "(inherits default)".into(),
                _ => String::new(),
            }
        } else {
            text.chars()
                .take(100)
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        };
        let style = if i == form.field {
            pal.reversed()
        } else {
            pal.muted()
        };
        lines.push(Line::styled(format!("{label}: {preview}"), style));
    }
    let value = &form.fields[form.field];
    let mut input = value.clone();
    input.insert(form.cursor, '▏');
    let width = usize::from(area.width.max(1));
    let mut rows = Vec::new();
    let mut cursor_row = 0;
    let mut row = String::new();
    let mut cols = 0;
    for (pos, c) in input.char_indices() {
        let c = if c == '\t' { ' ' } else { c };
        let size = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if c == '\n' || cols + size > width {
            rows.push(std::mem::take(&mut row));
            cols = 0;
        }
        if pos == form.cursor {
            cursor_row = rows.len();
        }
        if !c.is_control() {
            row.push(c);
            cols += size;
        }
    }
    rows.push(row);
    let available = usize::from(area.height.saturating_sub(8));
    let start = (cursor_row + 1).saturating_sub(available);
    lines.push(Line::raw(""));
    lines.extend(rows.into_iter().skip(start).take(available).map(Line::raw));
    let status = if form.pending {
        "Working…"
    } else {
        &form.error
    };
    lines.push(Line::styled(status.to_owned(), pal.white_bold()));
    lines.push(Line::raw(
        "Tab field · Enter newline · Ctrl+U clear · Ctrl+S save · Esc cancel",
    ));
    for (y, line) in (area.y..area.bottom()).zip(lines) {
        put_line(buf, area.x, y, area.width, &line);
    }
}
