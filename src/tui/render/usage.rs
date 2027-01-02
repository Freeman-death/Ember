use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::tui::app::App;

use super::palette::Palette;
use super::prompt::{fmt_dur, fmt_num, fmt_tps};
use super::put_line;

pub(super) fn usage_rows(app: &App, width: u16, pal: Palette) -> Vec<Line<'static>> {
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
            pal.chrome(&format!(
                "round {}: ttft {} · stream {} · in {} tok · out {} tok · {}",
                i + 1,
                fmt_dur(r.ttft),
                fmt_dur(r.stream),
                inp_tok,
                out_tok,
                tps
            )),
            pal.muted(),
        )));
    }
    if !app.usage_lines.is_empty() {
        content.push(Line::raw(""));
        for l in &app.usage_lines {
            let line = calendar_usage_line(l);
            for row in super::wrap::wrap_plain(&line, usize::from(width)) {
                content.push(Line::from(Span::styled(pal.chrome(&row), pal.muted())));
            }
        }
    }
    content
}

pub(super) fn render_usage(buf: &mut Buffer, area: Rect, pal: Palette, app: &App, scroll: u16) {
    if area.height == 0 {
        return;
    }
    let content = usage_rows(app, area.width, pal);
    let body_h = (area.height.saturating_sub(1)) as usize;
    let start = (scroll as usize).min(content.len().saturating_sub(body_h));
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

fn calendar_usage_line(line: &str) -> String {
    let date = line
        .strip_prefix("day ")
        .and_then(|text| text.split_once(':'))
        .and_then(|(day, counts)| Some((utc_day_date(day.parse().ok()?)?, counts)));
    date.map_or_else(
        || line.to_owned(),
        |(day, counts)| format!("{day} UTC:{counts}"),
    )
}

/// Convert Unix days to a civil date in the proleptic Gregorian calendar.
fn utc_day_date(day: i64) -> Option<String> {
    if !(-719_528..=2_932_896).contains(&day) {
        return None;
    }
    let days = day + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = (month_from_march + 2) % 12 + 1;
    let year = year + i64::from(month <= 2);
    Some(format!("{year:04}-{month:02}-{day:02}"))
}
