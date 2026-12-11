use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::palette::Palette;

/// Markdown-lite conversion state: the parser events fold into
/// styled logical lines one at a time (mirrors the variables the
/// inline loop used to close over).
struct MarkdownState {
    pal: Palette,
    lines: Vec<Line<'static>>,
    cur: Vec<Span<'static>>,
    bold: bool,
    italic: bool,
    heading: bool,
    in_code: bool,
    list_depth: usize,
    link_dest: Option<String>,
    in_table_cell: bool,
}

impl MarkdownState {
    fn new(pal: Palette) -> Self {
        Self {
            pal,
            lines: Vec::new(),
            cur: Vec::new(),
            bold: false,
            italic: false,
            heading: false,
            in_code: false,
            list_depth: 0,
            link_dest: None,
            in_table_cell: false,
        }
    }

    fn style(&self) -> Style {
        if self.pal.no_color {
            Style::default()
        } else if self.heading || self.bold {
            self.pal.white_bold()
        } else if self.italic {
            self.pal.italic()
        } else {
            self.pal.white()
        }
    }

    fn push_line(&mut self) {
        self.lines.push(Line::from(std::mem::take(&mut self.cur)));
    }

    fn push_line_if_nonempty(&mut self) {
        if !self.cur.is_empty() {
            self.push_line();
        }
    }

    fn start_tag(&mut self, tag: pulldown_cmark::Tag) {
        use pulldown_cmark::Tag;
        match tag {
            Tag::Paragraph => self.push_line_if_nonempty(),
            Tag::Heading { .. } => {
                self.push_line_if_nonempty();
                self.heading = true;
            }
            Tag::Strong => self.bold = true,
            Tag::Emphasis => self.italic = true,
            Tag::Link { dest_url, .. } => self.link_dest = Some(dest_url.to_string()),
            Tag::Item => {
                self.push_line_if_nonempty();
                let prefix = format!("{}- ", "  ".repeat(self.list_depth));
                let style = self.style();
                self.cur.push(Span::styled(prefix, style));
            }
            Tag::List(_) => self.list_depth += 1,
            Tag::CodeBlock(_) => {
                self.push_line_if_nonempty();
                self.in_code = true;
            }
            Tag::TableCell => {
                self.in_table_cell = true;
                if !self.cur.is_empty() {
                    self.cur.push(Span::styled("  ", self.pal.white()));
                }
            }
            Tag::BlockQuote(_) => {
                self.push_line_if_nonempty();
                self.cur
                    .push(Span::styled("> ".to_string(), self.pal.muted()));
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, tag: pulldown_cmark::TagEnd) {
        use pulldown_cmark::TagEnd;
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => {
                self.heading = false;
                if !self.cur.is_empty() || matches!(tag, TagEnd::Heading(_)) {
                    self.push_line();
                }
            }
            TagEnd::Strong => self.bold = false,
            TagEnd::Emphasis => self.italic = false,
            TagEnd::Link => {
                if let Some(dest) = self.link_dest.take() {
                    if !dest.is_empty() {
                        self.cur
                            .push(Span::styled(format!(" ({dest})"), self.pal.muted()));
                    }
                }
            }
            TagEnd::Item => self.push_line_if_nonempty(),
            TagEnd::List(_) => self.list_depth = self.list_depth.saturating_sub(1),
            TagEnd::CodeBlock => {
                self.in_code = false;
                self.push_line_if_nonempty();
            }
            TagEnd::TableCell => self.in_table_cell = false,
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        if self.in_code {
            for (i, part) in text.split('\n').enumerate() {
                if i > 0 {
                    self.push_line();
                }
                if !part.is_empty() {
                    self.cur
                        .push(Span::styled(part.to_string(), self.pal.muted()));
                }
            }
        } else {
            let _ = self.in_table_cell;
            let style = self.style();
            self.cur.push(Span::styled(text.to_string(), style));
        }
    }

    fn code(&mut self, text: &str) {
        let style = if self.pal.no_color {
            Style::default()
        } else {
            self.pal.muted()
        };
        self.cur.push(Span::styled(text.to_string(), style));
    }

    fn soft_break(&mut self) {
        if !self.in_code {
            let style = self.style();
            self.cur.push(Span::styled(" ", style));
        }
    }

    fn rule(&mut self) {
        self.push_line_if_nonempty();
        self.cur
            .push(Span::styled("---".to_string(), self.pal.muted()));
        self.push_line();
    }
}

/// Markdown-lite: assistant markdown → styled logical lines.
/// Headings bold white; strong bold; code blocks muted raw lines;
/// lists `- ` prefixed; links flattened to `text (url)` muted;
/// tables flattened to space-joined cells (lossy by design, P4 §10).
pub(super) fn markdown_lines(raw: &str, pal: Palette) -> Vec<Line<'static>> {
    use pulldown_cmark::{Event, Parser};

    let mut state = MarkdownState::new(pal);
    for ev in Parser::new(raw) {
        match ev {
            Event::Start(tag) => state.start_tag(tag),
            Event::End(tag) => state.end_tag(tag),
            Event::Text(text) => state.text(&text),
            Event::Code(text) => state.code(&text),
            Event::SoftBreak | Event::HardBreak => state.soft_break(),
            Event::Rule => state.rule(),
            _ => {}
        }
    }
    if !state.cur.is_empty() || state.lines.is_empty() {
        state.push_line();
    }
    state.lines
}
