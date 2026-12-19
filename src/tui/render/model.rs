use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::{ModelItem, ModelPicker};

use super::palette::Palette;
use super::put_line;

fn model_header_line(pal: Palette, has_matches: bool) -> Line<'static> {
    Line::from(vec![
        Span::styled("/model".to_string(), pal.white_bold()),
        Span::styled(
            if has_matches {
                "   type to filter · enter select · esc cancel"
            } else {
                "   type to filter"
            },
            pal.muted(),
        ),
    ])
}

fn model_query_line(picker: &ModelPicker, pal: Palette) -> Line<'static> {
    Line::from(vec![
        Span::styled("› ".to_string(), pal.white()),
        Span::styled(picker.query.clone(), pal.white()),
    ])
}

fn model_row_line(item: &ModelItem, is_selected: bool, pal: Palette) -> Line<'static> {
    let meta_suffix = if item.meta.is_empty() {
        String::new()
    } else {
        format!("   {}", item.meta)
    };
    if is_selected {
        Line::from(vec![
            Span::styled(format!("› {}", item.model_id), pal.reversed()),
            Span::styled(meta_suffix, pal.muted()),
        ])
    } else {
        Line::from(vec![
            Span::styled(format!("  {}", item.model_id), pal.white()),
            Span::styled(meta_suffix, pal.muted()),
        ])
    }
}

pub(super) fn render_model(buf: &mut Buffer, area: Rect, pal: Palette, picker: &ModelPicker) {
    if area.height == 0 {
        return;
    }
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        &model_header_line(pal, !picker.filtered.is_empty()),
    );
    if area.height > 1 {
        put_line(
            buf,
            area.x,
            area.y + 1,
            area.width,
            &model_query_line(picker, pal),
        );
    }
    let body_h = area.height.saturating_sub(3) as usize; // header, filter, foot
    let total = picker.filtered.len();
    if total == 0 && body_h > 0 {
        put_line(
            buf,
            area.x,
            area.y + 2,
            area.width,
            &Line::from(Span::styled("No matches", pal.muted())),
        );
    }
    let start = if total > body_h && body_h > 0 {
        picker.selected.min(total - body_h)
    } else {
        0
    };
    for (row, &idx) in picker.filtered.iter().enumerate().skip(start).take(body_h) {
        let item = &picker.items[idx];
        let line = model_row_line(item, row == picker.selected, pal);
        put_line(
            buf,
            area.x,
            area.y + 2 + (row - start) as u16,
            area.width,
            &line,
        );
    }
    let foot = if total == 0 {
        "esc cancel"
    } else if area.width >= 100 {
        "enter persist · esc cancel (no change)"
    } else {
        "enter persist · esc cancel"
    };
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        &Line::from(Span::styled(foot.to_string(), pal.muted())),
    );
}
