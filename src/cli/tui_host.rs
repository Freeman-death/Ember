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
    use crossterm::event::{self, Event, KeyEvent};
    use ember::tui::{format_context_len, App, AppConfig, AppInput, Effect, ModelItem};
    use std::collections::VecDeque;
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

    // Model catalogue for /model (+ current context limit for D2).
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
    let app = Arc::new(Mutex::new(app));
    refresh_tui_snapshots(&session, &app).await;

    let (effect_tx, mut effect_rx) = tokio::sync::mpsc::unbounded_channel::<Effect>();
    let ui_shutdown = Arc::new(AtomicBool::new(false));

    // --- UI thread: terminal, keys, draws, approval polling. ---
    let ui_app = app.clone();
    let ui_effect_tx = effect_tx.clone();
    let ui_interrupt = interrupt.clone();
    let ui_slot = approval_slot.clone();
    let ui_shutdown_thread = ui_shutdown.clone();
    let ui_handle = std::thread::spawn(move || {
        use crossterm::terminal::{
            disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
        };
        use crossterm::ExecutableCommand;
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
        let mut quit = false;
        while !quit && !ui_shutdown_thread.load(Ordering::SeqCst) {
            // Drain turn events + any pending approval into App.
            let mut pending_view = None;
            if let Some(slot) = &ui_slot {
                if !ui_app.lock().map(|g| g.approval_active()).unwrap_or(false) {
                    if let Some(req) = slot.take_pending() {
                        pending_view = Some(req.view);
                    }
                }
            }
            let mut key_effects: Vec<Effect> = Vec::new();
            {
                let mut guard = lock_app(&ui_app);
                while let Ok(ev) = ui_rx.try_recv() {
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
                match eff {
                    Effect::ApprovalDecision(allow) => {
                        if let Some(slot) = &ui_slot {
                            slot.decide(if allow {
                                ember::approver::Decision::Allow
                            } else {
                                ember::approver::Decision::Deny
                            });
                        }
                    }
                    Effect::Interrupt => {
                        ui_interrupt.store(true, Ordering::SeqCst);
                    }
                    Effect::Quit => {
                        let _ = ui_effect_tx.send(Effect::Quit);
                        quit = true;
                    }
                    other => {
                        let _ = ui_effect_tx.send(other);
                    }
                }
            }
            let _ = terminal.draw(|f| {
                let area = f.area();
                let guard = lock_app(&ui_app);
                *f.buffer_mut() = ember::tui::render::render(&guard, area);
                if let Some(pos) = ember::tui::render::cursor_position(&guard, area) {
                    f.set_cursor_position(pos);
                }
            });
            // Wait briefly for the next key (bounds redraw latency).
            if let Ok(k) = key_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                let mut guard = lock_app(&ui_app);
                for eff in guard.update(AppInput::Key(k)) {
                    match eff {
                        Effect::ApprovalDecision(allow) => {
                            drop(guard);
                            if let Some(slot) = &ui_slot {
                                slot.decide(if allow {
                                    ember::approver::Decision::Allow
                                } else {
                                    ember::approver::Decision::Deny
                                });
                            }
                            break;
                        }
                        Effect::Interrupt => {
                            ui_interrupt.store(true, Ordering::SeqCst);
                        }
                        Effect::Quit => {
                            let _ = ui_effect_tx.send(Effect::Quit);
                            quit = true;
                        }
                        other => {
                            let _ = ui_effect_tx.send(other);
                        }
                    }
                }
            }
        }
        if let Some(slot) = &ui_slot {
            slot.close();
        }
        let _ = terminal.show_cursor();
        let _ = terminal.backend_mut().execute(LeaveAlternateScreen);
        let _ = disable_raw_mode();
    });

    // --- Main (LocalSet) loop: owns Session, drives turns. ---
    let mut session_opt: Option<Session> = Some(session);
    let mut turn: Option<tokio::task::JoinHandle<Option<Session>>> = None;
    let mut queued: VecDeque<Effect> = VecDeque::new();
    let mut quit = false;
    loop {
        if quit && turn.is_none() {
            break;
        }
        // Process queued effects when idle.
        if turn.is_none() {
            if let Some(eff) = queued.pop_front() {
                match eff {
                    Effect::SendPrompt(prompt) => {
                        let Some(mut s) = session_opt.take() else {
                            continue;
                        };
                        let tx = ui_tx.clone();
                        turn = Some(tokio::task::spawn_local(async move {
                            if let Err(e) = s.send_and_drive(&prompt).await {
                                let _ = tx
                                    .send(ember::tui::UiEvent::Notice(format!("turn failed: {e}")));
                                let _ = tx.send(ember::tui::UiEvent::TurnFinished);
                            }
                            Some(s)
                        }));
                        continue;
                    }
                    Effect::Quit => {
                        quit = true;
                        continue;
                    }
                    other => {
                        // Handled here with the session present.
                        handle_idle_effect(
                            other,
                            session_opt.as_ref(),
                            &selection_handle,
                            &config_handle,
                            &ui_tx,
                            &app,
                        )
                        .await;
                        continue;
                    }
                }
            }
        }
        tokio::select! {
            biased;
            eff = effect_rx.recv() => {
                match eff {
                    Some(Effect::SendPrompt(prompt)) => {
                        if turn.is_some() || session_opt.is_none() {
                            queued.push_back(Effect::SendPrompt(prompt));
                        } else {
                            let Some(mut s) = session_opt.take() else {
                                continue;
                            };
                            let tx = ui_tx.clone();
                            turn = Some(tokio::task::spawn_local(async move {
                                if let Err(e) = s.send_and_drive(&prompt).await {
                                    let _ = tx.send(ember::tui::UiEvent::Notice(format!(
                                        "turn failed: {e}"
                                    )));
                                    let _ = tx.send(ember::tui::UiEvent::TurnFinished);
                                }
                                Some(s)
                            }));
                        }
                    }
                    Some(Effect::Quit) => {
                        quit = true;
                        interrupt.store(true, Ordering::SeqCst);
                    }
                    Some(Effect::Interrupt) => {
                        interrupt.store(true, Ordering::SeqCst);
                    }
                    Some(Effect::ApprovalDecision(_)) => {
                        // Answered directly by the UI thread.
                    }
                    Some(other) => {
                        if turn.is_some() {
                            queued.push_back(other);
                        } else {
                            handle_idle_effect(
                                other,
                                session_opt.as_ref(),
                                &selection_handle,
                                &config_handle,
                                &ui_tx,
                                &app,
                            )
                            .await;
                        }
                    }
                    None => {
                        if turn.is_none() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                }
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
