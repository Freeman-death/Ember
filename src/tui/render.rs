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

use super::app::{App, ContextSnapshot, Overlay, TranscriptLine, HELP_COMMANDS, HELP_SHORTCUTS};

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
    fn dialog_border(self) -> Style {
        // D1: greyscale #888888 dialog border (no hue).
        self.styled(
            Color::Rgb(0x88, 0x88, 0x88),
            Color::Black,
            Modifier::empty(),
        )
    }
    fn seg_grey(self, idx: usize) -> Style {
        let v = [0xffu8, 0xcc, 0xb0, 0x8a, 0x66, 0x4a][idx % 6];
        self.styled(Color::Rgb(v, v, v), Color::Black, Modifier::empty())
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
            TranscriptLine::Tool {
                name,
                summary,
                detail,
                ok,
            } => {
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
                if app.show_tool_detail && !detail.is_empty() {
                    for l in wrap_plain(&format!("  {detail}"), width) {
                        out.push(Line::from(Span::styled(l, pal.muted())));
                    }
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

fn fmt_waiting(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 10.0 {
        format!("{}:{:04.1}", (secs / 60.0) as u64, secs % 60.0)
    } else {
        format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60)
    }
}

fn fmt_tps(tps: f64) -> String {
    if tps >= 10.0 {
        format!("{tps:.0}")
    } else {
        format!("{tps:.1}")
    }
}

fn fmt_dur(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.1}s")
    } else {
        format!("{secs:.0}s")
    }
}

fn fmt_num(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn bottom_line(app: &App, pal: Palette) -> Line<'static> {
    let mut segments: Vec<Vec<Span<'static>>> = Vec::new();
    if !app.model_label.is_empty() {
        segments.push(vec![Span::styled(
            app.model_label.clone(),
            pal.white_bold(),
        )]);
    }
    // §4 waiting TTFT timer (absent once first content arrives).
    if let Some(wait) = app.waiting_elapsed() {
        segments.push(vec![Span::styled(
            format!("thinking {}", fmt_waiting(wait)),
            pal.muted(),
        )]);
    }
    // §4 TPS: provider-reported only; absent otherwise (never filler).
    if let Some(tps) = app.last_tps {
        segments.push(vec![Span::styled(
            format!("{} tok/s", fmt_tps(tps)),
            pal.muted(),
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

fn render_context(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    app: &App,
    snapshot: &ContextSnapshot,
    scroll: u16,
) {
    if area.height == 0 {
        return;
    }
    let wide = area.width >= 100;
    let total = snapshot.total_bytes();
    let mut content: Vec<Line<'static>> = Vec::new();
    content.push(Line::from(Span::styled(
        "/context".to_string(),
        pal.white_bold(),
    )));
    content.push(Line::from(Span::styled(
        "esc to return — transcript and scroll preserved".to_string(),
        pal.muted(),
    )));
    content.push(Line::raw(""));
    // Segmented proportional bar (last segment absorbs drift).
    let bar_w = (area.width as usize).saturating_sub(4);
    let glyphs = ['█', '▓', '▒', '░', '█', '▓'];
    let mut spans = vec![Span::styled("  ".to_string(), pal.white())];
    if total > 0 && bar_w > 0 {
        let mut used = 0usize;
        for (i, seg) in snapshot.segments.iter().enumerate() {
            let w = if i + 1 == snapshot.segments.len() {
                bar_w - used
            } else {
                // Round-half-up per segment (matches S4 goldens); the
                // last segment absorbs any remaining drift.
                ((2 * bar_w * seg.bytes + total) / (2 * total)).min(bar_w - used)
            };
            used += w;
            let glyph = glyphs[i % glyphs.len()];
            let style = if seg.bytes * 2 > total && total > 0 {
                pal.inverted_bar()
            } else {
                pal.seg_grey(i)
            };
            spans.push(Span::styled(glyph.to_string().repeat(w), style));
        }
    }
    content.push(Line::from(spans));
    content.push(Line::raw(""));
    for seg in &snapshot.segments {
        let pct = if total > 0 {
            seg.bytes as f64 * 100.0 / total as f64
        } else {
            0.0
        };
        let row = format!(
            "{:<36}{:>6} B  ≈ {:>5} tok {:>6}",
            seg.label,
            fmt_num(seg.bytes),
            fmt_num(ContextSnapshot::approx_tokens(seg.bytes)),
            format!("{pct:.1}%"),
        );
        content.push(Line::from(Span::styled(row, pal.muted())));
    }
    if snapshot.compacted_away_bytes > 0 {
        let row = format!(
            "{:<36}{:>6} B  ≈ {:>5} tok",
            "Compacted away",
            fmt_num(snapshot.compacted_away_bytes),
            fmt_num(ContextSnapshot::approx_tokens(
                snapshot.compacted_away_bytes
            )),
        );
        content.push(Line::from(Span::styled(row, pal.muted())));
    }
    content.push(Line::raw(""));
    let approx_total = ContextSnapshot::approx_tokens(total);
    let headroom = match app.context_limit {
        Some(limit) if limit > 0 => {
            let pct = approx_total as f64 * 100.0 / limit as f64;
            format!(
                "limit {} tok (provider) · used ≈{} tok est · {:.1}%",
                fmt_num(limit),
                fmt_num(approx_total),
                pct
            )
        }
        _ => "context limit unknown for this model".to_string(),
    };
    // F1 (QA rework): headroom + ≈ footnote must never clip mid-word
    // at 80 cols. At wide widths both fit on one line (golden shape);
    // below that, word-wrap to the overlay width so every word renders
    // and the footnote is always present (§3 labeling is not optional).
    let headroom_line = format!("{:<35}{}", "Headroom", headroom);
    for l in wrap_plain(&headroom_line, area.width as usize) {
        content.push(Line::from(Span::styled(l, pal.muted())));
    }
    let foot_note = " bytes exact · ≈tokens estimated at 4 chars/token; provider-reported usage is exact in /usage";
    for l in wrap_plain(foot_note, area.width as usize) {
        content.push(Line::from(Span::styled(l, pal.muted())));
    }
    let foot = if wide {
        "esc close · alt+c · /usage for exact provider numbers"
    } else {
        "esc close · alt+c"
    };
    let body_h = (area.height.saturating_sub(1)) as usize;
    let start = (scroll as usize).min(content.len());
    for (i, line) in content.into_iter().skip(start).take(body_h).enumerate() {
        put_line(buf, area.x, area.y + i as u16, area.width, line);
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        Line::from(Span::styled(foot.to_string(), pal.muted())),
    );
}

fn render_usage(buf: &mut Buffer, area: Rect, pal: Palette, app: &App, scroll: u16) {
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
        put_line(buf, area.x, area.y + i as u16, area.width, line);
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        Line::from(Span::styled("esc close".to_string(), pal.muted())),
    );
}

fn render_sessions(buf: &mut Buffer, area: Rect, pal: Palette, app: &App, selected: usize) {
    if area.height == 0 {
        return;
    }
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        Line::from(Span::styled("/sessions".to_string(), pal.white_bold())),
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
        let text = format!(
            "{short}{cur}  {}  {}  {} msgs",
            item.title, item.updated_label, item.msg_count
        );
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
            line,
        );
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        Line::from(Span::styled(
            "enter save for restart · esc close (in-process switch not supported)".to_string(),
            pal.muted(),
        )),
    );
}

fn render_memory(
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
        Line::from(Span::styled("/memory".to_string(), pal.white_bold())),
    );
    if app.memory_items.is_empty() && area.height > 2 {
        put_line(
            buf,
            area.x,
            area.y + 2,
            area.width,
            Line::from(Span::styled("(no memory rows)".to_string(), pal.muted())),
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
        let preview: String = item
            .value
            .chars()
            .take(48)
            .collect::<String>()
            .replace('\n', " ");
        let text = format!("{}  {}  {}", item.key, preview, item.age_label);
        if idx == selected {
            put_line(
                buf,
                area.x,
                area.y + 2 + row as u16,
                area.width,
                Line::from(vec![
                    Span::styled("› ".to_string(), pal.reversed()),
                    Span::styled(text, pal.reversed()),
                ]),
            );
        } else {
            put_line(
                buf,
                area.x,
                area.y + 2 + row as u16,
                area.width,
                Line::from(Span::styled(format!("  {text}"), pal.muted())),
            );
        }
        row += 1;
        if idx == selected && expanded {
            for l in wrap_plain(&item.value, area.width as usize) {
                if row >= body_h {
                    break;
                }
                put_line(
                    buf,
                    area.x,
                    area.y + 2 + row as u16,
                    area.width,
                    Line::from(Span::styled(format!("  {l}"), pal.muted())),
                );
                row += 1;
            }
        }
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        Line::from(Span::styled(
            "enter expand · p purge · esc close".to_string(),
            pal.muted(),
        )),
    );
}

fn render_lines_overlay(
    buf: &mut Buffer,
    area: Rect,
    pal: Palette,
    title: &str,
    lines: &[String],
    scroll: u16,
) {
    if area.height == 0 {
        return;
    }
    put_line(
        buf,
        area.x,
        area.y,
        area.width,
        Line::from(Span::styled(title.to_string(), pal.white_bold())),
    );
    let body_h = (area.height.saturating_sub(2)) as usize;
    let start = (scroll as usize).min(lines.len());
    for (i, l) in lines.iter().skip(start).take(body_h).enumerate() {
        put_line(
            buf,
            area.x,
            area.y + 2 + i as u16,
            area.width,
            Line::from(Span::styled(l.clone(), pal.muted())),
        );
    }
    put_line(
        buf,
        area.x,
        area.y + area.height - 1,
        area.width,
        Line::from(Span::styled("esc close".to_string(), pal.muted())),
    );
}

fn approval_first_token(summary: &str) -> String {
    // Derive a path/command hint: JSON args portion after the tool name.
    let json_start = summary.find('{').unwrap_or(summary.len());
    if json_start < summary.len() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&summary[json_start..]) {
            for key in ["path", "command", "file"] {
                if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                    return s.to_string();
                }
            }
        }
    }
    if let Some(start) = summary.find('"') {
        if let Some(end) = summary[start + 1..].find('"') {
            return summary[start + 1..start + 1 + end].to_string();
        }
    }
    String::new()
}

/// F3 (QA rework): diff preview lines derived purely from the pending
/// write/edit args (render stays pure — no file IO). The dialog sits
/// over this diff in the transcript area, matching the S3 golden shape
/// (`  path` / `- old` / `+ new` / `  path` for edit; `+ new` for write).
fn approval_diff_lines(view: &super::app::ApprovalView) -> Vec<String> {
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

/// Approval dialog (S3 shape): bordered box in the transcript area,
/// full args wrapped, `y` inverted, esc-deny fail-closed line.
fn render_approval(buf: &mut Buffer, area: Rect, pal: Palette, app: &App, transcript_h: u16) {
    let Some(view) = &app.approval else { return };
    if area.width < 16 || transcript_h < 4 {
        return;
    }
    let outer_w = (area.width as usize).saturating_sub(8).max(8);
    let x = area.x + 4;
    let inner_w = outer_w.saturating_sub(4).max(1);
    let hint = approval_first_token(&view.summary);
    let mut rows: Vec<Line<'static>> = Vec::new();
    let line1 = if hint.is_empty() {
        format!("approve {}?", view.tool)
    } else {
        format!("approve {}?  {hint}", view.tool)
    };
    rows.push(Line::from(Span::styled(line1, pal.white())));
    let line2 = if hint.is_empty() {
        format!("tool: {}", view.tool)
    } else {
        format!("tool: {}   path: {hint}", view.tool)
    };
    rows.push(Line::from(Span::styled(line2, pal.muted())));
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
        "full args shown — nothing truncated".to_string(),
        pal.muted(),
    )));
    rows.push(Line::from(Span::styled(
        "esc deny — fail-closed".to_string(),
        pal.muted(),
    )));
    rows.push(Line::raw(""));
    rows.push(Line::from(vec![
        Span::styled("y".to_string(), pal.reversed()),
        Span::styled(" approve      n deny   esc deny".to_string(), pal.muted()),
    ]));
    let content_h = rows.len() as u16;
    let dlg_h = content_h + 2;
    let top = area.y + transcript_h.saturating_sub(dlg_h + 1);
    // F3: diff underlay immediately above the dialog (write/edit only),
    // drawn into the transcript rows the dialog does not cover.
    let diff_lines = approval_diff_lines(view);
    if !diff_lines.is_empty() && top > area.y {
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
                Line::from(Span::styled(l, pal.muted())),
            );
        }
    }
    let border = pal.dialog_border();
    let top_line = format!("┌{}┐", "─".repeat(outer_w.saturating_sub(2)));
    put_line(
        buf,
        x,
        top,
        outer_w as u16,
        Line::from(Span::styled(top_line, border)),
    );
    for (i, row) in rows.into_iter().enumerate() {
        let y = top + 1 + i as u16;
        if y >= area.y + transcript_h {
            break;
        }
        let mut spans = vec![Span::styled("│ ".to_string(), border)];
        let content_w: usize = row.spans.iter().map(|s| width_of(&s.content)).sum();
        spans.extend(row.spans);
        let pad = inner_w.saturating_sub(content_w) + 1;
        spans.push(Span::styled(" ".repeat(pad), border));
        spans.push(Span::styled("│".to_string(), border));
        put_line(buf, x, y, outer_w as u16, Line::from(spans));
    }
    let bottom_line = format!("└{}┘", "─".repeat(outer_w.saturating_sub(2)));
    let by = top + dlg_h - 1;
    if by >= top && by < area.y + transcript_h {
        put_line(
            buf,
            x,
            by,
            outer_w as u16,
            Line::from(Span::styled(bottom_line, border)),
        );
    }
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
