use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use super::palette::Palette;
use super::put_line;

pub(super) fn render_model(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    picker: &crate::tui::app::ModelPicker,
) {
    if area.height == 0 {
        return;
    }
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        Line::from(vec![
            Span::styled("/model".to_string(), pal.white_bold()),
            Span::styled(
                "   type to filter · enter select · esc cancel".to_string(),
                pal.muted(),
            ),
        ]),
    );
    if area.height > 1 {
        put_line(
            buf,
            area.x,
            area.y + 1,
            area.width,
            Line::from(vec![
                Span::styled("› ".to_string(), pal.white()),
                Span::styled(picker.query.clone(), pal.white()),
            ]),
        );
    }
    let body_h = area.height.saturating_sub(3) as usize; // header, filter, foot
    let total = picker.filtered.len();
    let start = if total > body_h && body_h > 0 {
        picker.selected.min(total - body_h)
    } else {
        0
    };
    for (row, &idx) in picker.filtered.iter().enumerate().skip(start).take(body_h) {
        let item = &picker.items[idx];
        let meta_suffix = if item.meta.is_empty() {
            String::new()
        } else {
            format!("   {}", item.meta)
        };
        let line = if row == picker.selected {
            Line::from(vec![
                Span::styled(format!("› {}", item.model_id), pal.reversed()),
                Span::styled(meta_suffix, pal.muted()),
            ])
        } else {
            Line::from(vec![
                Span::styled(format!("  {}", item.model_id), pal.white()),
                Span::styled(meta_suffix, pal.muted()),
            ])
        };
        put_line(
            buf,
            area.x,
            area.y + 2 + (row - start) as u16,
            area.width,
            line,
        );
    }
    let foot = if area.width >= 100 {
        "enter persist · esc cancel (no change)"
    } else {
        "enter persist · esc cancel"
    };
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        Line::from(Span::styled(foot.to_string(), pal.muted())),
    );
}
