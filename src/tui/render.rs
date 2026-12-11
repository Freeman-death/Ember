//! Pure rendering: `(&App, Rect) -> Buffer` (P4 §2).
//!
//! Frame contract (r3, owner overrides binding): ASCII EMBER logo
//! only at top-left in the empty state (nothing under it), bare
//! `› ` prompt bracketed by two full-width hairlines, exactly one
//! bottom line (model + ctx meter, left cluster only), full-screen
//! overlays (depth 1) with prompt/bottom hidden, monochrome only —
//! `NO_COLOR` ⇒ every cell carries the default style.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use super::app::{App, Overlay};

mod approval;
mod context;
mod help;
mod lines;
mod markdown;
mod memory;
mod model;
mod palette;
mod prompt;
mod sessions;
mod transcript;
mod usage;
mod wrap;

pub use prompt::{cursor_position, input_line_count};
pub use wrap::wrap_plain;

use approval::render_approval;
use context::render_context;
use help::render_help;
use lines::render_lines_overlay;
use memory::render_memory;
use model::render_model;
use palette::Palette;
use prompt::bottom_line;
use sessions::render_sessions;
use transcript::transcript_display_lines;
use usage::render_usage;

/// r3 golden wordmark (exact rows, top-left col 0, nothing under it).
pub const LOGO_ROWS: [&str; 6] = [
    " ______  __  __  ____   _____  ____",
    "|  ____||  \\/  |/ __ \\ |  __ \\|  _ \\",
    "| |__   | \\  / | |  | || |__) | |_) |",
    "|  __|  | |\\/| | |  | ||  _  /|  _ <",
    "| |____ | |  | | |__| || | \\ \\| |_) |",
    "|______||_|  |_|\\____/ |_|  \\_\\____/",
];

fn put_line(buf: &mut Buffer, x: u16, y: u16, width: u16, line: Line<'static>) {
    if width == 0 {
        return;
    }
    buf.set_line(x, y, &line, width);
}

/// Render the whole frame. Pure: same `(&App, Rect)` ⇒ same buffer.
pub fn render(app: &App, area: Rect) -> Buffer {
    let mut buf = Buffer::empty(area);
    if area.width == 0 || area.height == 0 {
        return buf;
    }
    let pal = Palette {
        no_color: app.no_color,
    };

    if let Some(overlay) = &app.overlay {
        match overlay {
            Overlay::Help { scroll } => render_help(&mut buf, area, pal, *scroll),
            Overlay::Model(picker) => render_model(&mut buf, area, pal, picker),
            Overlay::Context { scroll } => {
                if let Some(snap) = &app.context_snapshot {
                    render_context(&mut buf, area, pal, app, snap, *scroll);
                }
            }
            Overlay::Usage { scroll } => render_usage(&mut buf, area, pal, app, *scroll),
            Overlay::Sessions { selected } => render_sessions(&mut buf, area, pal, app, *selected),
            Overlay::Memory { selected, expanded } => {
                render_memory(&mut buf, area, pal, app, *selected, *expanded);
            }
            Overlay::Lines {
                title,
                lines,
                scroll,
            } => render_lines_overlay(&mut buf, area, pal, title, lines, *scroll),
        }
        return buf;
    }

    let input_rows = input_line_count(app, area.width) as u16;
    // Prompt block is always the last input_rows+3 rows; hairlines
    // never move (more input ⇒ transcript shrinks, block grows up).
    let block_h = input_rows + 3;
    // Slash-command menu (§5): rows directly above the prompt block,
    // shrinking the transcript area (transcript itself preserved).
    let menu_rows: Vec<&str> = if app.menu_active() {
        app.menu_matches()
    } else {
        Vec::new()
    };
    let menu_h = (menu_rows.len().min(8)) as u16;
    let transcript_h = area.height.saturating_sub(block_h + menu_h);
    let block_top = area.y + transcript_h + menu_h;

    let display = transcript_display_lines(app, pal, area.width as usize);
    let visible_nonblank = display
        .iter()
        .any(|l| !l.spans.iter().all(|s| s.content.trim().is_empty()));
    if !visible_nonblank {
        // Empty state: ASCII logo only, top-left, nothing under it.
        for (i, row) in LOGO_ROWS.iter().enumerate() {
            if (i as u16) < transcript_h {
                put_line(
                    &mut buf,
                    area.x,
                    area.y + i as u16,
                    area.width,
                    Line::from(Span::styled((*row).to_string(), pal.white_bold())),
                );
            }
        }
    } else {
        let avail = transcript_h as usize;
        let scroll = (app.scroll as usize).min(display.len().saturating_sub(1));
        let end = display.len().saturating_sub(scroll);
        let start = end.saturating_sub(avail);
        for (i, line) in display.into_iter().skip(start).take(avail).enumerate() {
            put_line(&mut buf, area.x, area.y + i as u16, area.width, line);
        }
    }

    // Command menu rows (above the prompt block).
    if menu_h > 0 {
        let shown = menu_rows.iter().take(menu_h as usize).collect::<Vec<_>>();
        for (i, cmd) in shown.iter().enumerate() {
            let y = area.y + transcript_h + i as u16;
            let cmd_name: &str = cmd;
            let (desc, shortcut) = super::app::COMMANDS
                .iter()
                .find(|(n, _, _)| *n == cmd_name)
                .map(|(_, d, s)| (*d, *s))
                .unwrap_or(("", ""));
            let tail = if shortcut.is_empty() {
                format!("  {desc}")
            } else {
                format!("  {desc}   {shortcut}")
            };
            let line = if i == app.menu_selected {
                Line::from(vec![
                    Span::styled(format!("› {cmd}"), pal.reversed()),
                    Span::styled(tail, pal.muted()),
                ])
            } else {
                Line::from(vec![
                    Span::styled(format!("  {cmd}"), pal.white()),
                    Span::styled(tail, pal.muted()),
                ])
            };
            put_line(&mut buf, area.x, y, area.width, line);
        }
    }

    // Approval dialog (modal over the transcript, under the prompt).
    if app.approval.is_some() {
        render_approval(&mut buf, area, pal, app, transcript_h);
    }

    // Prompt block: hairline, input lines, hairline, bottom line.
    let hair = "─".repeat(area.width as usize);
    put_line(
        &mut buf,
        area.x,
        block_top,
        area.width,
        Line::from(Span::styled(hair.clone(), pal.hairline())),
    );
    let inner = (area.width as usize).saturating_sub(2).max(1);
    let wrapped = wrap_plain(&app.input, inner);
    let shown_rows = (input_rows as usize).min(wrapped.len());
    // Internal scroll: keep the cursor line visible.
    let before = &app.input[..app.cursor.min(app.input.len())];
    let cursor_row =
        wrap_plain(before, inner).len().saturating_sub(1) + before.matches('\n').count();
    let start_row = if wrapped.len() > shown_rows {
        (cursor_row + 1)
            .saturating_sub(shown_rows)
            .min(wrapped.len() - shown_rows)
    } else {
        0
    };
    for r in 0..input_rows as usize {
        let (prefix, text) = match wrapped.get(start_row + r) {
            Some(t) => {
                if start_row + r == 0 {
                    ("› ", t.as_str())
                } else {
                    ("  ", t.as_str())
                }
            }
            None => ("› ", ""),
        };
        // First visible row carries the glyph when the window starts
        // at the true first line; scrolled windows keep alignment.
        let line = Line::from(vec![
            Span::styled(prefix.to_string(), pal.white()),
            Span::styled(text.to_string(), pal.white()),
        ]);
        put_line(&mut buf, area.x, block_top + 1 + r as u16, area.width, line);
    }
    put_line(
        &mut buf,
        area.x,
        block_top + 1 + input_rows,
        area.width,
        Line::from(Span::styled(hair, pal.hairline())),
    );
    put_line(
        &mut buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        bottom_line(app, pal),
    );
    buf
}
