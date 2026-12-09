//! Terminal presentation layer (P4).
//!
//! M1 (this slice): event extraction only — [`events`] defines the
//! `UiEvent`/`UiSink` contract and [`plain_sink::PlainSink`] reproduces
//! the legacy stdout/stderr bytes exactly. No ratatui frame yet (M2).
//!
//! Binding design contract for later slices (owner-approved r3,
//! `docs/design/p4-showcases/SHOWCASES.md`): freestyle monochrome ONLY
//! (no hue/orange anywhere; emphasis = inversion/bold/density), ASCII-art
//! EMBER logo only top-left (no title/version/workspace·model line under
//! it), bare `› ` prompt (no placeholder text), no bottom-right `/help`
//! hint, no caption/annotation text inside any frame, ctx meter shows
//! `0%` from session start when the limit is known (hidden when unknown),
//! approval `esc` = deny fail-closed. These govern M2+ rendering and are
//! recorded here so M1 does not silently resurrect the P4 §1.4 palette.

pub mod events;
pub mod plain_sink;

pub use events::{UiEvent, UiSink, UsageExtra};
