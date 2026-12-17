//! Ember ASCII brand assets and the splash animation engine.
//!
//! The mark is a diamond "coal" with a flame inside, drawn so it
//! renders in any monospace font. Every asset has an ASCII-only twin
//! (`*_ASCII`, no box-drawing or block characters) for terminals
//! whose locale lacks UTF-8 — see [`unicode_supported`]. Colours come
//! from [`crate::theme`] only: strictly monochrome, [`crate::theme::BRIGHT`]
//! on [`crate::theme::BG`].
//!
//! The splash ([`splash`]) is generated procedurally from a seeded
//! dependency-free PRNG (xoshiro-style xorshift64), so it scales to
//! any terminal size and is deterministic for a given seed. It is
//! driven by the TUI host loop's frame tick, never by sleeping.

use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use crate::theme;

/// The coal-diamond mark alone (≤ 12 cols × 6 rows).
pub const LOGO_SMALL: &str = "\
    ◇
   ◇▲◇
  ◇▲◆▲◇
   ◇▲◇
    ◇";

/// ASCII-only twin of [`LOGO_SMALL`] (no box/block characters).
pub const LOGO_SMALL_ASCII: &str = "\
    /\\
   /^^\\
  /^*^\\
   \\^^/
    \\/";

/// Mark + EMBER wordmark lockup (≤ 48 cols × 8 rows).
pub const LOGO_LOCKUP: &str = "\
    ◇    ______  __  __  ____   _____  ____
   ◇▲◇  |  ____||  \\/  |/ __ \\ |  __ \\|  _ \\
  ◇▲◆▲◇ | |__   | \\  / | |  | || |__) | |_) |
   ◇▲◇  |  __|  | |\\/| | |  | ||  _  /|  _ <
    ◇   | |____ | |  | | |__| || | \\ \\| |_) |
        |______||_|  |_|\\____/ |_|  \\_\\____/";

/// ASCII-only twin of [`LOGO_LOCKUP`].
pub const LOGO_LOCKUP_ASCII: &str = "\
    /\\  ______  __  __  ____   _____  ____
   /^^\\ |  ____||  \\/  |/ __ \\ |  __ \\|  _ \\
  /^*^\\ | |__   | \\  / | |  | || |__) | |_) |
   \\^^/ |  __|  | |\\/| | |  | ||  _  /|  _ <
    \\/  | |____ | |  | | |__| || | \\ \\| |_) |
        |______||_|  |_|\\____/ |_|  \\_\\____/";

/// Spinner frames for [`Glyph::Thinking`] (Unicode).
pub const THINKING_FRAMES_UNICODE: [&str; 4] = ["◇", "◈", "◆", "◈"];

/// Spinner frames for [`Glyph::Thinking`] (ASCII-only).
pub const THINKING_FRAMES_ASCII: [&str; 4] = ["-", "\\", "|", "/"];

/// One-line middle slices of [`LOGO_SMALL`] flickered in the status
/// bar for ~600 ms when a turn or job completes (Unicode).
pub const TASK_DONE_FRAMES_UNICODE: [&str; 3] = [" ◇▲◇ ", "◇▲◆▲◇", " ◇▲◇ "];

/// ASCII-only twin of [`TASK_DONE_FRAMES_UNICODE`].
pub const TASK_DONE_FRAMES_ASCII: [&str; 3] = ["/^^\\", "/^*^\\", "/^^\\"];

/// Splash frame rate.
pub const SPLASH_FPS: u16 = 12;

/// Splash frame count: 4 draw-in + 4 ignite + 10 smoke = 18 frames
/// ≈ 1.5 s at [`SPLASH_FPS`].
pub const SPLASH_FRAME_COUNT: usize = 18;

/// Frame shown for each 200 ms step of the thinking spinner.
pub const THINKING_FRAME_MS: u64 = 200;

/// Total task-done flicker duration.
pub const TASK_DONE_FLICKER_MS: u64 = 600;

/// Single-line state glyph (≤ 3 cols). [`Glyph::Thinking`] is the
/// animated spinner; use [`Glyph::thinking_at`] for the frame at a
/// given elapsed time. [`Glyph::as_str`] returns its first frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Thinking,
    Done,
    Approval,
    Error,
    Idle,
}

impl Glyph {
    /// The glyph as a single-line string in the requested charset.
    pub fn as_str(&self, unicode: bool) -> &'static str {
        match self {
            Glyph::Thinking => {
                if unicode {
                    THINKING_FRAMES_UNICODE[0]
                } else {
                    THINKING_FRAMES_ASCII[0]
                }
            }
            Glyph::Done => {
                if unicode {
                    "◆"
                } else {
                    "*"
                }
            }
            Glyph::Approval => {
                if unicode {
                    "▲"
                } else {
                    "^"
                }
            }
            Glyph::Error => {
                if unicode {
                    "✗"
                } else {
                    "x"
                }
            }
            Glyph::Idle => {
                if unicode {
                    "◇"
                } else {
                    "o"
                }
            }
        }
    }

    /// The thinking-spinner frame at `elapsed` (200 ms per frame).
    pub fn thinking_at(elapsed: Duration, unicode: bool) -> &'static str {
        let frames: &[&str; 4] = if unicode {
            &THINKING_FRAMES_UNICODE
        } else {
            &THINKING_FRAMES_ASCII
        };
        let idx = (elapsed.as_millis() / THINKING_FRAME_MS as u128) as usize % frames.len();
        frames[idx]
    }
}

/// The task-done flicker frame at `elapsed` since completion, or
/// `None` once the ~600 ms flicker is over.
pub fn task_done_flicker(elapsed: Duration, unicode: bool) -> Option<&'static str> {
    let frames: &[&str; 3] = if unicode {
        &TASK_DONE_FRAMES_UNICODE
    } else {
        &TASK_DONE_FRAMES_ASCII
    };
    let ms = elapsed.as_millis();
    let step = TASK_DONE_FLICKER_MS as u128 / frames.len() as u128;
    if ms >= TASK_DONE_FLICKER_MS as u128 {
        None
    } else {
        Some(frames[(ms / step.max(1)) as usize % frames.len()])
    }
}

/// Dependency-free xorshift64 PRNG (the splash smoke source).
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// One `f64` in `[0, 1)` per PRNG step (top 53 bits).
fn unit01(rng: &mut XorShift64) -> f64 {
    ((rng.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
}

fn smoke_char(level: u8, unicode: bool) -> char {
    match (level, unicode) {
        (1, true) => '░',
        (2, true) => '▒',
        (_, true) => '▓',
        (1, false) => '.',
        (2, false) => ':',
        (_, false) => '#',
    }
}

fn is_flame_cell(c: char, unicode: bool) -> bool {
    if unicode {
        c == '▲' || c == '◆'
    } else {
        c == '^' || c == '*'
    }
}

/// A pre-rendered frame sequence played at a fixed frame rate.
pub struct Animation {
    frames: Vec<String>,
    fps: u16,
}

impl Animation {
    pub fn new(frames: Vec<String>, fps: u16) -> Self {
        Self { frames, fps }
    }

    pub fn frames(&self) -> &[String] {
        &self.frames
    }

    pub fn fps(&self) -> u16 {
        self.fps
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn frame_duration(&self) -> Duration {
        if self.fps == 0 {
            Duration::MAX
        } else {
            Duration::from_secs_f64(1.0 / f64::from(self.fps))
        }
    }

    /// The frame to show at `elapsed`, or `None` when finished.
    pub fn frame_at(&self, elapsed: Duration) -> Option<&str> {
        if self.fps == 0 || self.frames.is_empty() {
            return None;
        }
        let idx = (elapsed.as_millis() * u128::from(self.fps) / 1000) as usize;
        self.frames.get(idx).map(String::as_str)
    }
}

/// Build the coal-ignite-smoke splash for a `width`×`height` terminal
/// (clamped to 80×24), at [`SPLASH_FPS`]. `seed` makes the smoke
/// deterministic: the same seed always produces identical frames.
///
/// Frames 1–4 draw the diamond outline in, 5–8 ignite the flame
/// (`.` → `'` → `*` → full flame), 9–18 raise procedural smoke that
/// spreads to fill the screen and then clears from the centre
/// outward, handing the screen back to the normal TUI.
pub fn splash(width: u16, height: u16, unicode: bool, seed: u64) -> Animation {
    let w = usize::from(width.min(80));
    let h = usize::from(height.min(24));
    if w == 0 || h == 0 {
        return Animation::new(Vec::new(), SPLASH_FPS);
    }
    let mark_src = if unicode {
        LOGO_SMALL
    } else {
        LOGO_SMALL_ASCII
    };
    let mark: Vec<Vec<char>> = mark_src.lines().map(|l| l.chars().collect()).collect();
    // Seeded smoke fields, drawn once in row-major order: `coverage`
    // in [0,1) per cell decides when smoke reaches a cell as the
    // spread threshold rises; `level_field` picks ░▒▓ / .:# density.
    // The field is taller than the screen so frames can sample it
    // shifted upward (rising smoke) without running out of rows.
    // Same seed ⇒ identical fields ⇒ identical frames.
    let field_h = h + SPLASH_FRAME_COUNT;
    let mut rng = XorShift64::new(seed);
    let coverage_field: Vec<Vec<f64>> = (0..field_h)
        .map(|_| (0..w).map(|_| unit01(&mut rng)).collect())
        .collect();
    let level_field: Vec<Vec<u8>> = (0..field_h)
        .map(|_| (0..w).map(|_| 1 + (rng.next_u64() % 3) as u8).collect())
        .collect();
    let frames = (0..SPLASH_FRAME_COUNT)
        .map(|i| splash_frame(i, w, h, &mark, unicode, &coverage_field, &level_field))
        .collect();
    Animation::new(frames, SPLASH_FPS)
}

fn splash_frame(
    idx: usize,
    w: usize,
    h: usize,
    mark: &[Vec<char>],
    unicode: bool,
    coverage_field: &[Vec<f64>],
    level_field: &[Vec<u8>],
) -> String {
    let mut grid = vec![vec![' '; w]; h];
    let mark_w = mark.iter().map(Vec::len).max().unwrap_or(0);
    let mark_h = mark.len();
    let ox = w.saturating_sub(mark_w) / 2;
    let oy = h.saturating_sub(mark_h) / 2;

    let put = |grid: &mut Vec<Vec<char>>, x: usize, y: usize, c: char| {
        if x < w && y < h {
            grid[y][x] = c;
        }
    };

    // Outline cells in row-major order (the draw-in sequence).
    let mut outline: Vec<(usize, usize, char)> = Vec::new();
    for (ry, row) in mark.iter().enumerate() {
        for (rx, &c) in row.iter().enumerate() {
            if c != ' ' && !is_flame_cell(c, unicode) {
                outline.push((ox + rx, oy + ry, c));
            }
        }
    }

    let stamp_outline = |grid: &mut Vec<Vec<char>>| {
        for &(x, y, c) in &outline {
            put(grid, x, y, c);
        }
    };

    if idx < 4 {
        // Frames 1–4: the diamond outline draws in.
        let reveal = outline.len() * (idx + 1) / 4;
        for &(x, y, c) in outline.iter().take(reveal.max(1).min(outline.len())) {
            put(&mut grid, x, y, c);
        }
    } else if idx < 8 {
        // Frames 5–8: the flame ignites (. → ' → * → full flame).
        stamp_outline(&mut grid);
        let stage = idx - 4;
        for (ry, row) in mark.iter().enumerate() {
            for (rx, &c) in row.iter().enumerate() {
                if is_flame_cell(c, unicode) {
                    let flame = match stage {
                        0 => '.',
                        1 => '\'',
                        2 => '*',
                        _ => c,
                    };
                    put(&mut grid, ox + rx, oy + ry, flame);
                }
            }
        }
    } else {
        // Frames 9–18: warm smoke rises, spreads, then clears from
        // the centre outward.
        stamp_outline(&mut grid);
        for (ry, row) in mark.iter().enumerate() {
            for (rx, &c) in row.iter().enumerate() {
                if is_flame_cell(c, unicode) {
                    put(&mut grid, ox + rx, oy + ry, c);
                }
            }
        }

        smoke(&mut grid, idx, unicode, coverage_field, level_field);
    }

    grid.iter()
        .map(|row| row.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn smoke(
    grid: &mut [Vec<char>],
    idx: usize,
    unicode: bool,
    coverage_field: &[Vec<f64>],
    level_field: &[Vec<u8>],
) {
    let h = grid.len();
    let w = grid[0].len();
    let phase = idx - 7; // 1..=10
    let coverage = if phase <= 5 {
        [0.16, 0.32, 0.48, 0.64, 0.80][phase - 1]
    } else {
        0.80
    };
    let clear_t = if phase >= 6 {
        f64::from((phase - 5) as u32) * 0.30
    } else {
        0.0
    };
    let cx = (w - 1) as f64 / 2.0;
    let cy = (h - 1) as f64 / 2.0;
    let rx = (w / 2).max(1) as f64;
    let ry = (h / 2).max(1) as f64;
    for (y, row) in grid.iter_mut().enumerate() {
        // Smoke rises: the sampled pattern drifts upward.
        let sample_y = (y + phase).min(coverage_field.len() - 1);
        let bias = 1.25 - 0.65 * (y as f64 / h.max(1) as f64);
        for (x, cell) in row.iter_mut().enumerate() {
            let dx = (x as f64 - cx) / rx;
            let dy = (y as f64 - cy) / ry;
            if (dx * dx + dy * dy).sqrt() < clear_t {
                continue; // cleared: mark/background shows through
            }
            if coverage_field[sample_y][x] < (coverage * bias).min(0.95) {
                *cell = smoke_char(level_field[sample_y][x], unicode);
            }
        }
    }
}
/// True when `locale` names a UTF-8 charset (`UTF-8` or `UTF8`,
/// case-insensitive).
pub fn locale_is_utf8(locale: &str) -> bool {
    let upper = locale.to_ascii_uppercase();
    upper.contains("UTF-8") || upper.contains("UTF8")
}

/// Unicode support from the environment: `LC_ALL` wins when set and
/// non-empty, else `LC_CTYPE`, then `LANG`; anything without UTF-8 is ASCII-only.
pub fn unicode_supported() -> bool {
    if let Ok(v) = std::env::var("LC_ALL") {
        if !v.is_empty() {
            return locale_is_utf8(&v);
        }
    }
    std::env::var("LC_CTYPE")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("LANG").ok())
        .map(|v| locale_is_utf8(&v))
        .unwrap_or(false)
}

/// Pure splash gate: the splash never plays for `--fake` runs, when
/// `EMBER_NO_SPLASH=1`, or when stdout is not a TTY (tests, pipes and
/// `--once` runs stay byte-identical — the T7 parity guarantee).
pub fn splash_enabled_with(fake: bool, env_disabled: bool, stdout_tty: bool) -> bool {
    !fake && !env_disabled && stdout_tty
}

/// [`splash_enabled_with`] with the live environment and stdout TTY
/// check applied.
pub fn splash_enabled(fake: bool) -> bool {
    use std::io::IsTerminal;
    let env_disabled = std::env::var("EMBER_NO_SPLASH").is_ok_and(|v| v == "1");
    splash_enabled_with(fake, env_disabled, std::io::stdout().is_terminal())
}

/// Ratatui widget rendering `&str` art centred in its `Rect`, in
/// `theme::BRIGHT` on `theme::BG`. Lines wider/taller than the rect
/// are clipped from the left/top edge inward (centring saturates).
pub struct AsciiArt<'a> {
    text: &'a str,
}

impl<'a> AsciiArt<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { text }
    }
}

impl Widget for AsciiArt<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let style = Style::default().fg(theme::BRIGHT).bg(theme::BG);
        buf.set_style(area, style);
        if area.width == 0 || area.height == 0 {
            return;
        }
        let lines: Vec<&str> = self.text.lines().collect();
        if lines.is_empty() {
            return;
        }
        let total_h = lines.len().min(usize::from(area.height)) as u16;
        let y0 = area.y + (area.height - total_h) / 2;
        for (i, line) in lines.iter().enumerate() {
            let y = y0 + i as u16;
            if y >= area.y + area.height {
                break;
            }
            let line_w = UnicodeWidthStr::width(*line) as u16;
            let x = area.x + area.width.saturating_sub(line_w) / 2;
            let max_w = usize::from(area.x + area.width - x);
            buf.set_stringn(x, y, line, max_w, style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn max_line_width(s: &str) -> usize {
        s.lines().map(UnicodeWidthStr::width).max().unwrap_or(0)
    }

    #[test]
    fn static_art_within_declared_bounds() {
        assert!(max_line_width(LOGO_SMALL) <= 12, "LOGO_SMALL too wide");
        assert!(LOGO_SMALL.lines().count() <= 6, "LOGO_SMALL too tall");
        assert!(max_line_width(LOGO_LOCKUP) <= 48, "LOGO_LOCKUP too wide");
        assert!(LOGO_LOCKUP.lines().count() <= 8, "LOGO_LOCKUP too tall");
        // Width is measured in columns, not bytes/chars: the lockup
        // rows must also fit when every glyph counts double-check.
        assert_eq!(max_line_width(LOGO_LOCKUP), 45);
    }

    #[test]
    fn ascii_twins_are_pure_ascii_and_in_bounds() {
        for art in [LOGO_SMALL_ASCII, LOGO_LOCKUP_ASCII] {
            assert!(art.is_ascii(), "ASCII twin must be pure ASCII: {art:?}");
            assert!(!art.contains(['░', '▒', '▓', '◇', '◆', '▲']));
        }
        assert!(max_line_width(LOGO_SMALL_ASCII) <= 12);
        assert!(LOGO_SMALL_ASCII.lines().count() <= 6);
        assert!(max_line_width(LOGO_LOCKUP_ASCII) <= 48);
        assert!(LOGO_LOCKUP_ASCII.lines().count() <= 8);
    }

    #[test]
    fn glyphs_are_single_line_and_narrow() {
        for g in [
            Glyph::Thinking,
            Glyph::Done,
            Glyph::Approval,
            Glyph::Error,
            Glyph::Idle,
        ] {
            for unicode in [true, false] {
                let s = g.as_str(unicode);
                assert!(!s.is_empty());
                assert!(!s.contains('\n'), "{g:?} glyph spans lines");
                assert!(
                    UnicodeWidthStr::width(s) <= 3,
                    "{g:?} glyph too wide: {s:?}"
                );
            }
        }
        for f in THINKING_FRAMES_UNICODE
            .iter()
            .chain(TASK_DONE_FRAMES_UNICODE.iter())
        {
            assert!(UnicodeWidthStr::width(*f) <= 12);
        }
        for f in THINKING_FRAMES_ASCII
            .iter()
            .chain(TASK_DONE_FRAMES_ASCII.iter())
        {
            assert!(f.is_ascii());
            assert!(UnicodeWidthStr::width(*f) <= 12);
        }
    }

    #[test]
    fn thinking_spinner_cycles_frames() {
        assert_eq!(Glyph::thinking_at(Duration::ZERO, true), "◇");
        assert_eq!(Glyph::thinking_at(Duration::from_millis(200), true), "◈");
        assert_eq!(Glyph::thinking_at(Duration::from_millis(400), true), "◆");
        assert_eq!(Glyph::thinking_at(Duration::from_millis(600), true), "◈");
        assert_eq!(Glyph::thinking_at(Duration::from_millis(800), true), "◇");
        assert_eq!(Glyph::thinking_at(Duration::ZERO, false), "-");
    }

    #[test]
    fn task_done_flicker_lasts_600ms() {
        assert_eq!(
            task_done_flicker(Duration::ZERO, true),
            Some(TASK_DONE_FRAMES_UNICODE[0])
        );
        assert_eq!(
            task_done_flicker(Duration::from_millis(250), true),
            Some(TASK_DONE_FRAMES_UNICODE[1])
        );
        assert_eq!(
            task_done_flicker(Duration::from_millis(500), false),
            Some(TASK_DONE_FRAMES_ASCII[2])
        );
        assert_eq!(task_done_flicker(Duration::from_millis(600), true), None);
        assert_eq!(task_done_flicker(Duration::from_secs(5), true), None);
    }

    #[test]
    fn splash_frames_within_bounds_at_test_sizes() {
        for (w, h) in [(80u16, 24u16), (40u16, 12u16)] {
            for unicode in [true, false] {
                let anim = splash(w, h, unicode, 42);
                assert_eq!(anim.fps(), SPLASH_FPS);
                assert_eq!(anim.frames().len(), SPLASH_FRAME_COUNT);
                for (i, frame) in anim.frames().iter().enumerate() {
                    for line in frame.lines() {
                        assert!(
                            UnicodeWidthStr::width(line) <= usize::from(w),
                            "frame {i} line too wide at {w}x{h}: {line:?}"
                        );
                    }
                    assert!(
                        frame.lines().count() <= usize::from(h),
                        "frame {i} too tall at {w}x{h}"
                    );
                }
            }
        }
    }

    #[test]
    fn splash_same_seed_is_identical_and_seed_matters() {
        for unicode in [true, false] {
            let a = splash(80, 24, unicode, 7);
            let b = splash(80, 24, unicode, 7);
            assert_eq!(a.frames(), b.frames(), "same seed must be identical");
            let c = splash(80, 24, unicode, 8);
            assert_ne!(
                a.frames()[12],
                c.frames()[12],
                "different seeds must differ in smoke frames"
            );
            // Draw-in/ignite frames do not depend on the seed.
            assert_eq!(a.frames()[0], c.frames()[0]);
            assert_eq!(a.frames()[7], c.frames()[7]);
        }
    }

    #[test]
    fn splash_phases_draw_ignite_and_clear() {
        let anim = splash(80, 24, true, 1);
        let f1 = &anim.frames()[0];
        let f4 = &anim.frames()[3];
        assert!(f1.contains('◇'), "frame 1 must start the outline");
        assert!(!f1.contains('▲'), "frame 1 has no flame yet");
        assert!(
            f4.contains('◇') && !f4.contains('▲'),
            "frame 4: outline, no flame"
        );
        assert!(
            anim.frames()[4].contains('.'),
            "frame 5 flame sparks as '.'"
        );
        assert!(anim.frames()[5].contains('\''), "frame 6 flame as '\\''");
        assert!(anim.frames()[6].contains('*'), "frame 7 flame as '*'");
        assert!(anim.frames()[7].contains('▲'), "frame 8: full flame");
        let peak = &anim.frames()[12]; // frame 13: smoke near-full
        assert!(
            peak.contains(['░', '▒', '▓']),
            "frame 13 must carry smoke glyphs"
        );
        let last = &anim.frames()[17]; // frame 18: cleared from centre
        let centre: String = last
            .lines()
            .nth(12)
            .unwrap_or("")
            .chars()
            .skip(36)
            .take(8)
            .collect();
        assert!(
            !centre.contains(['░', '▒', '▓']),
            "frame 18 centre must be clear, got {centre:?}"
        );
    }

    #[test]
    fn animation_frame_at_boundaries() {
        let anim = splash(40, 12, true, 3);
        assert_eq!(
            anim.frame_at(Duration::ZERO),
            Some(anim.frames()[0].as_str())
        );
        assert_eq!(
            anim.frame_at(Duration::from_millis(84)),
            Some(anim.frames()[1].as_str())
        );
        assert_eq!(
            anim.frame_at(Duration::from_millis(1499)),
            Some(anim.frames()[17].as_str())
        );
        assert_eq!(anim.frame_at(Duration::from_millis(1500)), None);
        assert_eq!(anim.frame_at(Duration::from_secs(60)), None);
    }

    #[test]
    fn locale_detection() {
        assert!(locale_is_utf8("en_US.UTF-8"));
        assert!(locale_is_utf8("de_DE.utf8"));
        assert!(locale_is_utf8("C.UTF-8"));
        assert!(!locale_is_utf8("C"));
        assert!(!locale_is_utf8("en_US.ISO-8859-1"));
        assert!(!locale_is_utf8(""));
    }

    #[test]
    fn splash_gate_truth_table() {
        assert!(splash_enabled_with(false, false, true));
        assert!(!splash_enabled_with(true, false, true), "--fake skips");
        assert!(
            !splash_enabled_with(false, true, true),
            "EMBER_NO_SPLASH=1 skips"
        );
        assert!(!splash_enabled_with(false, false, false), "non-TTY skips");
    }

    #[test]
    fn ascii_art_widget_centres_and_styles() {
        let area = Rect::new(0, 0, 20, 8);
        let mut buf = Buffer::empty(area);
        AsciiArt::new(LOGO_SMALL).render(area, &mut buf);
        let mut found_mark = false;
        for y in 0..area.height {
            for x in 0..area.width {
                let cell = &buf[(x, y)];
                if cell.symbol() == "◇" {
                    found_mark = true;
                    assert_eq!(cell.fg, theme::BRIGHT);
                    assert_eq!(cell.bg, theme::BG);
                }
            }
        }
        assert!(found_mark, "centred mark must render inside the rect");
        // Corner cell carries the theme background.
        assert_eq!(buf[(0, 0)].bg, theme::BG);
    }
}
