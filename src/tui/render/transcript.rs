use ratatui::text::{Line, Span};

use crate::tui::app::{App, TranscriptLine};

use super::markdown::markdown_lines;
use super::palette::Palette;
use super::wrap::{wrap_plain, wrap_styled};

pub(super) fn transcript_display_lines(
    app: &App,
    pal: Palette,
    width: usize,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut prev_was_user = false;
    for entry in &app.transcript {
        match entry {
            TranscriptLine::User(text) => {
                let lines = text.split('\n').enumerate().map(|(i, line)| {
                    let prefix = if i == 0 { "› " } else { "  " };
                    Line::from(Span::styled(format!("{prefix}{line}"), pal.muted()))
                });
                out.extend(wrap_styled(lines.collect(), width));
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
                let body = if name == "run_delayed_job" && ok.is_none() {
                    if summary.is_empty() {
                        "Waiting for job".to_string()
                    } else {
                        format!("Waiting for job: {summary}")
                    }
                } else {
                    format!("{glyph} {name} {summary}").trim_end().to_string()
                };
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
