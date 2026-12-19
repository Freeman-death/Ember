//! `PlainSink`: legacy terminal rendering with mutating arguments redacted.
//!
//! Used by `--once`, the REPL, piped/non-TTY runs, and the test suite.
//! Except for redacted tool summaries, each variant maps to the `print!`/`eprintln!` call the
//! driver made inline before M1 (see `tests/p4_parity.rs` goldens):
//!
//! - `TextDelta` → stdout, verbatim, flushed (streaming latency).
//! - `ToolCall` → stderr `\n[tool] <name> <summary>\n` (only local reads expose arguments)
//! - `ToolResult` → stderr `\n[tool result] <summary>\n` (name/ok unused)
//! - `Notice` → stderr `[info] <text>\n`
//! - `SubscriptionNotice` → stderr `[event:<name>] <text>\n`
//! - `CompactionApplied` → stderr `[history compacted]\n`
//! - `UserChoiceRequired` → stderr `[user choice needed] <prompt> (v1 CLI cannot answer RAP choices yet)\n`
//! - `OAuthRequired` → stderr `[oauth required] <url>\n`
//! - `ThinkingDelta`, `RoundFinished` → nothing (thinking was discarded
//!   by the legacy CLI; round usage is printed by `main`'s stats line
//!   from `TurnStats`, not by the driver).
//! - `TurnFinished` → stdout `\n` (the legacy turn-end `println!()`).
//!
//! Owner overrides (monochrome palette, logo, empty prompt, …) apply to
//! the M2 ratatui frame only; this sink intentionally stays plain text.

use crate::safety::{metadata, Class};
use crate::tui::events::{UiEvent, UiSink};
use std::io::Write;

/// Generic over the two writers so tests can drive it with in-memory
/// buffers; production uses `std::io::Stdout`/`Stderr` via
/// [`PlainSink::stdout_stderr`].
pub struct PlainSink<WOut, WErr> {
    stdout: WOut,
    stderr: WErr,
}

impl PlainSink<std::io::Stdout, std::io::Stderr> {
    /// The production sink writing to the process stdout/stderr.
    pub fn stdout_stderr() -> Self {
        Self {
            stdout: std::io::stdout(),
            stderr: std::io::stderr(),
        }
    }
}

impl<WOut, WErr> PlainSink<WOut, WErr> {
    pub fn new(stdout: WOut, stderr: WErr) -> Self {
        Self { stdout, stderr }
    }

    /// Borrow the stdout writer (tests flush/inspect through this).
    pub fn stdout_writer(&mut self) -> &mut WOut {
        &mut self.stdout
    }

    /// Borrow the stderr writer.
    pub fn stderr_writer(&mut self) -> &mut WErr {
        &mut self.stderr
    }

    /// Consume the sink, returning the underlying writers.
    pub fn into_writer_pair(self) -> (WOut, WErr) {
        (self.stdout, self.stderr)
    }
}

impl<WOut: Write + Send, WErr: Write + Send> UiSink for PlainSink<WOut, WErr> {
    fn emit(&mut self, event: UiEvent) {
        match event {
            UiEvent::TextDelta(text) => {
                let _ = self.stdout.write_all(text.as_bytes());
                let _ = self.stdout.flush();
            }
            UiEvent::ToolCall { name, summary } => {
                // Emission may precede approval. Keep the original event and
                // exact-call prompt intact, redact only this transcript.
                let summary = match metadata(&name) {
                    Some((Class::ReadLocal, _)) => summary.as_str(),
                    _ => "[redacted]",
                };
                let _ = writeln!(self.stderr, "\n[tool] {name} {summary}");
            }
            UiEvent::ToolResult { summary, .. } => {
                let _ = writeln!(self.stderr, "\n[tool result] {summary}");
            }
            UiEvent::ThinkingDelta(_) => {}
            UiEvent::Notice(text) => {
                let _ = writeln!(self.stderr, "[info] {text}");
            }
            UiEvent::SubscriptionNotice { name, text } => {
                let _ = writeln!(self.stderr, "[event:{name}] {text}");
            }
            UiEvent::CompactionApplied => {
                let _ = writeln!(self.stderr, "[history compacted]");
            }
            UiEvent::UserChoiceRequired { prompt } => {
                let _ = writeln!(
                    self.stderr,
                    "[user choice needed] {prompt} (v1 CLI cannot answer RAP choices yet)"
                );
            }
            UiEvent::OAuthRequired { url } => {
                let _ = writeln!(self.stderr, "[oauth required] {url}");
            }
            UiEvent::RoundFinished { .. }
            | UiEvent::ProfilesUnavailable
            | UiEvent::Profiles { .. }
            | UiEvent::SessionHistory(_)
            | UiEvent::TurnFailed(_)
            | UiEvent::TurnCancelled => {}
            UiEvent::TurnFinished => {
                let _ = writeln!(self.stdout);
                let _ = self.stdout.flush();
            }
        }
    }
}
