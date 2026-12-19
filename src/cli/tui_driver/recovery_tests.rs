use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ember::tui::{app::ApprovalView, Effect};
use ratatui::backend::TestBackend;

fn key(code: KeyCode) -> AppInput {
    AppInput::Key(KeyEvent::new(code, KeyModifiers::empty()))
}

fn request() -> ApprovalView {
    ApprovalView {
        tool: "write".into(),
        summary: r#"{"path":"example"}"#.into(),
        thread_id: "fixture".into(),
        tool_call_id: "call".into(),
        bound_hash: "hash".into(),
    }
}

#[test]
fn approval_requires_render_at_current_size_and_deny_is_always_available() {
    let app = FrameApp::shared(App::with_real_clock(
        ember::tui::AppConfig {
            model_label: "scripted".into(),
            context_limit: None,
            suppress_tps: true,
        },
        true,
    ));
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut draw = DrawState::default();
    {
        let mut frame = lock_app(&app);
        frame.set_viewport(Size::new(80, 24));
        frame.edit().show_approval(request());
        assert!(frame.handle_input(key(KeyCode::Char('y'))).is_empty());
    }
    assert!(draw.draw(&mut terminal, &app).unwrap());

    terminal.backend_mut().resize(60, 18);
    let mut frame = lock_app(&app);
    frame.set_viewport(Size::new(60, 18));
    assert!(frame.handle_input(key(KeyCode::Char('y'))).is_empty());
    assert!(matches!(
        frame.handle_input(key(KeyCode::Esc)).as_slice(),
        [Effect::ApprovalDecision(false)]
    ));
    frame.edit().show_approval(request());
    drop(frame);

    assert!(draw.draw(&mut terminal, &app).unwrap());
    assert!(matches!(
        lock_app(&app)
            .handle_input(key(KeyCode::Char('y')))
            .as_slice(),
        [Effect::ApprovalDecision(true)]
    ));
}
