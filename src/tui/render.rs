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

pub use prompt::{cursor_position, input_line_count, waiting_label};
pub use wrap::wrap_plain;

use approval::render_approval;
use context::render_context;

use help::render_help;
use lines::render_lines_overlay;
use memory::render_memory;
use model::render_model;
use palette::Palette;
use prompt::{bottom_line, PromptLayout};
use sessions::render_sessions;
use transcript::transcript_display_lines;
use usage::render_usage;

/// r3 golden wordmark (exact rows, top-left col 0, nothing under it).
pub const LOGO_ROWS: [&str; 6] = [
    r" ______ __  __  ____   ______ _____               _____ ______ _   _ _______",
    r"|  ____|  \/  ||  _ \ |  ____|  __ \        /\   / ____|  ____| \ | |__   __|",
    r"| |__  | \  / || |_) || |__  | |__) |      /  \ | |  __| |__  |  \| |  | |",
    r"|  __| | |\/| ||  _ < |  __| |  _  /      / /\ \| | |_ |  __| | . ` |  | |",
    r"| |____| |  | || |_) || |____| | \ \     / ____ \ |__| | |____| |\  |  | |",
    r"|______|_|  |_||____/ |______|_|  \_\   /_/    \_\_____|______|_| \_|  |_|",
];

fn put_line(buf: &mut Buffer, x: u16, y: u16, width: u16, line: &Line<'static>) {
    if width == 0 || y < buf.area.y || y >= buf.area.bottom() {
        return;
    }
    buf.set_line(x, y, line, width);
}

/// Use the same wrapped rows as the renderer, including after a resize.
pub(crate) fn overlay_scroll_bounds(app: &App) -> (u16, u16) {
    let (width, height) = app.viewport;
    let pal = Palette {
        no_color: app.no_color,
    };
    let (rows, reserved) = match &app.overlay {
        Some(Overlay::Help { .. }) => (help::help_row_count(width), 1),
        Some(Overlay::Lines { lines, .. }) => (lines::line_rows(lines, width).len(), 3),
        Some(Overlay::Usage { .. }) => (usage::usage_rows(app, width, pal).len(), 1),
        Some(Overlay::Context { .. }) => {
            let Some(snapshot) = &app.context_snapshot else {
                return (0, 0);
            };
            (context::context_rows(app, snapshot, width, pal).len(), 1)
        }
        _ => return (0, 0),
    };
    let visible = height.saturating_sub(reserved);
    let limit = rows
        .saturating_sub(usize::from(visible))
        .min(usize::from(u16::MAX)) as u16;
    (limit, visible.min(10))
}

fn render_active_overlay(buf: &mut Buffer, app: &App, area: Rect, pal: Palette) -> bool {
    let Some(overlay) = &app.overlay else {
        return false;
    };
    match overlay {
        Overlay::Help { scroll } => render_help(buf, area, pal, *scroll),
        Overlay::Model(picker) => render_model(buf, area, pal, picker),
        Overlay::Context { scroll } => {
            if let Some(snap) = &app.context_snapshot {
                render_context(buf, area, pal, app, snap, *scroll);
            }
        }
        Overlay::Usage { scroll } => render_usage(buf, area, pal, app, *scroll),
        Overlay::Profiles {
            ids,
            active,
            selected,
        } => sessions::render_profiles(buf, area, pal, ids, active, *selected),
        Overlay::Sessions { selected } => render_sessions(buf, area, pal, app, *selected),
        Overlay::Memory { selected, expanded } => {
            render_memory(buf, area, pal, app, *selected, *expanded);
        }
        Overlay::Lines {
            title,
            lines,
            scroll,
        } => render_lines_overlay(buf, area, pal, title, lines, *scroll),
    }
    true
}

fn render_transcript_pane(
    buf: &mut Buffer,
    app: &App,
    area: Rect,
    pal: Palette,
    transcript_h: u16,
) {
    let display = transcript_display_lines(app, pal, area.width as usize);
    let visible_nonblank = display
        .iter()
        .any(|l| !l.spans.iter().all(|s| s.content.trim().is_empty()));
    if !visible_nonblank {
        // Empty state: ASCII logo only, top-left, nothing under it.
        let fits = usize::from(transcript_h) >= LOGO_ROWS.len()
            && LOGO_ROWS
                .iter()
                .all(|row| row.len() <= usize::from(area.width));
        let logo: &[&str] = if fits {
            &LOGO_ROWS
        } else if area.width >= 11 {
            &["EMBER AGENT"]
        } else {
            &["EMBER"]
        };
        for (i, row) in logo.iter().enumerate() {
            if (i as u16) < transcript_h {
                put_line(
                    buf,
                    area.x,
                    area.y + i as u16,
                    area.width,
                    &Line::from(Span::styled((*row).to_string(), pal.white_bold())),
                );
            }
        }
    } else {
        let avail = transcript_h as usize;
        let scroll = (app.scroll as usize).min(display.len().saturating_sub(1));
        let end = display.len().saturating_sub(scroll);
        let start = end.saturating_sub(avail);
        for (i, line) in display.into_iter().skip(start).take(avail).enumerate() {
            put_line(buf, area.x, area.y + i as u16, area.width, &line);
        }
    }
}

fn command_menu_line(cmd: &str, is_selected: bool, pal: Palette, width: u16) -> Line<'static> {
    let (desc, shortcut) = super::app::COMMANDS
        .iter()
        .find(|(n, _, _)| *n == cmd)
        .map(|(_, d, s)| (*d, *s))
        .unwrap_or(("", ""));
    let marker = if is_selected { "› " } else { "  " };
    let label = if width >= 44 {
        format!("{marker}{cmd:<15}")
    } else {
        format!("{marker}{cmd}  ")
    };
    let room = usize::from(width).saturating_sub(wrap::width_of(&label));
    let detail = if room >= 35 {
        format!("{desc:<26}{shortcut}")
    } else if desc.len() <= room {
        desc.to_string()
    } else if !shortcut.is_empty() && shortcut.len() <= room {
        shortcut.to_string()
    } else {
        String::new()
    };
    if is_selected {
        // Keep the pointer in NO_COLOR, where inversion is disabled.
        let text = format!("{label}{detail}");
        let pad = usize::from(width.min(54)).saturating_sub(wrap::width_of(&text));
        Line::styled(format!("{text}{}", " ".repeat(pad)), pal.reversed())
    } else {
        Line::from(vec![
            Span::styled(label, pal.white()),
            Span::styled(detail, pal.muted()),
        ])
    }
}

/// Command menu rows (above the prompt block).
fn render_command_menu(buf: &mut Buffer, app: &App, area: Rect, pal: Palette, menu_rows: &[&str]) {
    if area.height == 0 {
        return;
    }
    if menu_rows.is_empty() {
        put_line(
            buf,
            area.x,
            area.y,
            area.width,
            &Line::from(Span::styled("No matches", pal.muted())),
        );
        return;
    }
    let start = (app.menu_selected + 1)
        .saturating_sub(usize::from(area.height))
        .min(menu_rows.len().saturating_sub(usize::from(area.height)));
    for (row, cmd) in menu_rows
        .iter()
        .skip(start)
        .take(usize::from(area.height))
        .enumerate()
    {
        let line = command_menu_line(cmd, start + row == app.menu_selected, pal, area.width);
        put_line(buf, area.x, area.y + row as u16, area.width, &line);
    }
}

pub(crate) fn command_menu_can_display(app: &App) -> bool {
    let (width, height) = app.viewport;
    width > 2 && height > PromptLayout::new(app, width).height() as u16 + 3
}

pub(crate) fn approval_fits(app: &App) -> bool {
    let (width, height) = app.viewport;
    let prompt = PromptLayout::new(app, width).height() as u16 + 3;
    approval::approval_fits(width, height.saturating_sub(prompt))
}

pub(crate) fn approval_scroll_limit(app: &App) -> usize {
    let Some(view) = &app.approval else { return 0 };
    let (width, height) = app.viewport;
    let prompt = PromptLayout::new(app, width).height() as u16 + 3;
    approval::approval_scroll_limit(view, width, height.saturating_sub(prompt))
}

fn render_prompt_block(
    buf: &mut Buffer,
    app: &App,
    area: Rect,
    pal: Palette,
    block_top: u16,
    layout: &PromptLayout,
    waiting: Option<&str>,
) {
    let input_rows = layout.height() as u16;
    // Prompt block: hairline, input lines, hairline, bottom line.
    let hair = "─".repeat(area.width as usize);
    put_line(
        buf,
        area.x,
        block_top,
        area.width,
        &Line::from(Span::styled(hair.clone(), pal.hairline())),
    );
    for (r, text) in layout
        .rows
        .iter()
        .skip(layout.first)
        .take(layout.height())
        .enumerate()
    {
        let prefix = if layout.first + r == 0 { "› " } else { "  " };
        let line = Line::from(vec![
            Span::styled(prefix.to_string(), pal.white()),
            Span::styled(text.to_string(), pal.white()),
        ]);
        put_line(buf, area.x, block_top + 1 + r as u16, area.width, &line);
    }
    put_line(
        buf,
        area.x,
        block_top + 1 + input_rows,
        area.width,
        &Line::from(Span::styled(hair, pal.hairline())),
    );
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        &bottom_line(app, pal, waiting, area.width),
    );
}

/// Render the whole frame. Pure: same `(&App, Rect)` ⇒ same buffer.
pub fn render(app: &App, area: Rect) -> Buffer {
    render_with_waiting_label(app, area, waiting_label(app).as_deref())
}

/// Render with a waiting label sampled by the terminal driver.
pub fn render_with_waiting_label(app: &App, area: Rect, waiting: Option<&str>) -> Buffer {
    let mut buf = Buffer::empty(area);
    if area.width == 0 || area.height == 0 {
        return buf;
    }
    let pal = Palette {
        no_color: app.no_color,
    };
    if app.approval.is_none() && render_active_overlay(&mut buf, app, area, pal) {
        return buf;
    }
    let layout = PromptLayout::new(app, area.width);
    let block_h = layout.height() as u16 + 3;
    let space = area.height.saturating_sub(block_h);
    let menu_open = app.menu_open();
    let menu_rows = app.menu_matches();
    let menu_h = if menu_open {
        (menu_rows.len().clamp(1, 8) as u16).min(space)
    } else {
        0
    };
    let hint =
        !menu_open && app.approval.is_none() && !app.busy && app.input.is_empty() && space > 0;
    let transcript_h = space - menu_h - u16::from(hint);
    render_transcript_pane(&mut buf, app, area, pal, transcript_h);
    if menu_open {
        let menu_area = Rect::new(area.x, area.y + transcript_h, area.width, menu_h);
        render_command_menu(&mut buf, app, menu_area, pal, &menu_rows);
    }
    if hint {
        let hint = if area.width >= 38 {
            Line::from(vec![
                Span::styled("Type a message ·", pal.muted()),
                Span::styled(" /", pal.white_bold()),
                Span::styled(" commands ·", pal.muted()),
                Span::styled(" ?", pal.white_bold()),
                Span::styled(" help", pal.muted()),
            ])
        } else {
            let text = if area.width >= 27 {
                "Type a message · / · ? help"
            } else {
                "/ · ? help"
            };
            Line::styled(text, pal.muted())
        };
        put_line(&mut buf, area.x, area.y + transcript_h, area.width, &hint);
    }
    if app.approval.is_some() {
        if transcript_h == 0 {
            render_approval(
                &mut buf,
                Rect::new(area.x, area.y, area.width, area.height.min(3)),
                pal,
                app,
            );
            return buf;
        }
        render_approval(
            &mut buf,
            Rect::new(area.x, area.y, area.width, transcript_h),
            pal,
            app,
        );
    }
    render_prompt_block(&mut buf, app, area, pal, area.y + space, &layout, waiting);
    buf
}
