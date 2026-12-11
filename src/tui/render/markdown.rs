use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::palette::Palette;

/// Markdown-lite: assistant markdown → styled logical lines.
/// Headings bold white; strong bold; code blocks muted raw lines;
/// lists `- ` prefixed; links flattened to `text (url)` muted;
/// tables flattened to space-joined cells (lossy by design, P4 §10).
pub(super) fn markdown_lines(raw: &str, pal: Palette) -> Vec<Line<'static>> {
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
