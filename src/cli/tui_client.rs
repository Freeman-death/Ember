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
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use super::tui_driver::{lock_app, spawn_ui_thread, FrameApp, SharedApp, UiFrameCtx};

fn apply_snapshot(app: &SharedApp, snap: &SessionSnapshot) {
    use ember::tui::{ContextSegment, ContextSnapshot, MemoryItem, ModelItem, SessionItem};
    let mut frame = lock_app(app);
    let guard = frame.edit();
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

/// Fixed, sanitized text for a turn that never produced a terminal event.
/// It carries no provider text, no path and no daemon detail.
const NO_TERMINAL_EVENT: &str =
    "The daemon accepted this turn but never reported how it ended. Try again.";

/// Default bound on how long an accepted turn may go without a terminal
/// event. It must exceed the daemon's own turn budget so it can never
/// pre-empt a legitimate turn.
const DEFAULT_TURN_DEADLINE: Duration = Duration::from_secs(960);
const MIN_TURN_DEADLINE: Duration = Duration::from_secs(5);
const MAX_TURN_DEADLINE: Duration = Duration::from_secs(86_400);

/// Clamp a requested bound so it can neither disable the watchdog nor fire on a
/// healthy turn.
fn clamp_deadline(secs: u64) -> Duration {
    Duration::from_secs(secs).clamp(MIN_TURN_DEADLINE, MAX_TURN_DEADLINE)
}

/// `EMBER_TURN_DEADLINE_SECS` overrides [`DEFAULT_TURN_DEADLINE`].
fn turn_deadline() -> Duration {
    std::env::var("EMBER_TURN_DEADLINE_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(clamp_deadline)
        .unwrap_or(DEFAULT_TURN_DEADLINE)
}

/// Send one prompt and arm the watchdog **only** if the daemon accepted it: a
/// rejected prompt is answered with its own terminal event, and arming there
/// would report the same turn twice.
fn send_prompt(
    prompt: &str,
    ui_tx: &std::sync::mpsc::Sender<ember::tui::UiEvent>,
    watchdog: &TurnWatchdog,
    send: impl FnOnce(&str) -> Result<(), String>,
) {
    match send(prompt) {
        Ok(()) => watchdog.arm(turn_deadline()),
        Err(error) => {
            let _ = ui_tx.send(ember::tui::UiEvent::TurnFailed(format!(
                "Could not send the prompt. {error}"
            )));
        }
    }
}

/// Client-side watchdog for one accepted turn.
///
/// A turn must end with exactly one terminal event (`TurnFinished`,
/// `TurnFailed` or `TurnCancelled`). If the daemon never delivers one — a lost
/// frame, a turn task that died, a session replaced underneath it — the UI
/// would otherwise wait forever. The window is bounded so that case becomes an
/// explicit error instead of a silent hang.
#[derive(Debug)]
struct TurnWatchdog {
    /// Absolute deadline in nanos after `epoch`; `0` means no turn in flight.
    deadline: AtomicU64,
    epoch: Instant,
}

impl TurnWatchdog {
    fn new() -> Self {
        Self {
            deadline: AtomicU64::new(0),
            epoch: Instant::now(),
        }
    }

    /// Arm for one turn. A later call replaces the previous deadline.
    fn arm(&self, budget: Duration) {
        let nanos = budget.as_nanos().min(u128::from(u64::MAX)) as u64;
        self.deadline.store(nanos.max(1), Ordering::SeqCst);
    }

    /// A terminal event arrived: nothing to watch.
    fn clear(&self) {
        self.deadline.store(0, Ordering::SeqCst);
    }

    /// Time left before this turn is treated as lost.
    fn remaining(&self) -> Option<Duration> {
        let nanos = self.deadline.load(Ordering::SeqCst);
        if nanos == 0 {
            return None;
        }
        let deadline = self.epoch + Duration::from_nanos(nanos);
        Some(deadline.saturating_duration_since(Instant::now()))
    }

    /// Consume the expiry. Returns `true` at most once per armed turn, so one
    /// turn can never report two failures.
    fn take_expiry(&self) -> bool {
        self.deadline.swap(0, Ordering::SeqCst) != 0
    }
}

/// Run the TUI against the daemon at `socket_path`. Returns the
/// process exit code. The daemon session survives our exit.
pub(crate) async fn run_tui_client(socket_path: &Path, fake: bool) -> i32 {
    let client_id = format!("tui-{}", uuid::Uuid::new_v4());
    let (client, snapshot) = match SessionClient::connect_attach(socket_path, &client_id).await {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("ember: cannot attach to the daemon session: {e}");
            return 1;
        }
    };
    let app = build_app(&snapshot);
    apply_snapshot(&app, &snapshot);
    {
        let mut frame = lock_app(&app);
        if let Some(history) = snapshot.history {
            frame.edit().update(ember::tui::AppInput::Ui(
                ember::tui::UiEvent::SessionHistory(history),
            ));
        }
        if let Some(notice) = snapshot.provider_notice {
            frame
                .edit()
                .update(ember::tui::AppInput::Ui(ember::tui::UiEvent::Notice(
                    notice,
                )));
        }
    }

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
        fake_model: fake || snapshot.suppress_tps,
    });

    let handle = client.handle();
    let watchdog = Arc::new(TurnWatchdog::new());
    let bridge = spawn_event_bridge(
        client,
        app.clone(),
        slot.clone(),
        ui_tx.clone(),
        handle.clone(),
        watchdog.clone(),
    );
    drive_effects(&handle, &mut effect_rx, &ui_tx, &interrupt_flag, &watchdog).await;
    let _ = handle.detach();
    ui_shutdown.store(true, Ordering::SeqCst);
    slot.close();
    bridge.abort();
    let _ = ui_handle.join();
    0
}

fn build_app(snapshot: &SessionSnapshot) -> SharedApp {
    let no_color = std::env::var_os("NO_COLOR").is_some();
    let mut app = App::with_real_clock(
        TuiAppConfig {
            model_label: snapshot.model_label.clone(),
            context_limit: snapshot.context_limit,
            suppress_tps: snapshot.suppress_tps,
        },
        no_color,
    );
    app.set_unicode(ember::ascii::unicode_supported());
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
    FrameApp::shared(app)
}

/// One step of the event bridge.
enum BridgeStep {
    /// The next session event (boxed: it is much larger than the alternatives).
    Event(Box<ember::daemon::client::SessionEvent>),
    /// An armed turn produced no terminal event within its bound.
    TurnLost,
    /// The session stream ended.
    Closed,
}

/// Wait for the next session event, bounded by the turn watchdog while a turn
/// is in flight. Without an armed turn there is nothing to time out on.
async fn bridge_step(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<ember::daemon::client::SessionEvent>,
    watchdog: &TurnWatchdog,
) -> BridgeStep {
    loop {
        let received = match watchdog.remaining() {
            Some(left) => match tokio::time::timeout(left, events.recv()).await {
                Ok(received) => received,
                Err(_elapsed) => {
                    if watchdog.take_expiry() {
                        return BridgeStep::TurnLost;
                    }
                    // Already reported for this turn: nothing is armed now, so
                    // the next iteration waits without a bound.
                    continue;
                }
            },
            None => events.recv().await,
        };
        return match received {
            Some(ev) => BridgeStep::Event(Box::new(ev)),
            None => BridgeStep::Closed,
        };
    }
}

fn spawn_event_bridge(
    mut client: SessionClient,
    app: SharedApp,
    slot: Arc<ApprovalSlot>,
    ui_tx: std::sync::mpsc::Sender<ember::tui::UiEvent>,
    command_handle: ember::daemon::client::SessionClientHandle,
    watchdog: Arc<TurnWatchdog>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let ev = match bridge_step(&mut client.events, &watchdog).await {
                BridgeStep::Event(ev) => *ev,
                BridgeStep::TurnLost => {
                    // An accepted turn ended without telling us how: say so
                    // exactly once instead of waiting forever.
                    let _ = ui_tx.send(ember::tui::UiEvent::TurnFailed(
                        NO_TERMINAL_EVENT.to_string(),
                    ));
                    continue;
                }
                BridgeStep::Closed => break,
            };
            match ev {
                ember::daemon::client::SessionEvent::Ui(e) => {
                    if is_terminal(&e) {
                        watchdog.clear();
                    }
                    let _ = ui_tx.send(e);
                }
                ember::daemon::client::SessionEvent::Snapshot(snap) => {
                    apply_snapshot(&app, &snap);
                }
                ember::daemon::client::SessionEvent::Approval(req) => {
                    bridge_approval(slot.clone(), command_handle.clone(), req);
                }
                ember::daemon::client::SessionEvent::Error {
                    command,
                    code,
                    message,
                } => {
                    // A rejected prompt is answered with a terminal event
                    // below, so the watchdog must not fire after it.
                    if matches!(command, ember::daemon::client::SessionCommandKind::Prompt) {
                        watchdog.clear();
                    }
                    bridge_error(&ui_tx, command, code, &message);
                }
            }
        }
    })
}

/// Whether this event ends a turn.
fn is_terminal(event: &ember::tui::UiEvent) -> bool {
    matches!(
        event,
        ember::tui::UiEvent::TurnFinished
            | ember::tui::UiEvent::TurnFailed(_)
            | ember::tui::UiEvent::TurnCancelled
    )
}

fn bridge_error(
    ui_tx: &std::sync::mpsc::Sender<ember::tui::UiEvent>,
    command: ember::daemon::client::SessionCommandKind,
    code: ember::daemon::protocol::ErrorCode,
    message: &str,
) {
    if matches!(command, ember::daemon::client::SessionCommandKind::Prompt) {
        let _ = ui_tx.send(ember::tui::UiEvent::TurnFailed(format!(
            "Prompt rejected. {message}"
        )));
    } else {
        let _ = ui_tx.send(ember::tui::UiEvent::Notice(format!(
            "daemon command failed ({code:?}): {message}"
        )));
    }
}

async fn drive_effects(
    handle: &ember::daemon::client::SessionClientHandle,
    effect_rx: &mut tokio::sync::mpsc::UnboundedReceiver<Effect>,
    ui_tx: &std::sync::mpsc::Sender<ember::tui::UiEvent>,
    interrupt_flag: &AtomicBool,
    watchdog: &TurnWatchdog,
) {
    loop {
        // Poll the UI thread's interrupt flag at a bounded cadence
        // alongside the effect channel (the shared UI frame code
        // sets the flag rather than forwarding an Effect).
        tokio::select! {
            eff = effect_rx.recv() => {
                let Some(eff) = eff else { break };
                match eff {
                    Effect::SendPrompt(prompt) => {
                        send_prompt(&prompt, ui_tx, watchdog, |text| {
                            handle.prompt(text).map_err(|error| error.to_string())
                        });
                    }
                    Effect::Interrupt => {
                        let _ = handle.interrupt();
                    }
                    Effect::Quit => break,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember::tui::UiEvent;

    /// Nothing is watched before a prompt is accepted.
    #[test]
    fn watchdog_is_idle_until_a_turn_is_armed() {
        let watchdog = TurnWatchdog::new();
        assert!(watchdog.remaining().is_none());
        assert!(!watchdog.take_expiry());
    }

    /// The whole point of the fallback: an accepted turn that never reports how
    /// it ended becomes one explicit failure instead of an unbounded wait, and
    /// one turn can never report two.
    #[tokio::test]
    async fn an_accepted_turn_without_a_terminal_event_expires_exactly_once() {
        let watchdog = TurnWatchdog::new();
        watchdog.arm(Duration::from_millis(30));
        let left = watchdog.remaining().expect("armed");
        assert!(
            tokio::time::timeout(left, std::future::pending::<()>())
                .await
                .is_err(),
            "the armed turn must be able to expire"
        );
        assert!(watchdog.take_expiry(), "the expiry must fire");
        assert!(
            !watchdog.take_expiry(),
            "one turn must not report two failures"
        );
        assert!(watchdog.remaining().is_none(), "expiry must disarm");
    }

    /// A terminal event of any kind disarms the watchdog, so a healthy turn is
    /// never reported as lost.
    #[test]
    fn every_terminal_event_disarms_the_watchdog() {
        for terminal in [
            UiEvent::TurnFinished,
            UiEvent::TurnFailed("fixture".into()),
            UiEvent::TurnCancelled,
        ] {
            assert!(is_terminal(&terminal), "{terminal:?} must end a turn");
            let watchdog = TurnWatchdog::new();
            watchdog.arm(Duration::from_secs(60));
            assert!(watchdog.remaining().is_some());
            watchdog.clear();
            assert!(watchdog.remaining().is_none());
            assert!(!watchdog.take_expiry(), "{terminal:?} must not be reported");
        }
        for middle in [
            UiEvent::TextDelta("fixture".into()),
            UiEvent::RoundFinished {
                usage: None,
                ttft: Duration::ZERO,
                stream: Duration::ZERO,
            },
            UiEvent::Notice("fixture".into()),
        ] {
            assert!(!is_terminal(&middle), "{middle:?} must not end a turn");
        }
    }

    /// The bound can be configured but neither disabled nor shortened into a
    /// healthy turn.
    #[test]
    fn the_turn_bound_is_clamped() {
        assert_eq!(clamp_deadline(0), MIN_TURN_DEADLINE);
        assert_eq!(clamp_deadline(1), MIN_TURN_DEADLINE);
        assert_eq!(clamp_deadline(900), Duration::from_secs(900));
        assert_eq!(clamp_deadline(u64::MAX), MAX_TURN_DEADLINE);
        assert!(MIN_TURN_DEADLINE < DEFAULT_TURN_DEADLINE);
        assert!(DEFAULT_TURN_DEADLINE < MAX_TURN_DEADLINE);
    }

    /// The fallback must work through the bridge, not only inside the helper: a
    /// turn that produces a mid-turn event and then no terminal event has to be
    /// reported once, and only once.
    #[tokio::test]
    async fn a_turn_that_loses_its_terminal_event_reports_it_through_the_bridge() {
        use ember::daemon::client::SessionEvent;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watchdog = TurnWatchdog::new();
        tx.send(SessionEvent::Ui(UiEvent::TextDelta("fixture".into())))
            .unwrap();
        watchdog.arm(Duration::from_millis(30));
        // Bounded steps: if the deadline regresses, this test must fail
        // quickly instead of hanging the suite.
        let step = Duration::from_secs(2);
        let first = tokio::time::timeout(step, bridge_step(&mut rx, &watchdog)).await;
        assert!(
            matches!(
                first,
                Ok(BridgeStep::Event(ref ev))
                    if matches!(**ev, SessionEvent::Ui(UiEvent::TextDelta(_)))
            ),
            "the mid-turn event must be delivered first"
        );
        let lost = tokio::time::timeout(step, bridge_step(&mut rx, &watchdog)).await;
        assert!(
            matches!(lost, Ok(BridgeStep::TurnLost)),
            "a turn with no terminal event must be reported, not waited on"
        );
        assert!(
            watchdog.remaining().is_none(),
            "reporting the loss must disarm the watchdog"
        );
        // Nothing is armed now, so the next step waits for the stream instead
        // of reporting the same turn again.
        drop(tx);
        let closed = tokio::time::timeout(step, bridge_step(&mut rx, &watchdog)).await;
        assert!(
            matches!(closed, Ok(BridgeStep::Closed)),
            "a reported turn must not be reported twice"
        );
    }

    /// The watchdog is armed on acceptance only: a rejected prompt already gets
    /// its own terminal event, so arming there would report it twice.
    #[test]
    fn the_watchdog_is_armed_only_when_the_prompt_was_accepted() {
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let watchdog = TurnWatchdog::new();
        send_prompt("fixture", &ui_tx, &watchdog, |_| Ok(()));
        assert!(
            watchdog.remaining().is_some(),
            "an accepted prompt must arm the watchdog"
        );
        assert!(
            ui_rx.try_recv().is_err(),
            "an accepted prompt must not report a failure"
        );

        let watchdog = TurnWatchdog::new();
        send_prompt("fixture", &ui_tx, &watchdog, |_| Err("fixture".into()));
        assert!(
            watchdog.remaining().is_none(),
            "a rejected prompt must not arm the watchdog"
        );
        let reported = ui_rx.try_recv();
        assert!(
            matches!(&reported, Ok(UiEvent::TurnFailed(message)) if message.contains("fixture")),
            "a rejected prompt must report one failure, got {reported:?}"
        );
    }
}
