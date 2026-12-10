//! Arrow-key picker for `/model`: provider first, then model.
//!
//! Interactive path uses crossterm raw mode (↑/↓ or j/k, Enter to confirm,
//! Esc/Ctrl-C to cancel) rendered on stderr so stdout stays clean. When
//! stdin/stdout are not TTYs (pipes, tests) it falls back to a numbered
//! list read from stdin.

use std::io::{BufRead, Write};

pub struct PickerItem {
    pub title: String,
    pub subtitle: String,
    /// Optional extra tag (context length / price / `free`) shown by the
    /// P4 `/model` overlay. Additive: empty renders as nothing; the
    /// non-TTY numbered fallback ignores it (subtitle carries the info).
    pub meta: String,
}

impl PickerItem {
    pub fn new(title: impl Into<String>, subtitle: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            subtitle: subtitle.into(),
            meta: String::new(),
        }
    }

    pub fn with_meta(
        title: impl Into<String>,
        subtitle: impl Into<String>,
        meta: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            subtitle: subtitle.into(),
            meta: meta.into(),
        }
    }
}

fn is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Pick one item. Returns None if cancelled.
pub fn pick(title: &str, items: &[PickerItem], initial: usize) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    if is_tty() {
        pick_terminal(title, items, initial)
    } else {
        pick_fallback(title, items, initial)
    }
}

fn pick_fallback(title: &str, items: &[PickerItem], initial: usize) -> Option<usize> {
    let err = std::io::stderr();
    let mut err = err.lock();
    let _ = writeln!(err, "\n{title}");
    for (i, item) in items.iter().enumerate() {
        let marker = if i == initial { "*" } else { " " };
        let _ = writeln!(
            err,
            "  {marker} {}. {} {}",
            i + 1,
            item.title,
            item.subtitle
        );
    }
    let _ = write!(
        err,
        "Enter number (default {}), or 0 to cancel: ",
        initial + 1
    );
    let _ = err.flush();
    drop(err);
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Some(initial.min(items.len() - 1));
    }
    match trimmed.parse::<usize>() {
        Ok(0) => None,
        Ok(n) if n >= 1 && n <= items.len() => Some(n - 1),
        _ => None,
    }
}

fn pick_terminal(title: &str, items: &[PickerItem], initial: usize) -> Option<usize> {
    use crossterm::{
        cursor,
        event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
        execute,
        style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor},
        terminal::{self, ClearType},
    };
    let mut stderr = std::io::stderr();
    if terminal::enable_raw_mode().is_err() {
        return pick_fallback(title, items, initial);
    }
    let mut selected = initial.min(items.len().saturating_sub(1));
    let window = 15usize;
    let result = loop {
        let start = if selected >= window {
            selected + 1 - window
        } else {
            0
        };
        let end = (start + window).min(items.len());
        let _ = execute!(
            stderr,
            cursor::MoveToColumn(0),
            terminal::Clear(ClearType::All)
        );
        let _ = write!(stderr, "{title}\r\n");
        let _ = write!(
            stderr,
            "Use ↑/↓ (or j/k), Enter to select, Esc to cancel\r\n"
        );
        for (i, item) in items.iter().enumerate().take(end).skip(start) {
            if i == selected {
                let _ = execute!(
                    stderr,
                    SetForegroundColor(Color::Cyan),
                    SetAttribute(Attribute::Bold)
                );
                let _ = write!(stderr, "❯ {}. {} {}\r\n", i + 1, item.title, item.subtitle);
                let _ = execute!(stderr, ResetColor, SetAttribute(Attribute::Reset));
            } else {
                let _ = write!(stderr, "  {}. {} {}\r\n", i + 1, item.title, item.subtitle);
            }
        }
        let _ = write!(
            stderr,
            "{}..{} of {} (Enter confirms)\r\n",
            start + 1,
            end,
            items.len()
        );
        let _ = stderr.flush();
        let ev = match event::read() {
            Ok(e) => e,
            Err(_) => break None,
        };
        if let Event::Key(key) = ev {
            if key.kind == KeyEventKind::Release {
                continue;
            }
            match key.code {
                KeyCode::Enter => break Some(selected),
                KeyCode::Esc => break None,
                KeyCode::Up | KeyCode::Char('k') => {
                    selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if selected + 1 < items.len() {
                        selected += 1;
                    }
                }
                KeyCode::PageUp => selected = selected.saturating_sub(window),
                KeyCode::PageDown => selected = (selected + window).min(items.len() - 1),
                KeyCode::Home => selected = 0,
                KeyCode::End => selected = items.len() - 1,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break None,
                _ => {}
            }
        }
    };
    let _ = execute!(stderr, Print("\r\n"));
    let _ = terminal::disable_raw_mode();
    result
}
