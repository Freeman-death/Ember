//! Socket TUI client (T01 slice 6, step 4).
//!
//! Mirrors the in-process driver seam (`tui_driver::InProcessTuiDriver`):
//! the same `App`, the same `UiEvent` channel into it, the same
//! `Effect` handling — but session driving happens in the daemon.
//! Socket `UiEvent`s are adapted into the existing channel;
//! `Effect`s from the UI (`SendPrompt`, idle effects, interrupts)
//! go back over the socket; approval dialogs use a client-local
//! [`ApprovalSlot`] whose decisions are sent to the daemon with the
//! request id + bound hash (the daemon routes them only to the
//! requesting driver, and audits exactly as in-process).

use ember::daemon::client::SessionClient;
use ember::daemon::protocol::ApprovalRequestView;
use ember::daemon::protocol::SessionSnapshot;
use ember::tui::{App, AppConfig as TuiAppConfig, ApprovalSlot, Effect};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use super::tui_driver::{lock_app, spawn_ui_thread, UiFrameCtx};

fn apply_snapshot(app: &Arc<Mutex<App>>, snap: &SessionSnapshot) {
    use ember::tui::{ContextSegment, ContextSnapshot, MemoryItem, ModelItem, SessionItem};
    let mut guard = lock_app(app);
    guard.set_model(snap.model_label.clone(), snap.context_limit);
    guard.set_model_items(
        snap.model_items
            .iter()
            .map(|m| {
                ModelItem::new(
                    m.provider_id.clone(),
                    m.model_id.clone(),
                    m.meta.clone(),
                    m.context_limit,
                )
            })
            .collect(),
    );
    guard.set_context_snapshot(ContextSnapshot {
        segments: snap
            .context_segments
            .iter()
            .map(|(label, bytes)| ContextSegment {
                label: label.clone(),
                bytes: *bytes,
            })
            .collect(),
        compacted_away_bytes: snap.compacted_away_bytes,
    });
    guard.set_usage_lines(snap.usage_lines.clone());
    guard.set_sessions(
        snap.sessions
            .iter()
            .map(|s| SessionItem {
                id: s.id.clone(),
                title: s.title.clone(),
                updated_label: s.updated_label.clone(),
                msg_count: s.msg_count,
                is_current: s.is_current,
            })
            .collect(),
    );
    guard.set_memory_items(
        snap.memory_items
            .iter()
            .map(|m| MemoryItem {
                id: m.id,
                key: m.key.clone(),
                value: m.value.clone(),
                age_label: m.age_label.clone(),
            })
            .collect(),
    );
    guard.set_tools_lines(snap.tools_lines.clone());
    guard.set_skills_lines(snap.skills_lines.clone());
}

/// Bridge one daemon approval into the client-local slot: publishes
/// the dialog, blocks a helper thread until the UI answers, then
/// sends the correlated decision (request id + bound hash) back.
fn bridge_approval(
    slot: Arc<ApprovalSlot>,
    handle: ember::daemon::client::SessionClientHandle,
    request: ApprovalRequestView,
) {
    std::thread::spawn(move || {
        let view = ember::tui::app::ApprovalView {
            tool: request.tool.clone(),
            summary: request.summary.clone(),
            thread_id: request.thread_id.clone(),
            tool_call_id: request.tool_call_id.clone(),
            bound_hash: request.bound_hash.clone(),
        };
        let decision = slot.ask(ember::tui::approver::ApprovalRequest {
            view,
            bound: request.bound,
        });
        let _ = handle.decide(
            &request,
            matches!(decision, ember::approver::Decision::Allow),
        );
    });
}

/// Run the TUI against the daemon at `socket_path`. Returns the
/// process exit code. The daemon session survives our exit.
pub(crate) async fn run_tui_client(socket_path: &Path) -> i32 {
    let client_id = format!("tui-{}", uuid::Uuid::new_v4());
    let (mut client, snapshot) = match SessionClient::connect_attach(socket_path, &client_id).await
    {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("ember: cannot attach to the daemon session: {e}");
            return 1;
        }
    };
    let no_color = std::env::var_os("NO_COLOR").is_some();
    let mut app = App::with_real_clock(
        TuiAppConfig {
            model_label: snapshot.model_label.clone(),
            context_limit: snapshot.context_limit,
            suppress_tps: snapshot.suppress_tps,
        },
        no_color,
    );
    app.set_model_items(
        snapshot
            .model_items
            .iter()
            .map(|m| {
                ember::tui::ModelItem::new(
                    m.provider_id.clone(),
                    m.model_id.clone(),
                    m.meta.clone(),
                    m.context_limit,
                )
            })
            .collect(),
    );
    let app = Arc::new(Mutex::new(app));
    apply_snapshot(&app, &snapshot);

    let (ui_tx, ui_rx) = std::sync::mpsc::channel::<ember::tui::UiEvent>();
    let (effect_tx, mut effect_rx) = tokio::sync::mpsc::unbounded_channel::<Effect>();
    let slot = Arc::new(ApprovalSlot::new());
    let interrupt_flag = Arc::new(AtomicBool::new(false));
    let ui_shutdown = Arc::new(AtomicBool::new(false));
    let ui_handle = spawn_ui_thread(UiFrameCtx {
        app: app.clone(),
        ui_rx,
        effect_tx,
        interrupt: interrupt_flag.clone(),
        slot: Some(slot.clone()),
        shutdown: ui_shutdown.clone(),
    });

    let handle = client.handle();
    let bridge_handle = handle.clone();
    let bridge_app = app.clone();
    let bridge_slot = slot.clone();
    let bridge_ui_tx = ui_tx.clone();
    let bridge = tokio::spawn(async move {
        while let Some(ev) = client.events.recv().await {
            match ev {
                ember::daemon::client::SessionEvent::Ui(e) => {
                    let _ = bridge_ui_tx.send(e);
                }
                ember::daemon::client::SessionEvent::Snapshot(snap) => {
                    apply_snapshot(&bridge_app, &snap);
                }
                ember::daemon::client::SessionEvent::Approval(req) => {
                    bridge_approval(bridge_slot.clone(), bridge_handle.clone(), req);
                }
            }
        }
    });

    let mut quit = false;
    while !quit {
        // Poll the UI thread's interrupt flag at a bounded cadence
        // alongside the effect channel (the shared UI frame code
        // sets the flag rather than forwarding an Effect).
        tokio::select! {
            eff = effect_rx.recv() => {
                let Some(eff) = eff else { break };
                match eff {
                    Effect::SendPrompt(prompt) => {
                        let _ = handle.prompt(&prompt);
                    }
                    Effect::Interrupt => {
                        let _ = handle.interrupt();
                    }
                    Effect::Quit => {
                        quit = true;
                    }
                    Effect::ApprovalDecision(_) => {
                        // Answered directly by the UI thread via the slot.
                    }
                    other => {
                        let _ = handle.effect(&other);
                    }
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {
                if interrupt_flag.swap(false, Ordering::SeqCst) {
                    let _ = handle.interrupt();
                }
            }
        }
    }
    let _ = handle.detach();
    ui_shutdown.store(true, Ordering::SeqCst);
    slot.close();
    bridge.abort();
    let _ = ui_handle.join();
    0
}
