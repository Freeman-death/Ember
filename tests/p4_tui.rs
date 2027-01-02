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
    let mut app = App::new(
        AppConfig {
            model_label: "deepseek/deepseek-chat".into(),
            context_limit: Some(128_000),
            suppress_tps: false,
        },
        clock.clone(),
        no_color,
    );
    app.set_viewport(120, 40);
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
            suppress_tps: true,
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
    assert_eq!(got[23], "deepseek/deepseek-chat · ctx 0%");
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

// ---- P4 M3 acceptance tests (T2/T3/T4/T8/T10) ----

use ember::approver::{bound_args_hash, Approver, Decision};
use ember::tui::app::{ApprovalView, ContextSegment, ContextSnapshot, MemoryItem, SessionItem};
use ember::tui::{ApprovalSlot, TuiApprover, UsageExtra};
use std::time::Duration;

fn ctrl_key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

fn usage(input: u64, output: u64, total: u64) -> UsageExtra {
    UsageExtra {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cached_input_tokens: 0,
    }
}

/// T2: scripted streaming turn — chunks render incrementally, collapsed
/// tool line, after RoundFinished the bottom line shows fixture TPS
/// exactly (84 tok / 2.0s = 42 tok/s); zero-token fixture ⇒ TPS absent.
#[test]
fn t2_streaming_metrics_tps_and_absent_when_zero() {
    let (mut app, clock) = fixture_app(false);
    let fx = submit(&mut app, "fix the failing test in Cargo.toml");
    assert_eq!(fx.len(), 1, "prompt sent");
    assert!(app.busy());
    // Waiting state: ticking TTFT timer from the fake clock (§4).
    clock.advance(Duration::from_millis(1500));
    let got = rows(&render(&app, 80, 24));
    assert!(got[23].contains("thinking 0:01.5"), "bottom: {}", got[23]);
    assert!(!got[23].contains("tok/s"), "no TPS before reported tokens");

    app.update_ui(UiEvent::TextDelta("Found it — reading now.".into()));
    clock.advance(Duration::from_millis(500));
    app.update_ui(UiEvent::ToolCall {
        name: "read".into(),
        summary: "\"Cargo.toml\"".into(),
    });
    app.update_ui(UiEvent::ToolResult {
        name: "read".into(),
        summary: "\"Cargo.toml\"".into(),
        ok: true,
    });
    app.update_ui(UiEvent::TextDelta("Patching.".into()));
    let got = rows(&render(&app, 80, 24));
    assert!(
        got.iter().any(|r| r.contains("✓ read Cargo.toml")),
        "{got:?}"
    );
    assert!(got.iter().any(|r| r.contains("Patching.")), "{got:?}");

    app.update_ui(UiEvent::RoundFinished {
        usage: Some(usage(22956, 84, 23040)),
        ttft: Duration::from_millis(1500),
        stream: Duration::from_secs(2),
    });
    assert_eq!(app.last_tps(), Some(42.0));
    let got = rows(&render(&app, 120, 40));
    assert_eq!(got[39], "deepseek/deepseek-chat · 42 tok/s · ctx ▓░░░ 18%");
    assert_eq!(app.rounds().len(), 1);
    assert_eq!(app.rounds()[0].ttft, Duration::from_millis(1500));

    // Zero-token fixture ⇒ TPS segment absent, never filler.
    let (mut app2, _c2) = fixture_app(false);
    submit(&mut app2, "hello");
    app2.update_ui(UiEvent::TextDelta("hi".into()));
    app2.update_ui(UiEvent::RoundFinished {
        usage: Some(usage(10, 0, 10)),
        ttft: Duration::from_millis(100),
        stream: Duration::from_secs(1),
    });
    assert_eq!(app2.last_tps(), None);
    let got2 = rows(&render(&app2, 80, 24));
    assert!(!got2[23].contains("tok/s"), "bottom: {}", got2[23]);
}

/// F2 regression (QA t_f14c4e2b, §4): scripted/--fake App suppresses
/// TPS even with synthetic usage — no absurd tok/s on the bottom line
/// or in the round record; usage itself is still recorded.
#[test]
fn t2_fake_app_suppresses_tps_per_spec_section4() {
    let clock = Arc::new(FakeClock::new());
    let mut app = App::new(
        AppConfig {
            model_label: "scripted/ember-test".into(),
            context_limit: Some(128_000),
            suppress_tps: true,
        },
        clock,
        false,
    );
    submit(&mut app, "read file shots-fixture.txt");
    app.update_ui(UiEvent::TextDelta("hi".into()));
    app.update_ui(UiEvent::RoundFinished {
        usage: Some(usage(10, 5, 15)),
        ttft: Duration::from_millis(1),
        stream: Duration::from_millis(1),
    });
    assert_eq!(app.last_tps(), None, "§4: TPS absent in --fake");
    assert_eq!(app.rounds()[0].tps, None);
    assert_eq!(app.rounds()[0].usage.map(|u| u.output_tokens), Some(5));
    let got = rows(&render(&app, 80, 24));
    assert!(!got[23].contains("tok/s"), "bottom: {}", got[23]);
}

fn golden_context_snapshot() -> ContextSnapshot {
    let seg = |label: &str, bytes: usize| ContextSegment {
        label: label.to_string(),
        bytes,
    };
    ContextSnapshot {
        segments: vec![
            seg("System prompt", 12_400),
            seg("Scoped memory (3 rows)", 3_100),
            seg("Activated skills", 6_200),
            seg("Skill catalogue", 1_800),
            seg("Tool definitions", 9_600),
            seg("Conversation history (12 msgs)", 21_900),
        ],
        compacted_away_bytes: 0,
    }
}

/// T3: /context numbers reconcile with the S4 golden fixture (bytes sum
/// 55,000 B; ≈tokens at 4 chars/token labeled `≈`; unknown-limit state
/// shows the exact unknown line and no invented percent).
#[test]
fn t3_context_overlay_reconciles_and_unknown_limit() {
    let snapshot = golden_context_snapshot();
    assert_eq!(snapshot.total_bytes(), 55_000);
    assert_eq!(ContextSnapshot::approx_tokens(55_000), 13_750);

    let (mut app, _clock) = fixture_app(false);
    app.set_context_snapshot(snapshot.clone());
    submit(&mut app, "/context");
    let got = rows(&render(&app, 120, 40));
    let want = golden("s4-context-120x40.txt");
    for i in [0usize, 1, 3, 5, 6, 7, 8, 9, 10, 12, 13] {
        assert_eq!(got[i], want[i], "context row {i}");
    }
    assert_eq!(got[39], want[39]);
    app.update_key(key(KeyCode::Esc));

    // /status is an alias for /context (§5).
    submit(&mut app, "/status");
    let got = rows(&render(&app, 120, 40));
    assert_eq!(got[0], "/context");
    app.update_key(key(KeyCode::Esc));

    // Unknown limit: first-class state, no meter percent invented.
    let clock = Arc::new(FakeClock::new());
    let mut app = App::new(
        AppConfig {
            model_label: "scripted/ember-test".into(),
            context_limit: None,
            suppress_tps: true,
        },
        clock,
        false,
    );
    app.set_context_snapshot(snapshot);
    submit(&mut app, "/context");
    let got = rows(&render(&app, 80, 24));
    let want = golden("s4-context-unknown-80x24.txt");
    assert_eq!(got[3], want[3], "bar row");
    assert_eq!(got[5], want[5], "first segment row");
    assert!(
        got[12].contains("context limit unknown for this model"),
        "headroom row: {}",
        got[12]
    );
    assert!(!got[12].contains('%'), "no invented percent: {}", got[12]);
    assert_eq!(got[23], "esc close · alt+c");
}

/// F1 regression (QA t_f14c4e2b): at 80x24 the Headroom row must not
/// clip mid-word and the ≈ footnote must render (wrapped if needed).
#[test]
fn t3_context_80x24_headroom_wraps_and_footnote_renders() {
    let (mut app, _clock) = fixture_app(false);
    app.set_context_snapshot(golden_context_snapshot());
    submit(&mut app, "/context");
    let got = rows(&render(&app, 80, 24));
    for (i, row) in got.iter().enumerate() {
        assert!(
            row.chars().count() <= 80,
            "row {i} exceeds 80 cols: {row:?}"
        );
    }
    // Whitespace-normalized join: wrapped lines rejoin to full text.
    let joined: String = got
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        joined.contains("limit 128,000 tok (provider) · used ≈13,750 tok est · 10.7%"),
        "headroom fully rendered (no clipped word): {joined}"
    );
    assert!(
        joined.contains(
            "≈tokens estimated at 4 chars/token; provider-reported usage is exact in /usage"
        ),
        "≈ footnote renders at 80x24: {joined}"
    );
    assert_eq!(got[23], "esc close · alt+c");
}

fn approval_fixture() -> ApprovalView {
    let summary = "write {\"path\": \"src/agent.rs\", \"content\": \"let cfg = load().ok_or(eyre!(\\\"no config\\\"))?;\"}";
    ApprovalView {
        tool: "write".into(),
        summary: summary.to_string(),
        thread_id: "thread-1".into(),
        tool_call_id: "call-1".into(),
        bound_hash: bound_args_hash("write", summary, "thread-1", "call-1"),
    }
}

/// T4 (App side): dialog shows full args; `y` allows, `n` denies,
/// Esc denies fail-closed (D3).
#[test]
fn t4_approval_dialog_keys_and_full_args() {
    let (mut app, _clock) = fixture_app(false);
    submit(&mut app, "apply the manifest fix");
    app.show_approval(approval_fixture());
    assert!(app.approval_active());
    let got = rows(&render(&app, 120, 40));
    let joined = got.join("\n");
    assert!(joined.contains("approve write?"), "dialog header");
    assert!(joined.contains("src/agent.rs"), "path hint");
    assert!(joined.contains("no config"), "full args content shown");
    assert!(joined.contains("full args shown — nothing truncated"));
    assert!(joined.contains("esc deny — fail-closed"));
    assert!(
        joined.contains('┌') && joined.contains('└'),
        "dialog border"
    );

    // Esc = deny (fail-closed).
    let fx = app.update_key(key(KeyCode::Esc));
    assert_eq!(fx, vec![Effect::ApprovalDecision(false)]);
    assert!(!app.approval_active());

    // y = allow.
    app.show_approval(approval_fixture());
    let fx = app.update_key(key(KeyCode::Char('y')));
    assert_eq!(fx, vec![Effect::ApprovalDecision(true)]);
    assert!(!app.approval_active());

    // n = deny.
    app.show_approval(approval_fixture());
    let fx = app.update_key(key(KeyCode::Char('n')));
    assert_eq!(fx, vec![Effect::ApprovalDecision(false)]);
}

/// F3 regression (QA t_f14c4e2b): an `edit` approval renders a +/-
/// diff above the dialog (dialog sits over a diff, §8 S3).
#[test]
fn t4_edit_approval_dialog_sits_over_diff() {
    let (mut app, _clock) = fixture_app(false);
    submit(&mut app, "edit file shots-fixture.txt");
    let summary = "edit {\"path\":\"shots-fixture.txt\",\"old_string\":\"fixture content for p4 shots\",\"new_string\":\"updated fixture content for p4 shots\"}";
    app.show_approval(ApprovalView {
        tool: "edit".into(),
        summary: summary.to_string(),
        thread_id: "thread-1".into(),
        tool_call_id: "call-9".into(),
        bound_hash: bound_args_hash("edit", summary, "thread-1", "call-9"),
    });
    let got = rows(&render(&app, 80, 24));
    let minus = got
        .iter()
        .position(|r| r.contains("- fixture content for p4 shots"))
        .expect("diff - line above dialog");
    let plus = got
        .iter()
        .position(|r| r.contains("+ updated fixture content for p4 shots"))
        .expect("diff + line above dialog");
    let dlg = got
        .iter()
        .position(|r| r.contains("approve edit?"))
        .expect("dialog header");
    assert!(
        minus < dlg && plus < dlg,
        "diff {minus}/{plus} above dialog {dlg}"
    );
    assert!(
        got.iter().any(|r| r.contains("shots-fixture.txt")),
        "path shown"
    );
}

/// T4 (approver side): TuiApprover blocks for the UI decision and
/// writes the pre-P4 bound audit line (same hash/format); ask-mode
/// overlong args deny without a dialog (P1 rule intact).
#[test]
fn t4_tui_approver_audit_golden_and_overlong_deny() {
    let dir = tempfile::tempdir().expect("tempdir");
    let audit_path = dir.path().join("approvals.log");
    let slot = Arc::new(ApprovalSlot::new());
    let approver = Arc::new(TuiApprover {
        mode: "ask".into(),
        audit_path: Some(audit_path.clone()),
        slot: slot.clone(),
    });
    let view = approval_fixture();
    let summary = view.summary;
    let a = approver.clone();
    let summary_thread = summary.clone();
    let handle =
        std::thread::spawn(move || a.approve_bound("write", &summary_thread, "thread-1", "call-1"));
    // UI side: wait for the pending request, feed it to an App, press y.
    let app_clock = Arc::new(FakeClock::new());
    let mut app = App::new(
        AppConfig {
            model_label: "deepseek/deepseek-chat".into(),
            context_limit: Some(128_000),
            suppress_tps: false,
        },
        app_clock,
        false,
    );
    app.set_viewport(120, 40);
    let mut taken = None;
    for _ in 0..200 {
        if let Some(req) = slot.take_pending() {
            taken = Some(req);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let req = taken.expect("approval request published");
    assert!(req.bound);
    assert_eq!(req.view.summary, summary, "full args reach the dialog");
    app.show_approval(req.view);
    let fx = app.update_key(key(KeyCode::Char('y')));
    assert_eq!(fx, vec![Effect::ApprovalDecision(true)]);
    slot.decide(Decision::Allow);
    assert_eq!(handle.join().expect("approver thread"), Decision::Allow);

    let lines = std::fs::read_to_string(&audit_path).expect("audit");
    let want_hash = bound_args_hash("write", &summary, "thread-1", "call-1");
    assert!(
        lines.contains(&format!(
            "tool=write thread=thread-1 call=call-1 decision=allow hash={want_hash} args={summary}"
        )),
        "audit line must equal pre-P4 bound format:\n{lines}"
    );

    // Overlong ask-mode args: denied without prompting (no pending).
    let long = format!("write {}", "x".repeat(600));
    assert_eq!(
        approver.approve_bound("write", &long, "thread-1", "call-2"),
        Decision::Deny
    );
    assert!(slot.take_pending().is_none(), "no dialog for overlong args");
    let lines = std::fs::read_to_string(&audit_path).expect("audit");
    assert!(
        lines.contains("thread=thread-1 call=call-2 decision=deny"),
        "{lines}"
    );
}

/// T8: ctrl+c idle (clear→exit), ctrl+c streaming (interrupt, partial
/// kept), esc restores scroll, ctrl+l / ctrl+g / ctrl+o toggles.
#[test]
fn t8_keys_interrupt_toggles_and_scroll_restore() {
    let (mut app, clock) = fixture_app(false);
    // ctrl+c idle: first clears input, second within 1s exits.
    type_str(&mut app, "draft text");
    let fx = app.update_key(ctrl_key(KeyCode::Char('c')));
    assert!(fx.is_empty());
    assert_eq!(app.input(), "");
    let fx = app.update_key(ctrl_key(KeyCode::Char('c')));
    assert_eq!(fx, vec![Effect::Quit]);

    // ctrl+c streaming: interrupt effect; partial text kept.
    let (mut app, _c) = fixture_app(false);
    submit(&mut app, "do the thing");
    app.update_ui(UiEvent::TextDelta("partial answer".into()));
    let fx = app.update_key(ctrl_key(KeyCode::Char('c')));
    assert_eq!(fx, vec![Effect::Interrupt]);
    app.update_ui(UiEvent::TurnFinished);
    assert!(!app.busy());
    let got = rows(&render(&app, 80, 24));
    assert!(got.iter().any(|r| r.contains("partial answer")), "{got:?}");

    // esc overlay close restores identical scroll/render.
    let before = rows(&render(&app, 80, 24));
    app.update_key(key(KeyCode::PageUp));
    let scrolled = rows(&render(&app, 80, 24));
    app.update_key(key(KeyCode::Char('?'))); // help (input empty)
    assert!(app.overlay_is_help());
    app.update_key(key(KeyCode::Esc));
    assert!(!app.overlay_is_help());
    let after = rows(&render(&app, 80, 24));
    assert_eq!(after, scrolled, "scroll preserved across overlay");
    let _ = before;

    // ctrl+l clears the visible transcript only (logo empty state).
    app.update_key(ctrl_key(KeyCode::Char('l')));
    let got = rows(&render(&app, 80, 24));
    assert!(
        got.iter().any(|r| r.contains("______")),
        "logo back: {got:?}"
    );

    // ctrl+g toggles thinking visibility exactly.
    let (mut app, _c) = fixture_app(false);
    submit(&mut app, "think");
    app.update_ui(UiEvent::ThinkingDelta("secret reasoning".into()));
    let got = rows(&render(&app, 80, 24));
    assert!(!got.join("\n").contains("secret"), "hidden by default");
    app.update_key(ctrl_key(KeyCode::Char('g')));
    let got = rows(&render(&app, 80, 24));
    assert!(got.join("\n").contains("secret"), "ctrl+g reveals");
    app.update_key(ctrl_key(KeyCode::Char('g')));
    let got = rows(&render(&app, 80, 24));
    assert!(!got.join("\n").contains("secret"), "second press hides");

    // ctrl+o toggles tool detail (full summary) exactly.
    let (mut app, _c) = fixture_app(false);
    app.update_ui(UiEvent::ToolCall {
        name: "write".into(),
        summary: "{\"path\": \"a.rs\", \"content\": \"full detail payload here\"}".into(),
    });
    let got = rows(&render(&app, 80, 24));
    assert!(
        got.iter().any(|r| r.contains("· write a.rs")),
        "collapsed: {got:?}"
    );
    app.update_key(ctrl_key(KeyCode::Char('o')));
    let got = rows(&render(&app, 80, 24));
    assert!(
        got.iter().any(|r| r.contains("full detail payload here")),
        "detail shown: {got:?}"
    );
    app.update_key(ctrl_key(KeyCode::Char('o')));
    let got = rows(&render(&app, 80, 24));
    assert!(
        !got.iter().any(|r| r.contains("full detail payload here")),
        "detail hidden again: {got:?}"
    );
    let _ = clock;
}

/// T10: thinking buffers during a turn, invisible by default, ctrl+g
/// reveals, second press hides; hidden thinking never enters
/// transcript history lines.
#[test]
fn t10_thinking_buffered_hidden_never_in_transcript() {
    let (mut app, _clock) = fixture_app(false);
    submit(&mut app, "ponder this");
    let len_before = app.transcript_len();
    app.update_ui(UiEvent::ThinkingDelta("deep secret thought ".into()));
    app.update_ui(UiEvent::ThinkingDelta("more thought".into()));
    assert_eq!(
        app.transcript_len(),
        len_before,
        "thinking not in transcript"
    );
    let got = rows(&render(&app, 80, 24));
    assert!(!got.join("\n").contains("deep secret"), "hidden default");
    app.update_key(ctrl_key(KeyCode::Char('g')));
    let got = rows(&render(&app, 80, 24));
    assert!(got.join("\n").contains("deep secret thought"), "revealed");
    assert_eq!(
        app.transcript_len(),
        len_before,
        "still not a transcript line"
    );
    app.update_key(ctrl_key(KeyCode::Char('g')));
    let got = rows(&render(&app, 80, 24));
    assert!(!got.join("\n").contains("deep secret"), "hidden again");
}

/// M3 overlays: /usage, /sessions, /memory, /tools, /skills render
/// host-supplied data; sessions/memory keys emit host effects.
#[test]
fn m3_overlays_render_and_effects() {
    let (mut app, _clock) = fixture_app(false);
    app.set_usage_lines(vec![
        "this thread: 3 calls · in 100 tok · out 50 tok · cost —".into(),
    ]);
    app.set_sessions(vec![
        SessionItem {
            id: "aaaaaaaa-bbbb".into(),
            title: "fix the tests".into(),
            updated_label: "12 msgs".into(),
            msg_count: 12,
            is_current: true,
        },
        SessionItem {
            id: "ccccdddd-eeee".into(),
            title: "older work".into(),
            updated_label: "3 msgs".into(),
            msg_count: 3,
            is_current: false,
        },
    ]);
    app.set_memory_items(vec![MemoryItem {
        id: 7,
        key: "editor".into(),
        value: "prefers tabs in Rust".into(),
        age_label: "2d".into(),
    }]);
    app.set_tools_lines(vec![
        "read  ·  auto".into(),
        "write  ·  approval unless allow".into(),
    ]);
    app.set_skills_lines(vec!["demo: a demo skill (/tmp/demo)".into()]);

    submit(&mut app, "/usage");
    let got = rows(&render(&app, 80, 24));
    assert!(
        got.iter().any(|r| r.contains("this thread: 3 calls")),
        "{got:?}"
    );
    app.update_key(key(KeyCode::Esc));

    submit(&mut app, "/sessions");
    let got = rows(&render(&app, 80, 24));
    assert!(got.iter().any(|r| r.contains("fix the tests")), "{got:?}");
    assert!(
        got.iter().any(|r| r.contains("enter open · esc close")),
        "in-place session controls shown: {got:?}"
    );
    assert_eq!(got.join("\n").matches("12 msgs").count(), 1);
    app.update_key(key(KeyCode::Down));
    let fx = app.update_key(key(KeyCode::Enter));
    assert_eq!(fx, vec![Effect::ResumeSession("ccccdddd-eeee".into())]);

    submit(&mut app, "/memory");
    let got = rows(&render(&app, 80, 24));
    assert!(got.iter().any(|r| r.contains("prefers tabs")), "{got:?}");
    let fx = app.update_key(key(KeyCode::Char('p')));
    assert_eq!(fx, vec![Effect::PurgeMemory(7)]);
    app.update_key(key(KeyCode::Esc));

    submit(&mut app, "/tools");
    let got = rows(&render(&app, 80, 24));
    assert!(
        got.iter().any(|r| r.contains("approval unless allow")),
        "{got:?}"
    );
    app.update_key(key(KeyCode::Esc));

    submit(&mut app, "/skills");
    let got = rows(&render(&app, 80, 24));
    assert!(got.iter().any(|r| r.contains("demo skill")), "{got:?}");
    app.update_key(key(KeyCode::Esc));

    // Arg commands emit host effects.
    let fx = submit(&mut app, "/stop child-1");
    assert_eq!(fx, vec![Effect::StopChild("child-1".into())]);
    let fx = submit(&mut app, "/skill demo");
    assert_eq!(fx, vec![Effect::ActivateSkill("demo".into())]);
    let fx = submit(&mut app, "/new");
    assert_eq!(fx, vec![Effect::NewThread]);
}

/// Command menu: typing `/` filters fuzzily; enter on a no-arg row
/// runs it; esc dismisses without submitting.
#[test]
fn command_menu_filter_and_confirm() {
    let (mut app, _clock) = fixture_app(false);
    app.set_model_items(model_items());
    type_str(&mut app, "/mo");
    assert!(app.menu_active());
    let got = rows(&render(&app, 80, 24));
    assert!(
        got.iter().any(|r| r.contains("/model")),
        "menu rows: {got:?}"
    );
    // Enter confirms /model → picker opens.
    app.update_key(key(KeyCode::Enter));
    assert!(app.overlay_is_model());
    app.update_key(key(KeyCode::Esc));
    assert!(!app.overlay_is_model());
}

/// T11 (harness contract): `scripts/p4-shots.sh` drives the real binary
/// via tmux `capture-pane` at 80×24/120×40/200×50 for S1–S8, writes PNGs
/// plus a manifest carrying binary version + git SHA + terminal size +
/// scenario steps, and exits non-zero on any missing/blank shot (the
/// `--verify` path). The live capture itself runs on a host with
/// tmux+Pillow (QA gate, §8); here we pin the contract surface so it
/// cannot silently drift, and pin the M4 `--classic` removal at the
/// binary level (unknown argument, exit != 0).
#[test]
fn t11_harness_contract_and_classic_removed() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = std::fs::read_to_string(root.join("scripts/p4-shots.sh"))
        .expect("scripts/p4-shots.sh must exist (T11)");
    for needle in [
        "capture-pane",
        "80 24",
        "120 40",
        "200 50",
        "s1-cold-start",
        "s2-streaming",
        "s3-approval",
        "s4-context",
        "s5-model",
        "s6-help",
        "s7-narrow",
        "s8-denied",
        "manifest",
        "binary_version",
        "git_sha",
        "steps:",
        "--verify",
        "shots/p4",
    ] {
        assert!(script.contains(needle), "p4-shots.sh missing {needle:?}");
    }
    assert!(
        script.contains("exit 1"),
        "harness must exit non-zero on failure"
    );
    let render = root.join("scripts/p4_shots_render.py");
    assert!(render.is_file(), "{}", render.display());

    // M4 exit evidence: the transitional flag is gone.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ember"))
        .arg("--classic")
        .output()
        .expect("run ember --classic");
    assert!(!out.status.success(), "--classic must be rejected");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("unknown argument: --classic"),
        "expected unknown-argument rejection, got: {combined}"
    );
}

#[test]
fn paste_multiline_unicode_waits_for_enter_and_sends_once() {
    use ember::tui::AppInput;
    let (mut app, _) = fixture_app(false);
    let block = "  café\n東京\n🦀 end\n";
    assert!(app
        .update(AppInput::Paste("  café\r\n東京\r🦀 end\n".into()))
        .is_empty());
    assert_eq!(app.input(), block);
    let screen = rows(&render(&app, 60, 18)).join("\n");
    for marker in ["café", "東", "京", "end"] {
        assert!(screen.contains(marker), "{screen}");
    }
    let effects = app.update_key(key(KeyCode::Enter));
    assert!(matches!(effects.as_slice(), [Effect::SendPrompt(text)] if text == block));
    let transcript = rows(&render(&app, 60, 18));
    assert!(
        transcript.windows(3).any(|lines| lines[0].contains("café")
            && lines[1].contains('東')
            && lines[2].contains("end")),
        "{transcript:?}"
    );
    assert_eq!(app.input(), "");
    assert!(app.update(AppInput::Paste("busy".into())).is_empty());
    assert_eq!(app.input(), "");
}

#[test]
fn paste_edits_at_cursor_and_cannot_answer_approval() {
    use ember::tui::AppInput;
    let (mut app, _) = fixture_app(false);
    app.update_key(key(KeyCode::Char('界')));
    app.update_key(key(KeyCode::Left));
    assert!(app.update(AppInput::Paste("?é\n".into())).is_empty());
    app.update_key(key(KeyCode::Char('!')));
    assert_eq!(app.input(), "?é\n!界");
    app.show_approval(approval_fixture());
    assert!(app.update(AppInput::Paste("y\n".into())).is_empty());
    assert!(app.approval_active());
    assert!(matches!(
        app.update_key(key(KeyCode::Esc)).as_slice(),
        [Effect::ApprovalDecision(false)]
    ));
    app.update_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT));
    assert!(app.overlay_is_model());
    assert!(app.update(AppInput::Paste("overlay".into())).is_empty());
    assert_eq!(app.input(), "?é\n!界");
}

#[test]
fn paste_multiline_slash_text_is_literal_and_control_codes_are_inert() {
    use ember::tui::AppInput;
    let (mut app, _) = fixture_app(false);
    assert!(app
        .update(AppInput::Paste("/quit\n\tcode\x03\x1b".into()))
        .is_empty());
    let effects = app.update_key(key(KeyCode::Enter));
    assert!(matches!(effects.as_slice(), [Effect::SendPrompt(text)] if text == "/quit\n\tcode"));
}

#[test]
fn paste_cursor_tracks_trailing_newline_and_edits() {
    use ember::tui::{render::cursor_position, AppInput};
    let (mut app, _) = fixture_app(false);
    app.update(AppInput::Paste("  café\n東京\n🦀 end\n".into()));
    let area = render(&app, 60, 18).area;
    assert_eq!(cursor_position(&app, area), Some((2, 15)));
    app.update_key(key(KeyCode::Backspace));
    assert_eq!(cursor_position(&app, area), Some((8, 15)));
    type_str(&mut app, "界");
    assert_eq!(cursor_position(&app, area), Some((10, 15)));
}

#[test]
fn paste_cursor_follows_wrapped_word_when_scrolling_back() {
    use ember::tui::{render::cursor_position, AppInput};
    let (mut app, _) = fixture_app(false);
    app.update(AppInput::Paste("a\nb\nc\nd\n12345 hello\nf\ng".into()));
    let screen = render(&app, 12, 18);
    assert_eq!(cursor_position(&app, screen.area), Some((3, 15)));
    assert_eq!(rows(&screen)[15], "  g");
    for _ in 0..8 {
        app.update_key(key(KeyCode::Left));
    }
    let screen = render(&app, 12, 18);
    assert_eq!(rows(&screen)[15], "  hello");
    assert_eq!(cursor_position(&app, screen.area), Some((3, 15)));
    type_str(&mut app, "!");
    assert_eq!(rows(&render(&app, 12, 18))[15], "  h!ello");
    assert_eq!(cursor_position(&app, screen.area), Some((4, 15)));
    app.update_key(key(KeyCode::Home));
    assert_eq!(cursor_position(&app, screen.area), Some((2, 11)));
    assert_eq!(rows(&render(&app, 12, 18))[11], "› a");
}

#[test]
fn paste_user_transcript_keeps_muted_foreground() {
    use ember::tui::AppInput;
    for (text, expected) in [
        ("hello", &["› hello"][..]),
        ("first\nsecond", &["› first", "  second"]),
        ("hello world", &["› hello", "world"]),
        ("abcdefghijkl", &["›", "abcdefghij", "kl"]),
    ] {
        let (mut app, _) = fixture_app(false);
        app.update(AppInput::Paste(text.into()));
        app.update_key(key(KeyCode::Enter));
        let screen = render(&app, 10, 18);
        assert_eq!(&rows(&screen)[..expected.len()], expected);
        for (y, line) in expected.iter().enumerate() {
            for (x, ch) in line.chars().enumerate() {
                if ch != ' ' {
                    assert_eq!(
                        screen[(x as u16, y as u16)].fg,
                        Color::Rgb(176, 176, 176),
                        "{text:?} at ({x}, {y})"
                    );
                }
            }
        }
    }
}

#[test]
fn paste_cursor_tracks_wide_character_across_hard_wrap_and_resize() {
    use ember::tui::{render::cursor_position, AppInput};
    let (mut app, _) = fixture_app(false);
    app.update(AppInput::Paste("abc\n123456789界x".into()));
    let narrow = render(&app, 12, 18);
    assert_eq!(narrow[(2, 15)].symbol(), "界");
    assert_eq!(cursor_position(&app, narrow.area), Some((5, 15)));
    app.update_key(key(KeyCode::Left));
    assert_eq!(cursor_position(&app, narrow.area), Some((4, 15)));
    let wide = render(&app, 60, 18);
    assert_eq!(cursor_position(&app, wide.area), Some((13, 15)));
    assert_eq!(wide[(13, 15)].symbol(), "x");
}

#[test]
fn issue_40_slash_prefix_tab_and_no_model_matches() {
    let (mut app, _) = fixture_app(false);
    type_str(&mut app, "/he");
    assert_eq!(app.menu_matches().first(), Some(&"/help"));
    assert!(app.update_key(key(KeyCode::Tab)).is_empty());
    assert_eq!(app.input(), "/help");
    assert!(!app.overlay_is_help());
    app.update_key(key(KeyCode::Enter));
    assert!(app.overlay_is_help());
    app.update_key(key(KeyCode::Esc));
    app.set_model_items(model_items());
    submit(&mut app, "/model");
    type_str(&mut app, "zzzzz");
    let screen = rows(&render(&app, 36, 12)).join("\n");
    assert!(screen.contains("No matches"));
    assert!(!screen.contains("enter"));
}

#[test]
fn issue_40_empty_composer_history_and_small_footer() {
    let (mut app, _) = fixture_app(false);
    let screen = rows(&render(&app, 36, 12)).join("\n");
    assert!(screen.contains("Type a message"));
    assert!(screen.contains("? help"));
    submit(&mut app, "previous prompt");
    app.update_ui(UiEvent::TurnFinished);
    app.update_key(key(KeyCode::Up));
    assert_eq!(app.input(), "previous prompt");
    app.update_key(key(KeyCode::Down));
    assert_eq!(app.input(), "");
    type_str(&mut app, "draft");
    app.update_key(key(KeyCode::Up));
    assert_eq!(app.input(), "previous prompt");
    app.update_key(key(KeyCode::Down));
    assert_eq!(app.input(), "draft");
}

#[test]
fn issue_40_job_status_uses_actual_label() {
    let (mut app, _) = fixture_app(false);
    app.update_ui(UiEvent::ToolCall {
        name: "run_delayed_job".into(),
        summary: r#"{"label":"proof","delay_secs":2}"#.into(),
    });
    assert!(rows(&render(&app, 60, 18))
        .join("\n")
        .contains("Waiting for job: proof"));
}

#[test]
fn issue_40_approval_scrolls_and_resizing_preserves_deny() {
    let (mut app, _) = fixture_app(false);
    app.show_approval(ApprovalView {
        tool: "run_delayed_job".into(),
        summary: format!(
            "run_delayed_job {{\"label\":\"{} review-end\"}}",
            "x".repeat(200)
        ),
        ..approval_fixture()
    });
    app.set_viewport(36, 12);
    let initial = rows(&render(&app, 36, 12)).join("\n");
    assert!(initial.contains("y approve · n/esc deny"));
    assert!(!initial.contains("path:"));
    assert!(!initial.contains("review-end"));
    for _ in 0..3 {
        app.update_key(key(KeyCode::PageDown));
    }
    let scrolled = rows(&render(&app, 36, 12)).join("\n");
    assert!(scrolled.contains("review-end"));
    assert!(scrolled.contains("y approve · n/esc deny"));
    app.set_viewport(20, 6);
    assert!(rows(&render(&app, 20, 6))
        .join("\n")
        .contains("Terminal too small"));
    assert!(app.update_key(key(KeyCode::Char('y'))).is_empty());
    assert!(app.approval_active());
    assert_eq!(
        app.update_key(key(KeyCode::Esc)),
        [Effect::ApprovalDecision(false)]
    );
}

#[test]
fn issue_40_usage_formats_utc_dates_without_changing_counts() {
    let (mut app, _) = fixture_app(false);
    app.set_usage_lines(vec![
        "day -1: 1 calls · in 2 tok · out 3 tok".into(),
        "day 11016: 4 calls · in 5 tok · out 6 tok".into(),
    ]);
    submit(&mut app, "/usage");
    let screen = rows(&render(&app, 80, 24)).join("\n");
    assert!(screen.contains("1969-12-31 UTC: 1 calls · in 2 tok · out 3 tok"));
    assert!(screen.contains("2000-02-29 UTC: 4 calls · in 5 tok · out 6 tok"));
}

#[test]
fn issue_40_provider_failure_restores_draft_and_cancel_releases_busy_state() {
    let (mut app, _) = fixture_app(false);
    submit(&mut app, "retry this");
    app.update_ui(UiEvent::TurnFailed("Provider unavailable".into()));
    assert!(!app.busy());
    assert_eq!(app.input(), "retry this");
    app.update_key(key(KeyCode::Enter));
    assert_eq!(
        app.update_key(ctrl_key(KeyCode::Char('c'))),
        [Effect::Interrupt]
    );
    assert!(rows(&render(&app, 36, 12))
        .join("\n")
        .contains("Cancelling…"));
    app.update_ui(UiEvent::TurnCancelled);
    assert!(!app.busy());
    assert!(rows(&render(&app, 36, 12)).join("\n").contains("Cancelled"));
}

#[test]
fn issue_40_session_history_replaces_transcript_and_recall() {
    let (mut app, _) = fixture_app(false);
    submit(&mut app, "old conversation");
    app.update_ui(UiEvent::TurnFinished);
    app.update_ui(UiEvent::SessionHistory(vec![
        ember::tui::HistoryMessage {
            is_user: true,
            text: "saved prompt".into(),
        },
        ember::tui::HistoryMessage {
            is_user: false,
            text: "saved reply".into(),
        },
    ]));
    let restored = rows(&render(&app, 60, 18)).join("\n");
    assert!(restored.contains("saved prompt"));
    assert!(restored.contains("saved reply"));
    assert!(!restored.contains("old conversation"));
    app.update_key(key(KeyCode::Up));
    assert_eq!(app.input(), "saved prompt");
    app.update_key(key(KeyCode::Down));
    assert!(app.input().is_empty());
    app.update_ui(UiEvent::SessionHistory(Vec::new()));
    assert_eq!(app.transcript_len(), 0);
    assert!(app.input().is_empty());
}

#[test]
fn issue_40_session_history_keeps_a_prompt_already_sent_to_that_session() {
    let (mut app, _) = fixture_app(false);
    assert_eq!(
        submit(&mut app, "new prompt"),
        [Effect::SendPrompt("new prompt".into())]
    );
    app.update_ui(UiEvent::SessionHistory(vec![ember::tui::HistoryMessage {
        is_user: false,
        text: "prior reply".into(),
    }]));
    let restored = rows(&render(&app, 60, 18)).join("\n");
    assert!(restored.contains("prior reply"));
    assert!(restored.contains("new prompt"));
    assert!(app.busy());
}

#[test]
fn issue_40_session_history_preserves_a_draft_typed_during_switch() {
    let (mut app, _) = fixture_app(false);
    assert_eq!(submit(&mut app, "/new"), [Effect::NewThread]);
    type_str(&mut app, "new draft");
    app.update_ui(UiEvent::SessionHistory(Vec::new()));
    assert_eq!(app.input(), "new draft");
    assert_eq!(app.transcript_len(), 0);
}

#[test]
fn issue_40_enter_honors_selection_over_exact_command() {
    let (mut app, _) = fixture_app(false);
    app.set_skills_lines(vec!["demo skill".into()]);
    type_str(&mut app, "/skill");
    app.update_key(key(KeyCode::Down));
    let menu = rows(&render(&app, 80, 24)).join("\n");
    assert!(menu.contains("› /skills"));
    app.update_key(key(KeyCode::Enter));
    assert!(rows(&render(&app, 80, 24))
        .join("\n")
        .contains("demo skill"));
}

#[test]
fn profile_picker_highlights_current_and_confirms_or_cancels() {
    let (mut app, _) = fixture_app(false);
    for confirm in [false, true] {
        assert_eq!(submit(&mut app, "/profile"), vec![Effect::ListProfiles]);
        app.update_ui(UiEvent::Profiles {
            ids: vec!["default".into(), "focused".into()],
            active: "focused".into(),
        });
        assert!(rows(&render(&app, 80, 24))
            .iter()
            .any(|line| line.contains("focused") && line.contains("active")));
        if confirm {
            app.update_key(key(KeyCode::Up));
            assert_eq!(
                app.update_key(key(KeyCode::Enter)),
                vec![Effect::SwitchProfile("default".into())]
            );
        } else {
            assert!(app.update_key(key(KeyCode::Esc)).is_empty());
        }
    }
}

#[test]
fn compact_start_and_help_fit_short_or_narrow_terminals() {
    let (mut app, _) = fixture_app(false);
    for (w, h) in [(28, 9), (80, 9), (28, 24)] {
        let screen = rows(&render(&app, w, h));
        assert_eq!(screen[0], "EMBER");
        assert!(screen.iter().any(|row| row.contains("? help")));
    }
    app.set_viewport(28, 9);
    app.update_key(key(KeyCode::Char('?')));
    let screen = rows(&render(&app, 28, 9));
    assert!(screen[8].contains("esc close"));
    assert!(screen[8].contains("scroll"));
}

#[test]
fn overlay_paging_stops_at_last_page_and_reverses_immediately() {
    for command in ["/tools", "/context", "/usage", "/help"] {
        let (mut app, _) = fixture_app(false);
        app.set_context_snapshot(golden_context_snapshot());
        let lines: Vec<_> = (0..19).map(|i| format!("item {i}")).collect();
        app.set_tools_lines(lines.clone());
        app.set_usage_lines(lines);
        app.set_viewport(36, 9);
        submit(&mut app, command);
        if command == "/tools" {
            app.update_key(key(KeyCode::PageDown));
            assert_eq!(rows(&render(&app, 36, 9))[2], "item 6");
            app.update_key(key(KeyCode::PageUp));
            assert_eq!(rows(&render(&app, 36, 9))[2], "item 0");
        }
        for _ in 0..10 {
            app.update_key(key(KeyCode::PageDown));
        }
        let last = rows(&render(&app, 36, 9));
        assert!(!last[7].is_empty(), "{command} {last:?}");
        if matches!(command, "/tools" | "/usage") {
            assert_eq!(last[7], "item 18");
        }
        app.update_key(key(KeyCode::Up));
        assert_ne!(rows(&render(&app, 36, 9)), last, "{command}");
        app.set_viewport(120, 40);
        let resized = rows(&render(&app, 120, 40));
        assert!(resized[0].contains(command), "{command} {resized:?}");
        if command == "/tools" {
            assert_eq!(resized[2], "item 0");
        }
    }
}

#[test]
fn tools_resize_without_input_does_not_restore_stale_scroll() {
    let (mut app, _) = fixture_app(false);
    app.set_tools_lines((0..19).map(|i| format!("item {i}")).collect());
    app.set_viewport(36, 9);
    submit(&mut app, "/tools");
    for _ in 0..3 {
        app.update_key(key(KeyCode::PageDown));
    }
    assert_eq!(rows(&render(&app, 36, 9))[2], "item 13");
    app.set_viewport(80, 24);
    assert_eq!(rows(&render(&app, 80, 24))[2], "item 0");
    app.set_viewport(36, 9);
    assert_eq!(rows(&render(&app, 36, 9))[2], "item 0");
}

#[test]
fn tools_wraps_policy_without_losing_the_last_row() {
    let (mut app, _) = fixture_app(false);
    app.set_viewport(36, 9);
    app.set_tools_lines(vec![
        "run_delayed_job  ·  approval unless allow".into(),
        "two".into(),
        "three".into(),
        "four".into(),
        "five".into(),
        "six".into(),
    ]);
    submit(&mut app, "/tools");
    let first = rows(&render(&app, 36, 9));
    assert_eq!(first[3], "allow");
    assert!(first[8].contains("scroll"));
    app.update_key(key(KeyCode::PageDown));
    assert_eq!(rows(&render(&app, 36, 9))[7], "six");
}

#[test]
fn standard_terminal_shows_command_descriptions_and_shortcuts_together() {
    let (mut app, _) = fixture_app(false);
    app.set_viewport(80, 24);
    app.update_key(key(KeyCode::Char('?')));
    let help = rows(&render(&app, 80, 24));
    assert!(help[2].contains("commands") && help[2].contains("shortcuts"));
    assert!(help[4].contains("pick model") && help[4].contains("enter send"));
    assert!(help
        .iter()
        .any(|row| row.contains("alt+m/c/u/s/r overlays")));
    assert!(help.iter().any(|row| row.contains("/skill <name>")));
    assert!(!help[23].contains("scroll"));
    app.update_key(key(KeyCode::Esc));
    type_str(&mut app, "/");
    let menu = rows(&render(&app, 80, 24));
    let model = menu.iter().find(|row| row.contains("pick model")).unwrap();
    let context = menu
        .iter()
        .find(|row| row.contains("context analysis"))
        .unwrap();
    let column = |line: &str, text: &str| line.split(text).next().unwrap().chars().count();
    assert_eq!(
        column(model, "pick model"),
        column(context, "context analysis")
    );
    assert_eq!(column(model, "alt+m"), column(context, "alt+c"));
    assert!(model.contains("alt+m"));
}

const PREVIEW_SIZES: [(u16, u16); 5] = [(28, 9), (36, 9), (40, 12), (60, 16), (80, 24)];

fn assert_frame(buf: &Buffer, unicode: bool, plain: bool, accent: Option<Color>) {
    for c in &buf.content {
        assert_eq!(c.bg, Color::Reset);
        assert!(!c.modifier.contains(ratatui::style::Modifier::REVERSED));
        if plain {
            assert_eq!(c.fg, Color::Reset);
            assert!(c.modifier.is_empty());
        }
        if !unicode {
            assert!(c.symbol().is_ascii(), "{c:?}");
        }
        if let Color::Rgb(r, g, b) = c.fg {
            if r != g || g != b {
                assert_eq!(Some(c.fg), accent);
            }
        }
    }
}

fn assert_cue(buf: &Buffer, label: &str, color: Color) {
    let screen = rows(buf);
    let (y, line) = screen
        .iter()
        .enumerate()
        .find(|(_, line)| line.contains(label))
        .unwrap_or_else(|| panic!("{label} missing in {screen:?}"));
    let start = line.split_once(label).unwrap().0.chars().count();
    for x in start..start + label.chars().count() {
        assert_eq!(buf[(x as u16, y as u16)].fg, color, "{label} at {x},{y}");
    }
}

#[test]
fn foreground_menu_and_semantic_cues() {
    for (w, h) in PREVIEW_SIZES {
        for locale in ["en_US.UTF-8", "C"] {
            let unicode = ember::ascii::locale_is_utf8(locale);
            for (plain, light, mint, red) in [
                (
                    false,
                    false,
                    Color::Rgb(57, 255, 182),
                    Color::Rgb(255, 119, 119),
                ),
                (false, true, Color::Rgb(0, 107, 77), Color::Rgb(180, 35, 24)),
                (true, false, Color::Reset, Color::Reset),
                (true, true, Color::Reset, Color::Reset),
            ] {
                let (mut app, _) = fixture_app(plain);
                app.set_viewport(w, h);
                app.set_unicode(unicode);
                app.set_light_background(light);
                let start = render(&app, w, h);
                assert_frame(&start, unicode, plain, None);
                if w >= 40 {
                    assert_eq!(rows(&start)[..6], ember::tui::render::LOGO_ROWS);
                } else {
                    assert_eq!(rows(&start)[0], "EMBER");
                }
                type_str(&mut app, "/");
                let marker = if unicode { "›" } else { ">" };
                for cmd in ["/model", "/context"] {
                    let menu = render(&app, w, h);
                    assert!(menu.content.iter().all(|c| c.bg == Color::Reset));
                    assert_frame(&menu, unicode, plain, None);
                    assert!(rows(&menu)
                        .iter()
                        .any(|line| line.starts_with(&format!("{marker} {cmd}"))));
                    app.update_key(key(KeyCode::Down));
                }
                app.update_key(key(KeyCode::Esc));
                app.show_approval(approval_fixture());
                let request = render(&app, w, h);
                assert_frame(&request, unicode, plain, Some(mint));
                assert_cue(&request, "REQUEST: approve write?", mint);
                assert_cue(
                    &request,
                    if unicode {
                        "y approve · n/esc deny"
                    } else {
                        "y approve | n/esc deny"
                    },
                    mint,
                );
                assert!(app.update_key(key(KeyCode::Enter)).is_empty());
                assert_eq!(
                    app.update_key(key(KeyCode::Esc)),
                    [Effect::ApprovalDecision(false)]
                );
                app.update_ui(UiEvent::TurnFailed("offline".into()));
                let error = render(&app, w, h);
                assert_frame(&error, unicode, plain, Some(red));
                assert_cue(&error, "ERROR: offline", red);
            }
        }
    }
}

#[test]
fn progress_input_and_model_text_cannot_claim_semantic_styles() {
    for (w, h) in PREVIEW_SIZES {
        for unicode in [false, true] {
            let (mut app, _) = fixture_app(false);
            app.set_viewport(w, h);
            app.set_unicode(unicode);
            type_str(&mut app, "ERROR: user");
            assert_frame(&render(&app, w, h), unicode, false, None);
            app.update_key(key(KeyCode::Enter));
            let busy = render(&app, w, h);
            assert!(rows(&busy).last().unwrap().contains("thinking"));
            assert_frame(&busy, unicode, false, None);
            app.update_ui(UiEvent::TextDelta("ERROR: model".into()));
            app.update_ui(UiEvent::Notice("REQUEST: notice".into()));
            let neutral = render(&app, w, h);
            assert!(rows(&neutral).join("\n").contains("ERROR: model"));
            assert_frame(&neutral, unicode, false, None);
            app.update_ui(UiEvent::ToolResult {
                name: "read".into(),
                summary: "missing".into(),
                ok: false,
            });
            assert_cue(
                &render(&app, w, h),
                "read missing",
                Color::Rgb(255, 119, 119),
            );
        }
    }
}

#[test]
fn c_locale_help_and_wrapped_tool_pages_keep_all_rows_on_resize() {
    let (mut app, _) = fixture_app(true);
    app.set_unicode(ember::ascii::locale_is_utf8("C"));
    app.set_viewport(28, 9);
    app.update_key(key(KeyCode::Char('?')));
    let help = render(&app, 28, 9);
    assert_frame(&help, false, true, None);
    assert_eq!(rows(&help)[8], "esc close | Up/Dn scroll");
    for _ in 0..5 {
        app.update_key(key(KeyCode::PageDown));
    }
    assert_eq!(rows(&render(&app, 28, 9))[7], "esc close");
    app.update_key(key(KeyCode::Esc));
    app.set_viewport(36, 9);
    let mut lines: Vec<_> = (0..17).map(|i| format!("item {i}")).collect();
    lines[6] = "run_delayed_job  ·  approval unless allow".into();
    app.set_tools_lines(lines);
    submit(&mut app, "/tools");
    app.update_key(key(KeyCode::PageDown));
    let page = render(&app, 36, 9);
    assert_frame(&page, false, true, None);
    assert_eq!(
        rows(&page)[2..8],
        [
            "run_delayed_job  |  approval unless",
            "allow",
            "item 7",
            "item 8",
            "item 9",
            "item 10"
        ]
    );
    for _ in 0..5 {
        app.update_key(key(KeyCode::PageDown));
    }
    assert_eq!(rows(&render(&app, 36, 9))[2], "item 11");
    app.set_viewport(60, 12);
    assert_eq!(rows(&render(&app, 60, 12))[2], "item 8");
    app.update_key(key(KeyCode::Up));
    assert_eq!(rows(&render(&app, 60, 12))[2], "item 7");
}
