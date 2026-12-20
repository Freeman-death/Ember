use ember::agent::Session;
use std::sync::Arc;

use super::snapshots::refresh_tui_snapshots;
use super::tui_driver::FrameApp;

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

async fn collect_tui_model_items(
    registry: &ember::provider::ProviderRegistry,
    selection: &ember::provider::ModelSelection,
) -> (Vec<ember::tui::ModelItem>, Option<usize>) {
    use ember::tui::{format_context_len, ModelItem};
    let mut model_items: Vec<ModelItem> = Vec::new();
    let mut context_limit: Option<usize> = None;
    for info in registry.infos() {
        if info.id == ember::provider::OPENROUTER_PROVIDER_ID
            && ember::config::resolve_openrouter_key().is_none()
        {
            continue;
        }
        let Some(provider) = registry.get(&info.id) else {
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

/// P4 M3 ratatui host loop. Threading (§10 resolved in the TUI layer):
/// `Session` is `!Send` upstream, so the turn-driving future runs as a
/// `spawn_local` task on this (LocalSet) task and owns the session
/// while running. The terminal UI runs on a dedicated std thread
/// sharing locked app state: it draws, reads keys, polls the
/// approval slot, and forwards effects over a tokio channel. Blocking
/// in `TuiApprover::approve_bound` on the driver task therefore never
/// blocks the UI. Returns the session for shutdown.
pub(crate) async fn run_tui(
    mut session: Session,
    approval_slot: Option<Arc<ember::tui::ApprovalSlot>>,
) -> (Option<Session>, i32) {
    use ember::tui::{App, AppConfig, Effect, UiEvent};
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

    let no_color = std::env::var_os("NO_COLOR").is_some();
    let mut app = App::with_real_clock(
        AppConfig {
            model_label: model_label.clone(),
            context_limit: None,
            // F2/§4: --fake uses the scripted provider ⇒ TPS absent.
            suppress_tps: config_handle.fake_model,
        },
        no_color,
    );
    let _ = ui_tx.send(match session.tui_history() {
        Ok(history) => UiEvent::SessionHistory(history),
        Err(_) => UiEvent::Notice("Could not load saved conversation history.".into()),
    });
    app.set_unicode(ember::ascii::unicode_supported());
    let app = FrameApp::shared(app);
    refresh_tui_snapshots(&session, &app).await;

    let (effect_tx, effect_rx) = tokio::sync::mpsc::unbounded_channel::<Effect>();
    let ui_shutdown = Arc::new(AtomicBool::new(false));
    let ui_handle = super::tui_driver::spawn_ui_thread(super::tui_driver::UiFrameCtx {
        app: app.clone(),
        ui_rx,
        effect_tx,
        interrupt: interrupt.clone(),
        slot: approval_slot.clone(),
        shutdown: ui_shutdown.clone(),
        fake_model: config_handle.fake_model,
    });

    let catalog = tokio::task::spawn_local({
        let registry = session.registry.clone();
        let current_selection = selection_handle.clone();
        let app = app.clone();
        async move {
            let (items, limit) = collect_tui_model_items(&registry, &selection).await;
            let mut frame = super::tui_driver::lock_app(&app);
            frame.edit().set_model_items(items);
            if current_selection.lock().is_ok_and(|current| {
                current.provider_id == selection.provider_id
                    && current.model_id == selection.model_id
            }) {
                frame.edit().set_model(model_label, limit);
            }
        }
    });
    let session_opt = super::tui_driver::InProcessTuiDriver::run(
        session,
        selection_handle,
        config_handle,
        interrupt,
        ui_tx,
        effect_rx,
        app,
    )
    .await;

    catalog.abort();
    ui_shutdown.store(true, Ordering::SeqCst);
    if let Some(slot) = &approval_slot {
        slot.close();
    }
    let _ = ui_handle.join();
    (session_opt, 0)
}
