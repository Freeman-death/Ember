use ember::agent::Session;
use ember::config::AppConfig;
use std::sync::{Arc, Mutex};

use super::snapshots::refresh_tui_snapshots;

/// UiSink bridging the agent driver to the TUI loop over a channel.
struct ChannelSink(std::sync::mpsc::Sender<ember::tui::UiEvent>);

impl ember::tui::UiSink for ChannelSink {
    fn emit(&mut self, event: ember::tui::UiEvent) {
        let _ = self.0.send(event);
    }
}

pub(crate) fn tui_tty_available() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Lock the shared TUI app, recovering from poison (the app state
/// stays consistent under the mutex; a panicked holder must not
/// take the UI loop down with it).
fn lock_app(
    app: &std::sync::Arc<std::sync::Mutex<ember::tui::App>>,
) -> std::sync::MutexGuard<'_, ember::tui::App> {
    match app.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

async fn collect_tui_model_items(
    session: &Session,
    selection: &ember::provider::ModelSelection,
) -> (Vec<ember::tui::ModelItem>, Option<usize>) {
    use ember::tui::{format_context_len, ModelItem};
    let mut model_items: Vec<ModelItem> = Vec::new();
    let mut context_limit: Option<usize> = None;
    for info in session.registry.infos().to_vec() {
        let Some(provider) = session.registry.get(&info.id) else {
            continue;
        };
        let Ok(models) =
            tokio::time::timeout(std::time::Duration::from_secs(15), provider.list_models())
                .await
                .unwrap_or_else(|_| Err("list_models timed out".into()))
        else {
            continue;
        };
        for m in models {
            let is_current = info.id == selection.provider_id
                && selection.model_id.as_deref() == Some(m.model_id.as_str());
            if is_current {
                context_limit = Some(m.context_window);
            }
            let mut meta = format!("{} ctx", format_context_len(m.context_window));
            if is_current {
                meta.push_str(" · recent");
            }
            model_items.push(ModelItem::new(
                info.id.clone(),
                m.model_id,
                meta,
                Some(m.context_window),
            ));
        }
    }
    (model_items, context_limit)
}

struct UiFrameCtx {
    app: Arc<Mutex<ember::tui::App>>,
    ui_rx: std::sync::mpsc::Receiver<ember::tui::UiEvent>,
    effect_tx: tokio::sync::mpsc::UnboundedSender<ember::tui::Effect>,
    interrupt: Arc<std::sync::atomic::AtomicBool>,
    slot: Option<Arc<ember::tui::ApprovalSlot>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    /// `--fake` (scripted provider): splash disabled (see
    /// `ember::ascii::splash_enabled`).
    fake_model: bool,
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
    key_rx: &std::sync::mpsc::Receiver<crossterm::event::KeyEvent>,
    quit: &mut bool,
) {
    use ember::tui::{AppInput, Effect};
    let mut pending_view = None;
    if let Some(slot) = &ctx.slot {
        if !ctx.app.lock().map(|g| g.approval_active()).unwrap_or(false) {
            if let Some(req) = slot.take_pending() {
                pending_view = Some(req.view);
            }
        }
    }
    let mut key_effects: Vec<Effect> = Vec::new();
    {
        let mut guard = lock_app(&ctx.app);
        while let Ok(ev) = ctx.ui_rx.try_recv() {
            guard.update(AppInput::Ui(ev));
        }
        if let Some(view) = pending_view {
            guard.show_approval(view);
        }
        // Drain queued keys without blocking long.
        while let Ok(k) = key_rx.try_recv() {
            key_effects.extend(guard.update(AppInput::Key(k)));
        }
    }
    for eff in key_effects {
        forward_ui_effect(eff, ctx, quit);
    }
    let _ = terminal.draw(|f| {
        let area = f.area();
        let guard = lock_app(&ctx.app);
        *f.buffer_mut() = ember::tui::render::render(&guard, area);
        if let Some(pos) = ember::tui::render::cursor_position(&guard, area) {
            f.set_cursor_position(pos);
        }
    });
    // Wait briefly for the next key (bounds redraw latency).
    if let Ok(k) = key_rx.recv_timeout(std::time::Duration::from_millis(50)) {
        let mut guard = lock_app(&ctx.app);
        for eff in guard.update(AppInput::Key(k)) {
            if let Effect::ApprovalDecision(allow) = eff {
                drop(guard);
                if let Some(slot) = &ctx.slot {
                    slot.decide(if allow {
                        ember::approver::Decision::Allow
                    } else {
                        ember::approver::Decision::Deny
                    });
                }
                break;
            }
            forward_ui_effect(eff, ctx, quit);
        }
    }
}

/// Play the coal-ignite-smoke splash once, before the first draw of
/// the main layout. Driven by the UI thread's key-wait tick (one
/// frame per `frame_duration`, never a blocking sleep on any other
/// slice); any key skips it and is consumed. Rebuilt on resize so
/// frames always fit the current terminal size.
fn play_splash(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    key_rx: &std::sync::mpsc::Receiver<crossterm::event::KeyEvent>,
    unicode: bool,
) {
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
            Ok(_) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = terminal.clear();
}

fn spawn_ui_thread(ctx: UiFrameCtx) -> std::thread::JoinHandle<()> {
    use crossterm::event::{self, Event, KeyEvent};
    use crossterm::terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    };
    use crossterm::ExecutableCommand;
    use std::sync::atomic::Ordering;
    std::thread::spawn(move || {
        let (key_tx, key_rx) = std::sync::mpsc::channel::<KeyEvent>();
        std::thread::spawn(move || loop {
            match event::read() {
                Ok(Event::Key(k)) => {
                    if key_tx.send(k).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        });
        let mut stdout = std::io::stdout();
        let _ = enable_raw_mode();
        let _ = stdout.execute(EnterAlternateScreen);
        let backend = ratatui::backend::CrosstermBackend::new(stdout);
        let mut terminal = match ratatui::Terminal::new(backend) {
            Ok(t) => t,
            Err(_) => {
                let _ = disable_raw_mode();
                return;
            }
        };
        let _ = terminal.clear();
        // One-time brand splash before the first main-layout draw.
        // Skipped for --fake, non-TTY stdout, and EMBER_NO_SPLASH=1
        // (tests/pipes/--once never reach this host at all).
        if ember::ascii::splash_enabled(ctx.fake_model) {
            play_splash(&mut terminal, &key_rx, ember::ascii::unicode_supported());
        }
        let mut quit = false;
        while !quit && !ctx.shutdown.load(Ordering::SeqCst) {
            run_ui_frame(&mut terminal, &ctx, &key_rx, &mut quit);
        }
        if let Some(slot) = &ctx.slot {
            slot.close();
        }
        let _ = terminal.show_cursor();
        let _ = terminal.backend_mut().execute(LeaveAlternateScreen);
        let _ = disable_raw_mode();
    })
}

fn spawn_turn_task(
    mut session: Session,
    prompt: String,
    ui_tx: std::sync::mpsc::Sender<ember::tui::UiEvent>,
) -> tokio::task::JoinHandle<Option<Session>> {
    tokio::task::spawn_local(async move {
        if let Err(e) = session.send_and_drive(&prompt).await {
            let _ = ui_tx.send(ember::tui::UiEvent::Notice(format!("turn failed: {e}")));
            let _ = ui_tx.send(ember::tui::UiEvent::TurnFinished);
        }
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
    app: &'a Arc<Mutex<ember::tui::App>>,
}

async fn handle_incoming_effect(eff: ember::tui::Effect, ctx: &mut TuiLoopCtx<'_>) {
    use ember::tui::Effect;
    use std::sync::atomic::Ordering;
    match eff {
        Effect::SendPrompt(prompt) => {
            if ctx.turn.is_some() || ctx.session_opt.is_none() {
                ctx.queued.push_back(Effect::SendPrompt(prompt));
            } else if let Some(s) = ctx.session_opt.take() {
                *ctx.turn = Some(spawn_turn_task(s, prompt, ctx.ui_tx.clone()));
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
                    ctx.session_opt.as_ref(),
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
    app: Arc<Mutex<ember::tui::App>>,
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

/// P4 M3 ratatui host loop. Threading (§10 resolved in the TUI layer):
/// `Session` is `!Send` upstream, so the turn-driving future runs as a
/// `spawn_local` task on this (LocalSet) task and owns the session
/// while running. The terminal UI runs on a dedicated std thread
/// sharing `Arc<Mutex<App>>`: it draws, reads keys, polls the
/// approval slot, and forwards effects over a tokio channel. Blocking
/// in `TuiApprover::approve_bound` on the driver task therefore never
/// blocks the UI. Returns the session for shutdown.
pub(crate) async fn run_tui(
    mut session: Session,
    approval_slot: Option<Arc<ember::tui::ApprovalSlot>>,
) -> (Option<Session>, i32) {
    use ember::tui::{App, AppConfig, Effect};
    use std::sync::atomic::{AtomicBool, Ordering};

    let (ui_tx, ui_rx) = std::sync::mpsc::channel::<ember::tui::UiEvent>();
    session.set_ui_sink(Box::new(ChannelSink(ui_tx.clone())));
    let _ = session.resume_pending_jobs().await;

    let selection = session.current_selection();
    let model_label = selection
        .model_id
        .clone()
        .unwrap_or_else(|| selection.provider_id.clone());
    let interrupt = session.interrupt_handle();
    let selection_handle = session.selection.clone();
    let config_handle = session.config.clone();

    let (model_items, context_limit) = collect_tui_model_items(&session, &selection).await;
    let no_color = std::env::var_os("NO_COLOR").is_some();
    let mut app = App::with_real_clock(
        AppConfig {
            model_label,
            context_limit,
            // F2/§4: --fake uses the scripted provider ⇒ TPS absent.
            suppress_tps: config_handle.fake_model,
        },
        no_color,
    );
    app.set_model_items(model_items);
    app.set_unicode(ember::ascii::unicode_supported());
    let app = Arc::new(Mutex::new(app));
    refresh_tui_snapshots(&session, &app).await;

    let (effect_tx, effect_rx) = tokio::sync::mpsc::unbounded_channel::<Effect>();
    let ui_shutdown = Arc::new(AtomicBool::new(false));
    let ui_handle = spawn_ui_thread(UiFrameCtx {
        app: app.clone(),
        ui_rx,
        effect_tx,
        interrupt: interrupt.clone(),
        slot: approval_slot.clone(),
        shutdown: ui_shutdown.clone(),
        fake_model: config_handle.fake_model,
    });

    let session_opt = run_tui_event_loop(
        session,
        selection_handle,
        config_handle,
        interrupt,
        ui_tx,
        effect_rx,
        app,
    )
    .await;

    ui_shutdown.store(true, Ordering::SeqCst);
    if let Some(slot) = &approval_slot {
        slot.close();
    }
    let _ = ui_handle.join();
    (session_opt, 0)
}

/// Handle a non-turn effect while the session is idle (main loop).
async fn handle_idle_effect(
    eff: ember::tui::Effect,
    session: Option<&Session>,
    selection_handle: &Arc<Mutex<ember::provider::ModelSelection>>,
    config_handle: &AppConfig,
    ui_tx: &std::sync::mpsc::Sender<ember::tui::UiEvent>,
    app: &Arc<Mutex<ember::tui::App>>,
) {
    use ember::tui::Effect;
    let notice = |text: String| {
        let _ = ui_tx.send(ember::tui::UiEvent::Notice(text));
    };
    match eff {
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
        Effect::ResumeSession(id) => {
            // Honesty rule (P4 §5): `thread_handle` attach exists
            // upstream, but the Session supervisor is bound to the
            // launch root and attach replays history into the handle
            // stream; an in-process swap is not safe in this slice.
            // Persist the choice and say so plainly.
            config_handle.update_settings(|s| s.thread_id = Some(id.clone()));
            let short: String = id.chars().take(8).collect();
            notice(format!(
                "session {short} saved — restart Ember to resume it (in-process switch not supported)"
            ));
        }
        Effect::NewThread => {
            config_handle.update_settings(|s| s.thread_id = None);
            notice(
                "saved thread cleared — restart Ember for a new thread (history kept)".to_string(),
            );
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
    let _ = app;
}
