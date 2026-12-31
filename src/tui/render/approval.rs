use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};

use crate::tui::app::{App, ApprovalView};

use super::palette::Palette;
use super::put_line;
use super::wrap::{width_of, wrap_plain};

fn approval_target(view: &ApprovalView) -> Option<(&'static str, String)> {
    let (label, key) = match view.tool.as_str() {
        "write" | "edit" => ("path", "path"),
        "shell" => ("command", "command"),
        "run_delayed_job" => ("job", "label"),
        _ => return None,
    };
    let start = view.summary.find('{')?;
    let args: serde_json::Value = serde_json::from_str(&view.summary[start..]).ok()?;
    Some((label, args.get(key)?.as_str()?.to_owned()))
}

/// F3 (QA rework): diff preview lines derived purely from the pending
/// write/edit args (render stays pure — no file IO). The dialog sits
/// over this diff in the transcript area, matching the S3 golden shape
/// (`  path` / `- old` / `+ new` / `  path` for edit; `+ new` for write).
fn approval_diff_lines(view: &crate::tui::app::ApprovalView) -> Vec<String> {
    let json_start = view.summary.find('{').unwrap_or(view.summary.len());
    if json_start >= view.summary.len() {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&view.summary[json_start..]) else {
        return Vec::new();
    };
    let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("");
    let mut out: Vec<String> = Vec::new();
    match view.tool.as_str() {
        "edit" => {
            if !path.is_empty() {
                out.push(format!("  {path}"));
            }
            if let Some(old) = v.get("old_string").and_then(|x| x.as_str()) {
                for l in old.lines() {
                    out.push(format!("- {l}"));
                }
            }
            if let Some(new) = v.get("new_string").and_then(|x| x.as_str()) {
                for l in new.lines() {
                    out.push(format!("+ {l}"));
                }
            }
            if !path.is_empty() {
                out.push(format!("  {path}"));
            }
        }
        "write" => {
            if !path.is_empty() {
                out.push(format!("  {path}"));
            }
            if let Some(content) = v.get("content").and_then(|x| x.as_str()) {
                for l in content.lines() {
                    out.push(format!("+ {l}"));
                }
            }
        }
        _ => {}
    }
    out
}

fn approval_rows(view: &ApprovalView, pal: Palette, inner_w: usize) -> Vec<Line<'static>> {
    let target = approval_target(view);
    let mut rows: Vec<Line<'static>> = Vec::new();
    rows.push(Line::from(Span::styled(
        format!("REQUEST: approve {}?", view.tool),
        pal.request(),
    )));
    let line2 = target.map_or_else(
        || format!("tool: {}", view.tool),
        |(label, value)| format!("tool: {}   {label}: {value}", view.tool),
    );
    if width_of(&line2) <= inner_w {
        rows.push(Line::from(Span::styled(line2, pal.muted())));
    }
    let args_wrapped = wrap_plain(&view.summary, inner_w.saturating_sub(6).max(8));
    for (i, w) in args_wrapped.iter().enumerate() {
        let text = if i == 0 {
            format!("args: {w}")
        } else {
            format!("  {w}")
        };
        rows.push(Line::from(Span::styled(text, pal.white())));
    }
    rows.push(Line::from(Span::styled(
        pal.chrome("full args shown — nothing truncated"),
        pal.muted(),
    )));
    rows.push(Line::from(Span::styled(
        pal.chrome("esc deny — fail-closed"),
        pal.muted(),
    )));
    rows.push(Line::raw(""));
    rows.push(Line::from(Span::styled(
        pal.chrome("y approve · n/esc deny"),
        pal.request(),
    )));
    rows
}

/// F3: diff underlay immediately above the dialog (write/edit only),
/// drawn into the transcript rows the dialog does not cover.
fn draw_approval_diff(buf: &mut Buffer, area: Rect, pal: Palette, view: &ApprovalView, top: u16) {
    let diff_lines = approval_diff_lines(view);
    if diff_lines.is_empty() || top <= area.y {
        return;
    }
    let mut flat: Vec<String> = Vec::new();
    for l in &diff_lines {
        flat.extend(wrap_plain(l, area.width as usize));
    }
    let avail = (top - area.y) as usize;
    let shown = flat.len().min(avail);
    let start = flat.len() - shown;
    let first_y = top - shown as u16;
    for (i, l) in flat.into_iter().skip(start).enumerate() {
        put_line(
            buf,
            area.x,
            first_y + i as u16,
            area.width,
            &Line::from(Span::styled(l, pal.muted())),
        );
    }
}

/// All-`Copy` scalar geometry for [`draw_approval_box`], passed by value.
#[derive(Clone, Copy)]
struct ApprovalBoxLayout {
    outer_w: usize,
    x: u16,
    inner_w: usize,
    top: u16,
    dlg_h: u16,
    transcript_h: u16,
}

fn draw_approval_box(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    rows: Vec<Line<'static>>,
    layout: ApprovalBoxLayout,
) {
    let ApprovalBoxLayout {
        outer_w,
        x,
        inner_w,
        top,
        dlg_h,
        transcript_h,
    } = layout;
    let border = pal.dialog_border();
    let (tl, tr, bl, br, side) = if pal.unicode {
        ("┌", "┐", "└", "┘", "│")
    } else {
        ("+", "+", "+", "+", "|")
    };
    let rule = pal.rule().repeat(outer_w.saturating_sub(2));
    let top_line = format!("{tl}{rule}{tr}");
    put_line(
        buf,
        x,
        top,
        outer_w as u16,
        &Line::from(Span::styled(top_line, border)),
    );
    for (i, row) in rows.into_iter().enumerate() {
        let y = top + 1 + i as u16;
        if y >= area.y + transcript_h {
            break;
        }
        let mut spans = vec![Span::styled(format!("{side} "), border)];
        let content_w: usize = row.spans.iter().map(|s| width_of(&s.content)).sum();
        spans.extend(row.spans);
        let pad = inner_w.saturating_sub(content_w) + 1;
        spans.push(Span::styled(" ".repeat(pad), border));
        spans.push(Span::styled(side, border));
        put_line(buf, x, y, outer_w as u16, &Line::from(spans));
    }
    let bottom_line = format!("{bl}{rule}{br}");
    let by = top + dlg_h - 1;
    if by >= top && by < area.y + transcript_h {
        put_line(
            buf,
            x,
            by,
            outer_w as u16,
            &Line::from(Span::styled(bottom_line, border)),
        );
    }
}

fn compact_rows(view: &ApprovalView, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in approval_diff_lines(view) {
        rows.extend(wrap_plain(&line, width));
    }
    rows.extend(wrap_plain(&format!("args: {}", view.summary), width));
    rows
}

pub(super) fn approval_fits(width: u16, height: u16) -> bool {
    width >= 24 && height >= 4
}

pub(super) fn approval_scroll_limit(view: &ApprovalView, width: u16, height: u16) -> usize {
    if !approval_fits(width, height) {
        return 0;
    }
    compact_rows(view, usize::from(width))
        .len()
        .saturating_sub(usize::from(height - 3))
}

fn render_compact(buf: &mut Buffer, area: Rect, pal: Palette, view: &ApprovalView, scroll: usize) {
    Clear.render(area, buf);
    let rows = compact_rows(view, usize::from(area.width));
    let count = usize::from(area.height - 3);
    let start = scroll.min(rows.len().saturating_sub(count));
    let end = (start + count).min(rows.len());
    let header = format!("REQUEST: approve {}?", view.tool);
    let header = if width_of(&header) > usize::from(area.width) {
        format!("REQUEST: {}?", view.tool)
    } else {
        header
    };
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        &Line::from(Span::styled(header, pal.request())),
    );
    for (row, line) in rows[start..end].iter().enumerate() {
        put_line(
            buf,
            area.x,
            area.y + 1 + row as u16,
            area.width,
            &Line::from(Span::styled(line.clone(), pal.white())),
        );
    }
    let foot = if rows.len() > count {
        pal.chrome(&format!("↑/↓ scroll {end}/{}", rows.len()))
    } else {
        String::new()
    };
    put_line(
        buf,
        area.x,
        area.bottom() - 2,
        area.width,
        &Line::from(Span::styled(foot, pal.muted())),
    );
    put_line(
        buf,
        area.x,
        area.bottom() - 1,
        area.width,
        &Line::from(Span::styled(
            pal.chrome("y approve · n/esc deny"),
            pal.request(),
        )),
    );
}

/// Keep decisions visible and give the arguments and diff their own scroll area when needed.
pub(super) fn render_approval(buf: &mut Buffer, area: Rect, pal: Palette, app: &App) {
    let Some(view) = &app.approval else { return };
    if area.height == 0 {
        return;
    }
    if !approval_fits(area.width, area.height) {
        put_line(
            buf,
            area.x,
            area.y,
            area.width,
            &Line::from(Span::styled("Terminal too small", pal.failure())),
        );
        if area.height > 1 {
            put_line(
                buf,
                area.x,
                area.y + 1,
                area.width,
                &Line::from(Span::styled("Esc deny", pal.request())),
            );
        }
        return;
    }
    let outer_w = usize::from(area.width).saturating_sub(8);
    let inner_w = outer_w.saturating_sub(4);
    let rows = approval_rows(view, pal, inner_w);
    let dlg_h = rows.len() + 2;
    let diff_h: usize = approval_diff_lines(view)
        .iter()
        .map(|line| wrap_plain(line, usize::from(area.width)).len())
        .sum();
    if area.width < 60 || app.approval_scroll > 0 || dlg_h + diff_h > usize::from(area.height) {
        render_compact(buf, area, pal, view, app.approval_scroll);
        return;
    }
    let dlg_h = dlg_h as u16;
    let top = area.y
        + area
            .height
            .saturating_sub(dlg_h.saturating_add(1))
            .max(diff_h as u16);
    draw_approval_diff(buf, area, pal, view, top);
    draw_approval_box(
        buf,
        area,
        pal,
        rows,
        ApprovalBoxLayout {
            outer_w,
            x: area.x + 4,
            inner_w,
            top,
            dlg_h,
            transcript_h: area.height,
        },
    );
}
