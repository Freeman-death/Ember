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
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use super::app::{App, Overlay, TranscriptLine, HELP_COMMANDS, HELP_SHORTCUTS};

/// r3 golden wordmark (exact rows, top-left col 0, nothing under it).
pub const LOGO_ROWS: [&str; 6] = [
    " ______  __  __  ____   _____  ____",
    "|  ____||  \\/  |/ __ \\ |  __ \\|  _ \\",
    "| |__   | \\  / | |  | || |__) | |_) |",
    "|  __|  | |\\/| | |  | ||  _  /|  _ <",
    "| |____ | |  | | |__| || | \\ \\| |_) |",
    "|______||_|  |_|\\____/ |_|  \\_\\____/",
];

#[derive(Clone, Copy)]
struct Palette {
    no_color: bool,
}

impl Palette {
    fn styled(self, fg: Color, bg: Color, add: Modifier) -> Style {
        if self.no_color {
            Style::default()
        } else {
            Style::default().fg(fg).bg(bg).add_modifier(add)
        }
    }
    fn white_bold(self) -> Style {
        self.styled(Color::Rgb(255, 255, 255), Color::Black, Modifier::BOLD)
    }
    fn white(self) -> Style {
        self.styled(Color::Rgb(255, 255, 255), Color::Black, Modifier::empty())
    }
    fn muted(self) -> Style {
        self.styled(
            Color::Rgb(0xb0, 0xb0, 0xb0),
            Color::Black,
            Modifier::empty(),
        )
    }
    fn hairline(self) -> Style {
        self.styled(
            Color::Rgb(0x39, 0x39, 0x39),
            Color::Black,
            Modifier::empty(),
        )
    }
    fn reversed(self) -> Style {
        self.styled(
            Color::Rgb(0, 0, 0),
            Color::Rgb(255, 255, 255),
            Modifier::empty(),
        )
    }
    fn inverted_bar(self) -> Style {
        self.styled(
            Color::Rgb(255, 255, 255),
            Color::Black,
            Modifier::BOLD | Modifier::REVERSED,
        )
    }
    fn italic(self) -> Style {
        self.styled(Color::Rgb(0xb0, 0xb0, 0xb0), Color::Black, Modifier::ITALIC)
    }
}

fn width_of(s: &str) -> usize {
    s.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// Hard-truncate / wrap helper for plain text (explicit `\n` splits).
pub fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let mut line = String::new();
        let mut line_w = 0usize;
        for word in raw.split_inclusive(' ') {
            let ww = width_of(word);
            if line_w + ww > width && !line.is_empty() {
                out.push(line.trim_end().to_string());
                line = String::new();
                line_w = 0;
            }
            if width_of(word) > width {
                // hard-split long word
                let mut cur = String::new();
                let mut cur_w = 0usize;
                for ch in word.chars() {
                    let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if cur_w + cw > width && !cur.is_empty() {
                        out.push(cur);
                        cur = String::new();
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
                line = cur;
                line_w = cur_w;
            } else {
                line.push_str(word);
                line_w += ww;
            }
        }
        out.push(line.trim_end().to_string());
    }
    out
}

/// Wrap styled spans to `width`, preserving per-word styles.
fn wrap_styled(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::raw("")];
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    for line in lines {
        // Tokenise into (word, style) keeping trailing spaces attached.
        let mut tokens: Vec<(String, Style)> = Vec::new();
        for span in line.spans {
            let style = span.style;
            let mut cur = String::new();
            for ch in span.content.chars() {
                if ch == ' ' {
                    cur.push(ch);
                    tokens.push((std::mem::take(&mut cur), style));
                } else {
                    cur.push(ch);
                }
            }
            if !cur.is_empty() {
                tokens.push((cur, style));
            }
        }
        if tokens.is_empty() {
            out.push(Line::raw(""));
            continue;
        }
        let mut cur_spans: Vec<Span<'static>> = Vec::new();
        let mut cur_w = 0usize;
        let flush = |spans: &mut Vec<Span<'static>>, out: &mut Vec<Line<'static>>| {
            // rtrim trailing spaces of the wrapped line
            while let Some(last) = spans.last_mut() {
                let trimmed = last.content.trim_end().to_string();
                if trimmed.is_empty() {
                    spans.pop();
                } else {
                    last.content = trimmed.into();
                    break;
                }
            }
            out.push(Line::from(std::mem::take(spans)));
        };
        for (word, style) in tokens {
            let ww = width_of(&word);
            if ww > width {
                // hard-split
                if cur_w > 0 {
                    flush(&mut cur_spans, &mut out);
                    cur_w = 0;
                }
                let mut cur = String::new();
                let mut cur_w2 = 0usize;
                for ch in word.chars() {
                    let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if cur_w2 + cw > width && !cur.is_empty() {
                        out.push(Line::from(Span::styled(std::mem::take(&mut cur), style)));
                        cur_w2 = 0;
                    }
                    cur.push(ch);
                    cur_w2 += cw;
                }
                if !cur.is_empty() {
                    cur_spans.push(Span::styled(cur, style));
                    cur_w = cur_w2;
                }
                continue;
            }
            if cur_w + ww > width && cur_w > 0 {
                flush(&mut cur_spans, &mut out);
                cur_w = 0;
                if word.starts_with(' ') {
                    continue; // leading space at wrap point drops
                }
            }
            cur_w += ww;
            cur_spans.push(Span::styled(word, style));
        }
        flush(&mut cur_spans, &mut out);
    }
    out
}

/// Markdown-lite: assistant markdown → styled logical lines.
/// Headings bold white; strong bold; code blocks muted raw lines;
/// lists `- ` prefixed; links flattened to `text (url)` muted;
/// tables flattened to space-joined cells (lossy by design, P4 §10).
fn markdown_lines(raw: &str, pal: Palette) -> Vec<Line<'static>> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut bold = false;
    let mut italic = false;
    let mut heading = false;
    let mut in_code = false;
    let mut list_depth = 0usize;
    let mut link_dest: Option<String> = None;
    let mut in_table_cell = false;

    let cur_style = |bold: bool, italic: bool, heading: bool, pal: Palette| {
        if pal.no_color {
            Style::default()
        } else if heading || bold {
            pal.white_bold()
        } else if italic {
            pal.italic()
        } else {
            pal.white()
        }
    };
    let push_line = |cur: &mut Vec<Span<'static>>, lines: &mut Vec<Line<'static>>| {
        lines.push(Line::from(std::mem::take(cur)));
    };

    for ev in Parser::new(raw) {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    if !cur.is_empty() {
                        push_line(&mut cur, &mut lines);
                    }
                }
                Tag::Heading { .. } => {
                    if !cur.is_empty() {
                        push_line(&mut cur, &mut lines);
                    }
                    heading = true;
                }
                Tag::Strong => bold = true,
                Tag::Emphasis => italic = true,
                Tag::Link { dest_url, .. } => link_dest = Some(dest_url.to_string()),
                Tag::Item => {
                    if !cur.is_empty() {
                        push_line(&mut cur, &mut lines);
                    }
                    let prefix = format!("{}- ", "  ".repeat(list_depth));
                    cur.push(Span::styled(prefix, cur_style(bold, italic, heading, pal)));
                }
                Tag::List(_) => list_depth += 1,
                Tag::CodeBlock(_) => {
                    if !cur.is_empty() {
                        push_line(&mut cur, &mut lines);
                    }
                    in_code = true;
                }
                Tag::TableCell => {
                    in_table_cell = true;
                    if !cur.is_empty() {
                        cur.push(Span::styled("  ", pal.white()));
                    }
                }
                Tag::BlockQuote(_) => {
                    if !cur.is_empty() {
                        push_line(&mut cur, &mut lines);
                    }
                    cur.push(Span::styled("> ".to_string(), pal.muted()));
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph | TagEnd::Heading(_) => {
                    heading = false;
                    if !cur.is_empty() || matches!(tag, TagEnd::Heading(_)) {
                        push_line(&mut cur, &mut lines);
                    }
                }
                TagEnd::Strong => bold = false,
                TagEnd::Emphasis => italic = false,
                TagEnd::Link => {
                    if let Some(dest) = link_dest.take() {
                        if !dest.is_empty() {
                            cur.push(Span::styled(format!(" ({dest})"), pal.muted()));
                        }
                    }
                }
                TagEnd::Item => {
                    if !cur.is_empty() {
                        push_line(&mut cur, &mut lines);
                    }
                }
                TagEnd::List(_) => list_depth = list_depth.saturating_sub(1),
                TagEnd::CodeBlock => {
                    in_code = false;
                    if !cur.is_empty() {
                        push_line(&mut cur, &mut lines);
                    }
                }
                TagEnd::TableCell => in_table_cell = false,
                _ => {}
            },
            Event::Text(text) => {
                if in_code {
                    for (i, part) in text.split('\n').enumerate() {
                        if i > 0 {
                            push_line(&mut cur, &mut lines);
                        }
                        if !part.is_empty() {
                            cur.push(Span::styled(part.to_string(), pal.muted()));
                        }
                    }
                } else {
                    let _ = in_table_cell;
                    cur.push(Span::styled(
                        text.to_string(),
                        cur_style(bold, italic, heading, pal),
                    ));
                }
            }
            Event::Code(text) => {
                cur.push(Span::styled(
                    text.to_string(),
                    if pal.no_color {
                        Style::default()
                    } else {
                        pal.muted()
                    },
                ));
            }
            Event::SoftBreak | Event::HardBreak => {
                if !in_code {
                    cur.push(Span::styled(" ", cur_style(bold, italic, heading, pal)));
                }
            }
            Event::Rule => {
                if !cur.is_empty() {
                    push_line(&mut cur, &mut lines);
                }
                cur.push(Span::styled("---".to_string(), pal.muted()));
                push_line(&mut cur, &mut lines);
            }
            _ => {}
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        push_line(&mut cur, &mut lines);
    }
    lines
}

fn transcript_display_lines(app: &App, pal: Palette, width: usize) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut prev_was_user = false;
    for entry in &app.transcript {
        match entry {
            TranscriptLine::User(text) => {
                let line = Line::from(vec![
                    Span::styled("› ".to_string(), pal.muted()),
                    Span::styled(text.clone(), pal.muted()),
                ]);
                out.extend(wrap_styled(vec![line], width));
                prev_was_user = true;
            }
            TranscriptLine::Assistant(raw) => {
                if prev_was_user {
                    out.push(Line::raw(""));
                }
                out.extend(wrap_styled(markdown_lines(raw, pal), width));
                prev_was_user = false;
            }
            TranscriptLine::Tool { name, summary, ok } => {
                let glyph = match ok {
                    Some(true) => "✓",
                    Some(false) => "✗",
                    None => "·",
                };
                let body = format!("{glyph} {name} {summary}").trim_end().to_string();
                out.extend(wrap_styled(
                    vec![Line::from(Span::styled(body, pal.muted()))],
                    width,
                ));
                if app.show_tool_detail && !summary.is_empty() {
                    out.extend(wrap_styled(
                        vec![Line::from(Span::styled(
                            format!("  {summary}"),
                            pal.muted(),
                        ))],
                        width,
                    ));
                }
                prev_was_user = false;
            }
            TranscriptLine::Notice(text) => {
                if text.is_empty() {
                    out.push(Line::raw(""));
                } else {
                    out.extend(wrap_styled(
                        vec![Line::from(Span::styled(text.clone(), pal.muted()))],
                        width,
                    ));
                }
                prev_was_user = false;
            }
        }
    }
    if app.show_thinking && !app.thinking.trim().is_empty() {
        for l in wrap_plain(app.thinking.trim(), width) {
            out.push(Line::from(Span::styled(l, pal.italic())));
        }
    }
    out
}

/// Input wrapped height (1..=5) for a given inner width.
pub fn input_line_count(app: &App, width: u16) -> usize {
    let inner = (width as usize).saturating_sub(2).max(1);
    wrap_plain(&app.input, inner).len().clamp(1, 5)
}

/// Cursor cell for the host terminal (frame coordinates), if visible.
pub fn cursor_position(app: &App, area: Rect) -> Option<(u16, u16)> {
    if app.overlay.is_some() || area.width == 0 || area.height == 0 {
        return None;
    }
    let input_rows = input_line_count(app, area.width) as u16;
    let block_top = area
        .y
        .saturating_add(area.height.saturating_sub(input_rows + 3));
    // Cursor line/col within the (possibly internally scrolled) input.
    let inner = (area.width as usize).saturating_sub(2).max(1);
    let before = &app.input[..app.cursor.min(app.input.len())];
    let logical_line = before.matches('\n').count();
    let col_in_line = width_of(before.rsplit('\n').next().unwrap_or(""));
    let wrapped_before = wrap_plain(before, inner).len().saturating_sub(1);
    let row_off = logical_line + wrapped_before;
    let total = wrap_plain(&app.input, inner);
    let shown = (input_rows as usize).min(total.len());
    let start_row = if total.len() > shown {
        (row_off + 1).saturating_sub(shown).min(total.len() - shown)
    } else {
        0
    };
    let y = block_top + 1 + (row_off.saturating_sub(start_row) as u16);
    let x = area.x + 2 + (col_in_line % inner) as u16;
    Some((x.min(area.x + area.width.saturating_sub(1)), y))
}

fn put_line(buf: &mut Buffer, x: u16, y: u16, width: u16, line: Line<'static>) {
    if width == 0 {
        return;
    }
    buf.set_line(x, y, &line, width);
}

fn bottom_line(app: &App, pal: Palette) -> Line<'static> {
    let mut segments: Vec<Vec<Span<'static>>> = Vec::new();
    if !app.model_label.is_empty() {
        segments.push(vec![Span::styled(
            app.model_label.clone(),
            pal.white_bold(),
        )]);
    }
    if let Some(limit) = app.context_limit {
        let used = app.ctx_used_tokens;
        let pct = if limit > 0 {
            used * 100 / limit as u64
        } else {
            0
        };
        let filled = if limit > 0 {
            ((used * 4 + (limit as u64) / 2) / limit as u64).min(4) as usize
        } else {
            0
        };
        let bar: String = (0..4)
            .map(|i| if i < filled { "▓" } else { "░" })
            .collect::<Vec<_>>()
            .join("");
        let bar_style = if pct > 80 {
            pal.inverted_bar()
        } else {
            pal.white()
        };
        segments.push(vec![
            Span::styled("ctx ".to_string(), pal.muted()),
            Span::styled(bar, bar_style),
            Span::styled(format!(" {pct}%"), pal.muted()),
        ]);
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, seg) in segments.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ".to_string(), pal.muted()));
        }
        spans.extend(seg);
    }
    Line::from(spans)
}

fn render_help(buf: &mut Buffer, area: Rect, pal: Palette, scroll: u16) {
    let wide = area.width >= 100;
    let mut content: Vec<Line<'static>> = Vec::new();
    content.push(Line::from(Span::styled(
        "/help".to_string(),
        pal.white_bold(),
    )));
    content.push(Line::raw(""));
    if wide {
        let col = 56usize;
        content.push(Line::from(vec![
            Span::styled("commands".to_string(), pal.white_bold()),
            Span::styled(" ".repeat(col - "commands".len()), pal.white()),
            Span::styled("shortcuts".to_string(), pal.white_bold()),
        ]));
        let rows = HELP_COMMANDS.len().max(HELP_SHORTCUTS.len());
        for i in 0..rows {
            let left = HELP_COMMANDS.get(i).copied().unwrap_or("");
            let right = HELP_SHORTCUTS.get(i).copied().unwrap_or("");
            let mut spans = vec![Span::styled(left.to_string(), pal.muted())];
            if !right.is_empty() {
                let pad = col.saturating_sub(width_of(left));
                spans.push(Span::styled(" ".repeat(pad), pal.muted()));
                spans.push(Span::styled(right.to_string(), pal.muted()));
            }
            content.push(Line::from(spans));
        }
    } else {
        content.push(Line::from(Span::styled(
            "commands".to_string(),
            pal.white_bold(),
        )));
        for c in HELP_COMMANDS {
            content.push(Line::from(Span::styled((*c).to_string(), pal.muted())));
        }
        content.push(Line::from(Span::styled(
            "shortcuts".to_string(),
            pal.white_bold(),
        )));
        for s in HELP_SHORTCUTS {
            content.push(Line::from(Span::styled((*s).to_string(), pal.muted())));
        }
    }
    let foot = if wide {
        "esc close · full tables scroll (§5)"
    } else {
        "esc close · scroll for all commands"
    };
    let body_h = (area.height.saturating_sub(1)) as usize;
    let start = (scroll as usize).min(content.len());
    for (i, line) in content.into_iter().skip(start).take(body_h).enumerate() {
        put_line(buf, area.x, area.y + i as u16, area.width, line);
    }
    if area.height > 0 {
        put_line(
            buf,
            area.x,
            area.y + area.height - 1,
            area.width,
            Line::from(Span::styled(foot.to_string(), pal.muted())),
        );
    }
}

fn render_model(buf: &mut Buffer, area: Rect, pal: Palette, picker: &super::app::ModelPicker) {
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
        }
        return buf;
    }

    let input_rows = input_line_count(app, area.width) as u16;
    // Prompt block is always the last input_rows+3 rows; hairlines
    // never move (more input ⇒ transcript shrinks, block grows up).
    let block_h = input_rows + 3;
    let transcript_h = area.height.saturating_sub(block_h);
    let block_top = area.y + transcript_h;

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
