//! In-process `TuiDriver` (T01 slice 6, step 1): the turn-driving
//! loop extracted verbatim from `tui_host.rs` -- identical
//! channel/event ordering, no behaviour change. The socket client
//! (`tui_client.rs`) mirrors this seam: same `UiEvent` channel into
//! the same `App`, same `Effect` handling, different transport.

use ember::agent::Session;
use ember::config::AppConfig;
use ember::tui::{App, AppInput};
use ratatui::{backend::Backend, layout::Size, Terminal};
use std::sync::{Arc, Mutex};

use super::snapshots::refresh_tui_snapshots;

/// The in-process driver: owns the `Session` between turns and runs
/// the effect loop exactly as the pre-slice-6 host did.
pub(crate) struct InProcessTuiDriver;

impl InProcessTuiDriver {
    pub(crate) async fn run(
        session: Session,
        selection_handle: Arc<Mutex<ember::provider::ModelSelection>>,
        config_handle: AppConfig,
        interrupt: Arc<std::sync::atomic::AtomicBool>,
        ui_tx: std::sync::mpsc::Sender<ember::tui::UiEvent>,
        effect_rx: tokio::sync::mpsc::UnboundedReceiver<ember::tui::Effect>,
        app: SharedApp,
    ) -> Option<Session> {
        run_tui_event_loop(
            session,
            selection_handle,
            config_handle,
            interrupt,
            ui_tx,
            effect_rx,
            app,
        )
        .await
    }
}

pub(crate) type SharedApp = Arc<Mutex<FrameApp>>;

/// Keep dirty tracking under the same lock as the state it describes.
/// All UI events, inputs and out-of-band snapshots edit through this seam.
pub(crate) struct FrameApp {
    app: App,
    dirty: bool,
    viewport: Option<Size>,
    approval_presented: bool,
}

impl FrameApp {
    pub(crate) fn shared(mut app: App) -> SharedApp {
        // Both TUI hosts pass here. COLORFGBG's last field is the background.
        let background = std::env::var("COLORFGBG").ok().and_then(|s| {
            let (_, bg) = s.rsplit_once(';')?;
            bg.parse::<u8>().ok()
        });
        app.set_light_background(matches!(background, Some(7 | 15)));
        Arc::new(Mutex::new(Self {
            app,
            dirty: true,
            viewport: None,
            approval_presented: false,
        }))
    }

    fn set_viewport(&mut self, size: Size) {
        if self.viewport != Some(size) {
            self.viewport = Some(size);
            self.approval_presented = false;
            self.edit().set_viewport(size.width, size.height);
        }
    }

    fn handle_input(&mut self, input: AppInput) -> Vec<ember::tui::Effect> {
        use crossterm::event::KeyCode;
        let approve = matches!(
            &input,
            AppInput::Key(key) if matches!(key.code, KeyCode::Char('y' | 'Y'))
        );
        if self.app.approval_active() && approve && !self.approval_presented {
            return Vec::new();
        }
        self.edit().update(input)
    }

    pub(crate) fn edit(&mut self) -> &mut App {
        self.dirty = true;
        &mut self.app
    }
}

/// Recover from a poisoned lock so a panicked holder cannot take down the UI.
pub(crate) fn lock_app(app: &SharedApp) -> std::sync::MutexGuard<'_, FrameApp> {
    match app.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Default)]
struct DrawState {
    last: Option<(Size, Option<String>, Option<String>)>,
}

impl DrawState {
    fn draw<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        shared: &SharedApp,
    ) -> std::io::Result<bool> {
        let size = terminal.size()?;
        {
            let app = lock_app(shared);
            if !app.dirty
                && self
                    .last
                    .as_ref()
                    .is_some_and(|(previous_size, previous_label, state)| {
                        *previous_size == size
                            && *state == app.app.state_segment()
                            && *previous_label == ember::tui::render::waiting_label(&app.app)
                    })
            {
                return Ok(false);
            }
        }

        let mut state = None;
        let mut waiting_label = None;
        // The terminal may clear on resize before invoking this callback
        // and flushes afterward. Hold the app lock only during composition.
        let result = terminal.draw(|f| {
            let mut app = lock_app(shared);
            let area = f.area();
            state = app.app.state_segment();
            waiting_label = ember::tui::render::waiting_label(&app.app);
            *f.buffer_mut() = ember::tui::render::render_with_waiting_label(
                &app.app,
                area,
                waiting_label.as_deref(),
            );
            if let Some(pos) = ember::tui::render::cursor_position(&app.app, area) {
                f.set_cursor_position(pos);
            }
            app.dirty = false;
        });
        match result {
            Ok(frame) => {
                let mut app = lock_app(shared);
                self.last = Some((frame.area.as_size(), waiting_label, state));
                app.approval_presented = app.app.approval_active();
                Ok(true)
            }
            Err(error) => {
                lock_app(shared).dirty = true;
                Err(error)
            }
        }
    }
}

mod splash;
pub(crate) struct UiFrameCtx {
    pub(crate) fake_model: bool,
    pub(crate) app: SharedApp,
    pub(crate) ui_rx: std::sync::mpsc::Receiver<ember::tui::UiEvent>,
    pub(crate) effect_tx: tokio::sync::mpsc::UnboundedSender<ember::tui::Effect>,
    pub(crate) interrupt: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) slot: Option<Arc<ember::tui::ApprovalSlot>>,
    pub(crate) shutdown: Arc<std::sync::atomic::AtomicBool>,
}

fn forward_ui_effect(eff: ember::tui::Effect, ctx: &UiFrameCtx, quit: &mut bool) {
    use ember::tui::Effect;
    use std::sync::atomic::Ordering;
    match eff {
        Effect::ApprovalDecision(allow) => {
            if let Some(slot) = &ctx.slot {
                slot.decide(if allow {
                    ember::approver::Decision::Allow
                } else {
                    ember::approver::Decision::Deny
                });
            }
        }
        Effect::Interrupt => {
            ctx.interrupt.store(true, Ordering::SeqCst);
        }
        Effect::Quit => {
            let _ = ctx.effect_tx.send(Effect::Quit);
            *quit = true;
        }
        other => {
            let _ = ctx.effect_tx.send(other);
        }
    }
}

fn run_ui_frame(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    ctx: &UiFrameCtx,
    input_rx: &std::sync::mpsc::Receiver<AppInput>,
    quit: &mut bool,
    draw: &mut DrawState,
) {
    use ember::tui::Effect;
    let size = terminal.size().unwrap_or_else(|_| Size::new(0, 0));
    lock_app(&ctx.app).set_viewport(size);
    let mut pending_view = None;
    if let Some(slot) = &ctx.slot {
        if !ctx
            .app
            .lock()
            .map(|g| g.app.approval_active())
            .unwrap_or(false)
        {
            if let Some(req) = slot.take_pending() {
                pending_view = Some(req.view);
            }
        }
    }
    let mut input_effects: Vec<Effect> = Vec::new();
    {
        let mut guard = lock_app(&ctx.app);
        while let Ok(ev) = ctx.ui_rx.try_recv() {
            guard.edit().update(AppInput::Ui(ev));
        }
        if let Some(view) = pending_view {
            guard.approval_presented = false;
            guard.edit().show_approval(view);
        }
        // Drain queued input without blocking long.
        while let Ok(input) = input_rx.try_recv() {
            input_effects.extend(guard.handle_input(input));
        }
    }
    for eff in input_effects {
        forward_ui_effect(eff, ctx, quit);
    }
    let _ = draw.draw(terminal, &ctx.app);
    // Wait briefly for the next input (bounds redraw latency).
    if let Ok(input) = input_rx.recv_timeout(std::time::Duration::from_millis(50)) {
        let size = terminal.size().unwrap_or_else(|_| Size::new(0, 0));
        let effects = {
            let mut guard = lock_app(&ctx.app);
            guard.set_viewport(size);
            guard.handle_input(input)
        };
        for eff in effects {
            forward_ui_effect(eff, ctx, quit);
        }
    }
}

pub(crate) fn spawn_ui_thread(ctx: UiFrameCtx) -> std::thread::JoinHandle<()> {
    use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event};
    use crossterm::terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    };
    use crossterm::ExecutableCommand;
    use std::sync::atomic::Ordering;
    std::thread::spawn(move || {
        let mut stdout = std::io::stdout();
        let _ = enable_raw_mode();
        let _ = stdout.execute(EnterAlternateScreen);
        let backend = ratatui::backend::CrosstermBackend::new(stdout);
        let mut terminal = match ratatui::Terminal::new(backend) {
            Ok(t) => t,
            Err(_) => {
                let _ = std::io::stdout().execute(LeaveAlternateScreen);
                let _ = disable_raw_mode();
                return;
            }
        };
        let _ = terminal.backend_mut().execute(EnableBracketedPaste);
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(event) = event::read() {
                let input = match event {
                    Event::Key(key) => AppInput::Key(key),
                    Event::Paste(text) => AppInput::Paste(text),
                    _ => continue,
                };
                if input_tx.send(input).is_err() {
                    break;
                }
            }
        });
        let _ = terminal.clear();
        if ember::ascii::splash_enabled(ctx.fake_model) && std::env::var_os("NO_COLOR").is_none() {
            if let Some(AppInput::Paste(text)) =
                splash::play(&mut terminal, &input_rx, ember::ascii::unicode_supported())
            {
                lock_app(&ctx.app).edit().update(AppInput::Paste(text));
            }
        }
        let mut quit = false;
        let mut draw = DrawState::default();
        while !quit && !ctx.shutdown.load(Ordering::SeqCst) {
            run_ui_frame(&mut terminal, &ctx, &input_rx, &mut quit, &mut draw);
        }
        if let Some(slot) = &ctx.slot {
            slot.close();
        }
        let _ = terminal.show_cursor();
        let _ = terminal.backend_mut().execute(DisableBracketedPaste);
        let _ = terminal.backend_mut().execute(LeaveAlternateScreen);
        let _ = disable_raw_mode();
    })
}

fn spawn_turn_task(
    mut session: Session,
    prompt: String,
) -> tokio::task::JoinHandle<Option<Session>> {
    tokio::task::spawn_local(async move {
        session.send_tui_turn(&prompt).await;
        Some(session)
    })
}

struct TuiLoopCtx<'a> {
    session_opt: &'a mut Option<Session>,
    turn: &'a mut Option<tokio::task::JoinHandle<Option<Session>>>,
    queued: &'a mut std::collections::VecDeque<ember::tui::Effect>,
    quit: &'a mut bool,
    interrupt: &'a Arc<std::sync::atomic::AtomicBool>,
    selection_handle: &'a Arc<Mutex<ember::provider::ModelSelection>>,
    config_handle: &'a AppConfig,
    ui_tx: &'a std::sync::mpsc::Sender<ember::tui::UiEvent>,
    app: &'a SharedApp,
}

async fn handle_incoming_effect(eff: ember::tui::Effect, ctx: &mut TuiLoopCtx<'_>) {
    use ember::tui::Effect;
    use std::sync::atomic::Ordering;
    match eff {
        Effect::SendPrompt(prompt) => {
            if ctx.turn.is_some() || ctx.session_opt.is_none() {
                ctx.queued.push_back(Effect::SendPrompt(prompt));
            } else if let Some(s) = ctx.session_opt.take() {
                *ctx.turn = Some(spawn_turn_task(s, prompt));
            }
        }
        Effect::Quit => {
            *ctx.quit = true;
            ctx.interrupt.store(true, Ordering::SeqCst);
        }
        Effect::Interrupt => {
            ctx.interrupt.store(true, Ordering::SeqCst);
        }
        Effect::ApprovalDecision(_) => {
            // Answered directly by the UI thread.
        }
        other => {
            if ctx.turn.is_some() {
                ctx.queued.push_back(other);
            } else {
                handle_idle_effect(
                    other,
                    ctx.session_opt.as_mut(),
                    ctx.selection_handle,
                    ctx.config_handle,
                    ctx.ui_tx,
                    ctx.app,
                )
                .await;
            }
        }
    }
}

async fn run_tui_event_loop(
    session: Session,
    selection_handle: Arc<Mutex<ember::provider::ModelSelection>>,
    config_handle: AppConfig,
    interrupt: Arc<std::sync::atomic::AtomicBool>,
    ui_tx: std::sync::mpsc::Sender<ember::tui::UiEvent>,
    mut effect_rx: tokio::sync::mpsc::UnboundedReceiver<ember::tui::Effect>,
    app: SharedApp,
) -> Option<Session> {
    use ember::tui::Effect;
    use std::collections::VecDeque;
    let mut session_opt: Option<Session> = Some(session);
    let mut turn: Option<tokio::task::JoinHandle<Option<Session>>> = None;
    let mut queued: VecDeque<Effect> = VecDeque::new();
    let mut quit = false;
    loop {
        if quit && turn.is_none() {
            break;
        }
        if turn.is_none() {
            if let Some(eff) = queued.pop_front() {
                if matches!(eff, Effect::Quit) {
                    quit = true;
                    continue;
                }
                let mut ctx = TuiLoopCtx {
                    session_opt: &mut session_opt,
                    turn: &mut turn,
                    queued: &mut queued,
                    quit: &mut quit,
                    interrupt: &interrupt,
                    selection_handle: &selection_handle,
                    config_handle: &config_handle,
                    ui_tx: &ui_tx,
                    app: &app,
                };
                handle_incoming_effect(eff, &mut ctx).await;
                continue;
            }
        }
        tokio::select! {
            biased;
            eff = effect_rx.recv() => {
                let Some(eff) = eff else {
                    if turn.is_none() { break; }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    continue;
                };
                let mut ctx = TuiLoopCtx {
                    session_opt: &mut session_opt,
                    turn: &mut turn,
                    queued: &mut queued,
                    quit: &mut quit,
                    interrupt: &interrupt,
                    selection_handle: &selection_handle,
                    config_handle: &config_handle,
                    ui_tx: &ui_tx,
                    app: &app,
                };
                handle_incoming_effect(eff, &mut ctx).await;
            }
            res = async {
                match &mut turn {
                    Some(h) => Some(h.await),
                    None => std::future::pending().await,
                }
            } => {
                turn = None;
                session_opt = res.and_then(Result::ok).flatten();
                if let Some(s) = &session_opt {
                    refresh_tui_snapshots(s, &app).await;
                }
            }
        }
    }
    session_opt
}

/// Handle a non-turn effect while the session is idle (main loop).
async fn handle_idle_effect(
    eff: ember::tui::Effect,
    session: Option<&mut Session>,
    selection_handle: &Arc<Mutex<ember::provider::ModelSelection>>,
    config_handle: &AppConfig,
    ui_tx: &std::sync::mpsc::Sender<ember::tui::UiEvent>,
    app: &SharedApp,
) {
    use ember::tui::Effect;
    let notice = |text: String| {
        let _ = ui_tx.send(ember::tui::UiEvent::Notice(text));
    };
    match eff {
        Effect::ListProfiles
        | Effect::SwitchProfile(_)
        | Effect::ResumeSession(_)
        | Effect::NewThread => {
            if let Some(s) = session {
                let (event, refresh) = ember::tui::selection_effect(s, &eff).await;
                let _ = ui_tx.send(event);
                if refresh {
                    refresh_tui_snapshots(s, app).await;
                }
            }
        }
        Effect::PersistModel {
            provider_id,
            model_id,
            ..
        } => {
            if let Ok(mut guard) = selection_handle.lock() {
                guard.provider_id = provider_id.clone();
                guard.model_id = Some(model_id.clone());
            }
            config_handle.update_settings(|settings| {
                settings.provider_id = Some(provider_id.clone());
                settings.model_id = Some(model_id.clone());
            });
        }
        Effect::StopChild(id) => {
            if let Some(s) = session {
                match s.stop_child(&id, "stopped by user via /stop").await {
                    Ok(true) => notice(format!("stopped child {id}")),
                    Ok(false) => notice(format!("child {id} was already closed")),
                    Err(e) => notice(format!("failed to stop child {id}: {e}")),
                }
            }
        }
        Effect::PurgeThread(id) => {
            if let Some(s) = session {
                match s.purge_thread_scope(&id) {
                    Ok(_) => notice(format!("purged thread {id} (tombstoned)")),
                    Err(e) => notice(format!("failed to purge thread {id}: {e}")),
                }
            }
        }
        Effect::ActivateSkill(name) => {
            if let Some(s) = session {
                match s.activate_skill_for_current_thread(&name) {
                    Ok(true) => notice(format!(
                        "skill {name} activated for this thread; applies from next resolve"
                    )),
                    Ok(false) => notice(format!("skill {name} is already active for this thread")),
                    Err(e) => notice(format!("failed to activate skill {name}: {e}")),
                }
            }
        }
        Effect::PurgeMemory(id) => {
            // Upstream fact (recorded): the store exposes only
            // thread-scope tombstone (`purge_thread_scope`); there is
            // no per-row memory tombstone API, so a single-row purge
            // cannot be done honestly from here.
            notice(format!(
                "memory row {id}: per-row purge unavailable (no tombstone API for single rows; /purge <thread> purges a whole scope)"
            ));
        }
        Effect::SendPrompt(_) | Effect::Quit | Effect::Interrupt | Effect::ApprovalDecision(_) => {}
    }
}

#[cfg(test)]
mod redraw_tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ember::tui::{app::ApprovalView, FakeClock, UiEvent};
    use ratatui::backend::TestBackend;
    use std::time::Duration;

    fn fixture() -> (Terminal<TestBackend>, SharedApp, Arc<FakeClock>) {
        let clock = Arc::new(FakeClock::new());
        let app = App::new(
            ember::tui::AppConfig {
                model_label: "test model".into(),
                context_limit: None,
                suppress_tps: true,
            },
            clock.clone(),
            true,
        );
        (
            Terminal::new(TestBackend::new(100, 30)).expect("test terminal"),
            FrameApp::shared(app),
            clock,
        )
    }

    fn key(app: &SharedApp, key: KeyCode) {
        lock_app(app)
            .edit()
            .update(AppInput::Key(KeyEvent::new(key, KeyModifiers::empty())));
    }

    fn paint(draw: &mut DrawState, terminal: &mut Terminal<TestBackend>, app: &SharedApp) -> bool {
        draw.draw(terminal, app).expect("draw succeeds")
    }

    struct ResizeBackend {
        backend: TestBackend,
        app: SharedApp,
        clock: Arc<FakeClock>,
        clears: usize,
        flushes: usize,
    }

    impl Backend for ResizeBackend {
        fn draw<'a, I>(&mut self, content: I) -> std::io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            self.backend.draw(content)
        }

        fn hide_cursor(&mut self) -> std::io::Result<()> {
            self.backend.hide_cursor()
        }

        fn show_cursor(&mut self) -> std::io::Result<()> {
            self.backend.show_cursor()
        }

        fn get_cursor_position(&mut self) -> std::io::Result<ratatui::layout::Position> {
            self.backend.get_cursor_position()
        }

        fn set_cursor_position<P: Into<ratatui::layout::Position>>(
            &mut self,
            position: P,
        ) -> std::io::Result<()> {
            self.backend.set_cursor_position(position)
        }

        fn clear(&mut self) -> std::io::Result<()> {
            let _app = self.app.try_lock().expect("app is unlocked during clear");
            self.clock.advance(Duration::from_millis(200));
            self.clears += 1;
            self.backend.clear()
        }

        fn size(&self) -> std::io::Result<Size> {
            self.backend.size()
        }

        fn window_size(&mut self) -> std::io::Result<ratatui::backend::WindowSize> {
            self.backend.window_size()
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let _app = self.app.try_lock().expect("app is unlocked during flush");
            self.flushes += 1;
            self.backend.flush()
        }
    }

    #[test]
    fn resize_clear_and_flush_leave_app_unlocked() {
        let (_, app, clock) = fixture();
        let mut terminal = Terminal::new(ResizeBackend {
            backend: TestBackend::new(100, 30),
            app: Arc::clone(&app),
            clock,
            clears: 0,
            flushes: 0,
        })
        .expect("test terminal");
        lock_app(&app)
            .edit()
            .update(AppInput::Paste("hello".into()));
        key(&app, KeyCode::Enter);
        let mut draw = DrawState::default();
        assert!(draw.draw(&mut terminal, &app).unwrap());
        terminal.backend_mut().backend.resize(60, 18);
        assert!(draw.draw(&mut terminal, &app).unwrap());
        assert_eq!(terminal.backend().clears, 1);
        assert_eq!(terminal.backend().flushes, 2);
        let buffer = terminal.backend().backend.buffer();
        let status = (0..60)
            .map(|column| buffer[(column, 17)].symbol())
            .collect::<String>();
        assert!(status.contains("thinking 0:00.2"), "{status}");
        // Clearing advanced the clock before composition. Cache the label
        // actually rendered, so the next unchanged poll can skip the draw.
        assert!(!draw.draw(&mut terminal, &app).unwrap());
    }

    #[test]
    fn unchanged_history_skips_render_until_stream_scroll_or_resize() {
        let (mut terminal, app, _) = fixture();
        let mut draw = DrawState::default();
        lock_app(&app)
            .edit()
            .update(AppInput::Ui(UiEvent::TextDelta(
                "A **bold** item with `code`.\n".repeat(1000),
            )));
        assert!(paint(&mut draw, &mut terminal, &app));
        assert!(!paint(&mut draw, &mut terminal, &app));

        lock_app(&app)
            .edit()
            .update(AppInput::Ui(UiEvent::TextDelta("last line".into())));
        assert!(paint(&mut draw, &mut terminal, &app));
        let tail = terminal.backend().buffer().clone();
        key(&app, KeyCode::PageUp);
        assert!(paint(&mut draw, &mut terminal, &app));
        assert_ne!(&tail, terminal.backend().buffer());

        terminal.backend_mut().resize(60, 18);
        assert!(paint(&mut draw, &mut terminal, &app));
        assert_eq!(
            terminal.backend().buffer().area.as_size(),
            Size::new(60, 18)
        );
        assert!(!paint(&mut draw, &mut terminal, &app));
    }

    #[test]
    fn waiting_label_tracks_clock_and_stops_ticking_at_first_content() {
        let (mut terminal, app, clock) = fixture();
        let mut draw = DrawState::default();
        lock_app(&app)
            .edit()
            .update(AppInput::Paste("hello".into()));
        key(&app, KeyCode::Enter);
        assert!(paint(&mut draw, &mut terminal, &app));
        clock.advance(Duration::from_millis(1));
        assert!(!paint(&mut draw, &mut terminal, &app));
        clock.advance(Duration::from_millis(200));
        assert!(paint(&mut draw, &mut terminal, &app));
        // After ten seconds the timer rounds to seconds. The spinner still ticks.
        clock.advance(Duration::from_millis(9800));
        assert!(paint(&mut draw, &mut terminal, &app));
        clock.advance(Duration::from_millis(200));
        assert!(paint(&mut draw, &mut terminal, &app));

        lock_app(&app)
            .edit()
            .update(AppInput::Ui(UiEvent::TextDelta("first content".into())));
        assert!(paint(&mut draw, &mut terminal, &app));
        clock.advance(Duration::from_secs(20));
        assert!(!paint(&mut draw, &mut terminal, &app));
    }

    #[test]
    fn overlay_snapshots_tool_events_and_approval_are_painted() {
        let (mut terminal, app, _) = fixture();
        let mut draw = DrawState::default();
        assert!(paint(&mut draw, &mut terminal, &app));
        lock_app(&app)
            .edit()
            .update(AppInput::Paste("/tools".into()));
        key(&app, KeyCode::Enter);
        assert!(paint(&mut draw, &mut terminal, &app));
        let overlay = terminal.backend().buffer().clone();
        lock_app(&app)
            .edit()
            .set_tools_lines(vec!["list files".into()]);
        // Opening the overlay again shows the replacement tools snapshot.
        key(&app, KeyCode::Esc);
        lock_app(&app)
            .edit()
            .update(AppInput::Paste("/tools".into()));
        key(&app, KeyCode::Enter);
        assert!(paint(&mut draw, &mut terminal, &app));
        assert_ne!(&overlay, terminal.backend().buffer());
        key(&app, KeyCode::Esc);
        assert!(paint(&mut draw, &mut terminal, &app));
        let old_model = terminal.backend().buffer().clone();
        lock_app(&app).edit().set_model("new model".into(), None);
        assert!(paint(&mut draw, &mut terminal, &app));
        assert_ne!(&old_model, terminal.backend().buffer());

        lock_app(&app)
            .edit()
            .update(AppInput::Ui(UiEvent::ToolCall {
                name: "read".into(),
                summary: "README.md".into(),
            }));
        lock_app(&app)
            .edit()
            .update(AppInput::Ui(UiEvent::ToolResult {
                name: "read".into(),
                summary: "README.md".into(),
                ok: true,
            }));
        assert!(paint(&mut draw, &mut terminal, &app));
        let compact_tool = terminal.backend().buffer().clone();
        lock_app(&app).edit().update(AppInput::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        assert!(paint(&mut draw, &mut terminal, &app));
        let tool = terminal.backend().buffer().clone();
        assert_ne!(compact_tool, tool);
        lock_app(&app).edit().show_approval(ApprovalView {
            tool: "edit".into(),
            summary: "README.md".into(),
            thread_id: "parent".into(),
            tool_call_id: "edit-1".into(),
            bound_hash: "hash".into(),
        });
        assert!(paint(&mut draw, &mut terminal, &app));
        assert_ne!(&tool, terminal.backend().buffer());
        let effects = lock_app(&app).edit().update(AppInput::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::empty(),
        )));
        assert!(matches!(
            effects.as_slice(),
            [ember::tui::Effect::ApprovalDecision(false)]
        ));
        assert!(paint(&mut draw, &mut terminal, &app));
        assert_eq!(&tool, terminal.backend().buffer());
        assert!(!paint(&mut draw, &mut terminal, &app));
    }
}

#[cfg(test)]
mod recovery_tests;
