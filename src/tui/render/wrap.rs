use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

pub(super) fn width_of(s: &str) -> usize {
    s.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// Hard-truncate / wrap helper for plain text (explicit `\n` splits).
pub fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    wrap_plain_rows(text, width, |_, _| {})
}

/// Report each visual row and its byte offset before trimming display spaces.
pub(super) fn wrap_plain_rows(
    text: &str,
    width: usize,
    mut row_start: impl FnMut(usize, usize),
) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut start = 0;
    for raw in text.split('\n') {
        row_start(out.len(), start);
        let mut line = String::new();
        let mut line_w = 0usize;
        for word in raw.split_inclusive(' ') {
            let ww = width_of(word);
            if line_w + ww > width && !line.is_empty() {
                out.push(line.trim_end().to_string());
                start += line.len();
                row_start(out.len(), start);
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
                        start += cur.len();
                        out.push(cur);
                        row_start(out.len(), start);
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
        start += line.len() + 1; // explicit newline
    }
    out
}

/// Wrap styled spans to `width`, preserving per-word styles.
pub(super) fn wrap_styled(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::raw("")];
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    for line in lines {
        let tokens = styled_tokens(line);
        if tokens.is_empty() {
            out.push(Line::raw(""));
            continue;
        }
        wrap_styled_tokens(tokens, width, &mut out);
    }
    out
}

/// Tokenise into (word, style) keeping trailing spaces attached.
fn styled_tokens(line: Line<'static>) -> Vec<(String, Style)> {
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
    tokens
}

fn flush_wrapped_line(spans: &mut Vec<Span<'static>>, out: &mut Vec<Line<'static>>) {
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
}

/// Hard-split one over-wide word; completed chunks go straight to
/// `out`, the trailing partial chunk (and its width) is returned.
fn hard_split_word(
    word: &str,
    style: Style,
    width: usize,
    out: &mut Vec<Line<'static>>,
) -> (String, usize) {
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in word.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur_w + cw > width && !cur.is_empty() {
            out.push(Line::from(Span::styled(std::mem::take(&mut cur), style)));
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += cw;
    }
    (cur, cur_w)
}

fn wrap_styled_tokens(tokens: Vec<(String, Style)>, width: usize, out: &mut Vec<Line<'static>>) {
    let mut cur_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_w = 0usize;
    for (word, style) in tokens {
        let ww = width_of(&word);
        if ww > width {
            // hard-split
            if cur_w > 0 {
                flush_wrapped_line(&mut cur_spans, out);
                cur_w = 0;
            }
            let (rest, rest_w) = hard_split_word(&word, style, width, out);
            if !rest.is_empty() {
                cur_spans.push(Span::styled(rest, style));
                cur_w = rest_w;
            }
            continue;
        }
        if cur_w + ww > width && cur_w > 0 {
            flush_wrapped_line(&mut cur_spans, out);
            cur_w = 0;
            if word.starts_with(' ') {
                continue; // leading space at wrap point drops
            }
        }
        cur_w += ww;
        cur_spans.push(Span::styled(word, style));
    }
    flush_wrapped_line(&mut cur_spans, out);
}
