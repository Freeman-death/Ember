//! Monochrome colour theme: the single source for brand/TUI colours.
//!
//! Ember's look is strictly monochrome (P4 r3 contract): emphasise
//! with inversion/bold/density, never hue. Brand widgets
//! ([`crate::ascii`]) paint [`BRIGHT`] on [`BG`]; the render palette
//! (`tui::render::palette`) keeps its own styles for the frame, built
//! from the same white-on-black values.

use ratatui::style::Color;

/// Canvas colour behind brand art and the splash.
pub const BG: Color = Color::Black;

/// Bright foreground for brand art (pure white, no hue).
pub const BRIGHT: Color = Color::Rgb(255, 255, 255);
