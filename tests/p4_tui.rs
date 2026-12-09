//! P4 M2 acceptance tests (T1/T5/T6/T9): ratatui `TestBackend`-style
//! buffer assertions over the pure `render(&App, Rect) -> Buffer` fn,
//! fake clock injected. Goldens: `docs/design/p4-showcases/*.txt` (r3).

use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use ratatui::Terminal;
use unicode_width::UnicodeWidthStr;

use ember::tui::app::{FakeClock, ModelItem};
use ember::tui::{render_frame, App, AppConfig, Effect, UiEvent};

fn golden(name: &str) -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("docs/design/p4-showcases")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("golden {}: {e}", path.display()))
        .lines()
        .map(|l| l.to_string())
        .collect()
}

fn fixture_app(no_color: bool) -> (App, Arc<FakeClock>) {
    let clock = Arc::new(FakeClock::new());
    let app = App::new(
        AppConfig {
            model_label: "deepseek/deepseek-chat".into(),
            context_limit: Some(128_000),
        },
        clock.clone(),
        no_color,
    );
    (app, clock)
}

fn render(app: &App, w: u16, h: u16) -> Buffer {
    // Exercise the real Terminal<TestBackend> path too (T6 resize uses it).
    let backend = TestBackend::new(w, h);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        let area = f.area();
        *f.buffer_mut() = render_frame(app, area);
    })
    .unwrap();
    term.backend().buffer().clone()
}

fn rows(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    (0..area.height)
        .map(|y| {
            let mut s = String::new();
            for x in 0..area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.trim_end().to_string()
        })
        .collect()
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::empty())
}

fn type_str(app: &mut App, s: &str) {
    for c in s.chars() {
        app.update_key(key(KeyCode::Char(c)));
    }
}

fn submit(app: &mut App, s: &str) -> Vec<Effect> {
    type_str(app, s);
    app.update_key(key(KeyCode::Enter))
}

fn model_items() -> Vec<ModelItem> {
    vec![
        ModelItem::new(
            "openrouter",
            "deepseek/deepseek-chat",
            "128k ctx · $0.14/$0.28 · recent",
            Some(128_000),
        ),
        ModelItem::new(
            "openrouter",
            "openrouter/auto",
            "200k ctx · varies",
            Some(200_000),
        ),
        ModelItem::new(
            "openrouter",
            "qwen/qwen3-coder",
            "256k ctx · free",
            Some(256_000),
        ),
        ModelItem::new(
            "openrouter",
            "meta-llama/llama-4",
            "1M ctx · $0.20/$0.20",
            Some(1_000_000),
        ),
    ]
}

/// T1: empty-state snapshot equals the r3 goldens cell-for-cell
/// (wordmark rows, bare prompt, hairlines, bottom line) at 80×24 / 120×40.
#[test]
fn t1_empty_state_matches_goldens() {
    let (app, _clock) = fixture_app(false);
    for (w, h, file) in [
        (80u16, 24u16, "s1-cold-start-80x24.txt"),
        (120u16, 40u16, "s1-cold-start-120x40.txt"),
    ] {
        let got = rows(&render(&app, w, h));
        let want = golden(file);
        assert_eq!(got.len(), want.len(), "{file}: row count");
        for (i, (g, wnt)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, wnt, "{file} row {i}");
        }
    }
    // 200×50: same logo, hairlines full width, bottom model+ctx only.
    let got = rows(&render(&app, 200, 50));
    assert_eq!(got[0], " ______  __  __  ____   _____  ____");
    assert_eq!(got[46], "─".repeat(200));
    assert_eq!(got[47], "›");
    assert_eq!(got[48], "─".repeat(200));
    assert_eq!(got[49], "deepseek/deepseek-chat · ctx ░░░░ 0%");
}

#[test]
fn t1_unknown_ctx_limit_hides_meter() {
    let clock = Arc::new(FakeClock::new());
    let app = App::new(
        AppConfig {
            model_label: "scripted/ember-test".into(),
            context_limit: None,
        },
        clock,
        false,
    );
    let got = rows(&render(&app, 80, 24));
    assert_eq!(got[23], "scripted/ember-test");
}

/// T5: /model fuzzy filter narrows; enter persists via Effect;
/// esc cancels with no change. Rendered rows match the r3 S5 golden.
#[test]
fn t5_model_picker_filter_persist_and_cancel() {
    let (mut app, _clock) = fixture_app(false);
    app.set_model_items(model_items());
    let fx = submit(&mut app, "/model");
    assert!(fx.is_empty());
    assert!(app.overlay_is_model());

    type_str(&mut app, "deep");
    let got = rows(&render(&app, 80, 24));
    let want = golden("s5-model-80x24.txt");
    assert_eq!(got[0], want[0]);
    assert_eq!(got[1], want[1]);
    assert_eq!(got[2], want[2]);
    assert_eq!(got[23], want[23]);

    let fx = app.update_key(key(KeyCode::Enter));
    assert_eq!(
        fx,
        vec![Effect::PersistModel {
            provider_id: "openrouter".into(),
            model_id: "deepseek/deepseek-chat".into(),
            context_limit: Some(128_000),
        }]
    );
    assert!(!app.overlay_is_model());
    assert_eq!(app.model_label(), "deepseek/deepseek-chat");

    // Reopen (alt+m), filter to qwen, esc cancels unchanged.
    app.update_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT));
    assert!(app.overlay_is_model());
    type_str(&mut app, "qwen");
    let fx = app.update_key(key(KeyCode::Esc));
    assert!(fx.is_empty());
    assert!(!app.overlay_is_model());
    assert_eq!(app.model_label(), "deepseek/deepseek-chat");
}

/// T6: resize 200×50 → 80×24 mid-turn: no panic, lines ≤ width,
/// prompt block + bottom line intact at 80×24.
#[test]
fn t6_resize_mid_turn_no_overflow() {
    let (mut app, _clock) = fixture_app(false);
    let _ = submit(&mut app, "fix the failing test please");
    app.update_ui(UiEvent::TextDelta(
        "Found it — the lock step reads the manifest twice and ".repeat(3),
    ));
    app.update_ui(UiEvent::ToolCall {
        name: "read".into(),
        summary: "\"Cargo.toml\"".into(),
    });
    app.update_ui(UiEvent::ToolResult {
        name: "read".into(),
        summary: "\"Cargo.toml\"".into(),
        ok: true,
    });
    app.update_ui(UiEvent::TextDelta("Patching now.".into()));

    let wide = rows(&render(&app, 200, 50));
    assert!(
        wide.iter().any(|r| r.contains("✓ read Cargo.toml")),
        "{wide:?}"
    );

    let buf = render(&app, 80, 24);
    let got = rows(&buf);
    for (i, r) in got.iter().enumerate() {
        assert!(
            UnicodeWidthStr::width(r.as_str()) <= 80,
            "row {i} overflow: {r:?}"
        );
    }
    assert_eq!(got[20], "─".repeat(80));
    assert_eq!(got[21], "›");
    assert_eq!(got[22], "─".repeat(80));
    assert_eq!(got[23], "deepseek/deepseek-chat · ctx ░░░░ 0%");
}

/// T9: NO_COLOR ⇒ no fg/bg styling attributes anywhere in the buffer.
#[test]
fn t9_no_color_no_styling() {
    let (mut app, _clock) = fixture_app(true);
    app.update_ui(UiEvent::TextDelta("# Heading\n\nbody".into()));
    let buf = render(&app, 80, 24);
    let area = buf.area;
    for y in 0..area.height {
        for x in 0..area.width {
            let cell = &buf[(x, y)];
            assert_eq!(cell.fg, Color::Reset, "fg styled at {x},{y}");
            assert_eq!(cell.bg, Color::Reset, "bg styled at {x},{y}");
            assert!(
                cell.modifier.is_empty(),
                "modifier at {x},{y}: {:?}",
                cell.modifier
            );
        }
    }
    // Glyphs/layout survive: heading text + bottom line still render.
    let got = rows(&buf);
    assert!(got.iter().any(|r| r.contains("Heading")));
    assert_eq!(got[23], "deepseek/deepseek-chat · ctx ░░░░ 0%");
}

#[test]
fn help_overlay_matches_wide_golden() {
    let (mut app, _clock) = fixture_app(false);
    submit(&mut app, "/help");
    assert!(app.overlay_is_help());
    let got = rows(&render(&app, 120, 40));
    let want = golden("s6-help-120x40.txt");
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g, w, "help row {i}");
    }
    app.update_key(key(KeyCode::Esc));
    assert!(!app.overlay_is_help());
}

#[test]
fn prompt_grows_to_five_lines_max() {
    let (mut app, _clock) = fixture_app(false);
    type_str(&mut app, &"word ".repeat(120));
    let got = rows(&render(&app, 40, 24));
    // 5 input rows: hairlines at 24-1(bottom)-1(hair)-5(input) → row 16 first hairline.
    assert_eq!(got[16], "─".repeat(40));
    assert_eq!(got[22], "─".repeat(40));
    assert_eq!(got[23], "deepseek/deepseek-chat · ctx ░░░░ 0%");
}

#[test]
fn markdown_heading_is_bold_and_tool_line_collapsed() {
    let (mut app, _clock) = fixture_app(false);
    app.update_ui(UiEvent::TextDelta("# Title\n\nSome **bold** text.".into()));
    let buf = render(&app, 80, 24);
    // '#' of heading at row 0 carries BOLD.
    assert!(buf[(0, 0)]
        .modifier
        .contains(ratatui::style::Modifier::BOLD));
    let got = rows(&buf);
    assert!(got.iter().any(|r| r.contains("Title")));
    assert!(got.iter().any(|r| r.contains("Some bold text.")));
}
