/// Play the coal-ignite-smoke splash once, before the first draw of
/// the main layout. Driven by the UI thread's key-wait tick (one
/// frame per `frame_duration`, never a blocking sleep on any other
/// slice); any key skips it and is consumed. Rebuilt on resize so
/// frames always fit the current terminal size.
pub(super) fn play<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
    key_rx: &std::sync::mpsc::Receiver<ember::tui::AppInput>,
    unicode: bool,
) -> Option<ember::tui::AppInput> {
    let mut pending = None;
    use ember::ascii::{splash, AsciiArt};
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0xC0A1_5EED);
    let start = std::time::Instant::now();
    let mut anim: Option<ember::ascii::Animation> = None;
    let mut last_size: Option<(u16, u16)> = None;
    while let Ok(size) = terminal.size() {
        if last_size != Some((size.width, size.height)) {
            anim = Some(splash(size.width, size.height, unicode, seed));
            last_size = Some((size.width, size.height));
        }
        let Some(anim_ref) = &anim else { break };
        let Some(frame) = anim_ref.frame_at(start.elapsed()) else {
            break;
        };
        let wait = anim_ref.frame_duration();
        if terminal
            .draw(|f| {
                let area = f.area();
                f.render_widget(AsciiArt::new(frame), area);
            })
            .is_err()
        {
            break;
        }
        // Tick-wait for the next frame; any key skips the splash.
        match key_rx.recv_timeout(wait) {
            Ok(ember::tui::AppInput::Key(_)) => break,
            Ok(input) => {
                pending = Some(input);
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = terminal.clear();
    pending
}

#[test]
fn skip_consumes_one_key_and_preserves_paste() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ember::tui::AppInput;
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(AppInput::Key(KeyEvent::new(
        KeyCode::Char('y'),
        KeyModifiers::empty(),
    )))
    .unwrap();
    tx.send(AppInput::Paste("prompt".into())).unwrap();
    drop(tx);
    assert!(play(&mut terminal, &rx, false).is_none());
    assert!(matches!(play(&mut terminal,&rx,true),Some(AppInput::Paste(s)) if s=="prompt"));
}
