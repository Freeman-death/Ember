use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::App;

use super::palette::Palette;
use super::prompt::{fmt_dur, fmt_num, fmt_tps};
use super::put_line;

pub(super) fn render_usage(buf: &mut Buffer, area: Rect, pal: Palette, app: &App, scroll: u16) {
    if area.height == 0 {
        return;
    }
    let mut content: Vec<Line<'static>> = Vec::new();
    content.push(Line::from(Span::styled(
        "/usage".to_string(),
        pal.white_bold(),
    )));
    content.push(Line::raw(""));
    content.push(Line::from(Span::styled(
        "this session (app rounds)".to_string(),
        pal.white_bold(),
    )));
    if app.rounds.is_empty() {
        content.push(Line::from(Span::styled(
            "(no rounds yet)".to_string(),
            pal.muted(),
        )));
    }
    for (i, r) in app.rounds.iter().enumerate() {
        let out_tok = r
            .usage
            .map(|u| fmt_num(u.output_tokens as usize))
            .unwrap_or_else(|| "—".into());
        let inp_tok = r
            .usage
            .map(|u| fmt_num(u.input_tokens as usize))
            .unwrap_or_else(|| "—".into());
        let tps = r
            .tps
            .map(|t| format!("{} tok/s", fmt_tps(t)))
            .unwrap_or_else(|| "—".into());
        content.push(Line::from(Span::styled(
            format!(
                "round {}: ttft {} · stream {} · in {} tok · out {} tok · {}",
                i + 1,
                fmt_dur(r.ttft),
                fmt_dur(r.stream),
                inp_tok,
                out_tok,
                tps
            ),
            pal.muted(),
        )));
    }
    if !app.usage_lines.is_empty() {
        content.push(Line::raw(""));
        for l in &app.usage_lines {
            content.push(Line::from(Span::styled(l.clone(), pal.muted())));
        }
    }
    let body_h = (area.height.saturating_sub(1)) as usize;
    let start = (scroll as usize).min(content.len());
    for (i, line) in content.into_iter().skip(start).take(body_h).enumerate() {
        put_line(buf, area.x, area.y + i as u16, area.width, &line);
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        &Line::from(Span::styled("esc close".to_string(), pal.muted())),
    );
}
