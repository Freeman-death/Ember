//! Daemon session actor (T01 slice 6, step 3).
//!
//! The actor runs on the D2 engine thread (`runtime::engine_main`
//! hands it the `!Send` [`Session`]) and is the only thing that drives
//! turns for socket TUI clients:
//!
//! * **One driver.** At most one client owns turn-driving at a time.
//!   A second attach is rejected ([`AttachError::Busy`]) — never
//!   queued silently, never split-brain.
//! * **Serialized turns.** Prompts arriving mid-turn queue in arrival
//!   order (one queue for prompts and idle effects, exactly like the
//!   in-process host loop) and run after the current turn finishes.
//! * **Reconnectable.** Detach/disconnect releases ownership but the
//!   root session (and any queued turn work) survives; a later attach
//!   gets a fresh snapshot of the same session.
//! * **Per-client streams.** `UiEvent`s go only to the attached
//!   driver's stream (via [`HubSink`], installed as the session's
//!   `UiSink`), and approvals are routed only to that driver.
//!
//! [`DaemonApprover`] is the daemon-side `Approver`: same mode rules,
//! same bound-hash audit helpers and ask-mode length rule as
//! `TuiApprover`, but the dialog transport is the socket and the
//! decision must echo the request id + bound hash. There is no
//! daemon-owned `/dev/tty` prompt; with no driver attached, ask-mode
//! approvals fail closed (deny).

use crate::agent::Session;
use crate::approver::{
    bound_args_hash, squash, write_audit, write_audit_bound, Approver, Decision, PROMPT_MAX_CHARS,
};
use crate::daemon::protocol::{
    ApprovalRequestView, ErrorCode, ResponseEnvelope, SessionSnapshot, UiEventWire,
    PROTOCOL_VERSION,
};
use crate::tui::{Effect, UiSink};
use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// One live driver's stream: frames are the attach-request frames.
pub type DriverStream = mpsc::UnboundedSender<ResponseEnvelope>;

struct HubInner {
    driver: Option<(String, String, DriverStream)>,
    pending: Option<ApprovalRequestView>,
    decision: Option<bool>,
    closed: bool,
    seq: u64,
}

/// Shared hand-off between the session actor, the daemon approver and
/// the control socket. Lock + condvar like `ApprovalSlot` (the
/// approver is synchronous and called from the turn task).
pub struct SessionHub {
    inner: Mutex<HubInner>,
    ready: Condvar,
    turn_active: Arc<std::sync::atomic::AtomicBool>,
}

impl SessionHub {
    pub fn new() -> Self {
        SessionHub {
            inner: Mutex::new(HubInner {
                driver: None,
                pending: None,
                decision: None,
                closed: false,
                seq: 0,
            }),
            ready: Condvar::new(),
            turn_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Shared turn-active flag (for `status.turn_active`).
    pub fn turn_active_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.turn_active.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubInner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Claim driver ownership. Re-attaching as the same client (a
    /// reconnect) replaces the stream; another client is busy.
    pub fn set_driver(
        &self,
        client_id: &str,
        attach_id: &str,
        stream: DriverStream,
    ) -> Result<(), AttachError> {
        let mut g = self.lock();
        if let Some((existing, _, _)) = &g.driver {
            if existing != client_id {
                return Err(AttachError::Busy);
            }
        }
        g.driver = Some((client_id.to_string(), attach_id.to_string(), stream));
        Ok(())
    }

    /// Release ownership only if this exact attach still holds it.
    /// A stale connection's disconnect must never clear a newer
    /// attach that reused the same client id (reconnect race).
    pub fn clear_driver_attach(&self, client_id: &str, attach_id: &str) {
        let mut g = self.lock();
        let mine = matches!(&g.driver, Some((id, att, _)) if id == client_id && att == attach_id);
        if mine {
            g.driver = None;
            if g.pending.is_some() {
                g.decision = Some(false);
                self.ready.notify_all();
            }
        }
    }

    pub fn driver_attached(&self) -> bool {
        self.lock().driver.is_some()
    }

    fn send(&self, frame: ResponseEnvelope) {
        let stream = self.lock().driver.as_ref().map(|(_, _, tx)| tx.clone());
        if let Some(tx) = stream {
            let _ = tx.send(frame);
        }
    }

    /// Called by [`HubSink`] for every `UiEvent` the session emits.
    pub fn send_ui(&self, wire: UiEventWire) {
        let (attach_id, tx) = {
            let g = self.lock();
            match &g.driver {
                Some((_, attach_id, tx)) => (attach_id.clone(), tx.clone()),
                None => return,
            }
        };
        let _ = tx.send(ResponseEnvelope::ui(attach_id, wire));
    }

    pub fn send_snapshot(&self, snapshot: SessionSnapshot) {
        let attach_id = {
            let g = self.lock();
            match &g.driver {
                Some((_, attach_id, _)) => attach_id.clone(),
                None => return,
            }
        };
        self.send(ResponseEnvelope::snapshot(attach_id, snapshot));
    }

    fn ask(&self, mut view: ApprovalRequestView) -> bool {
        let mut g = self.lock();
        if g.closed || g.driver.is_none() {
            return false; // fail closed: nobody to ask
        }
        g.seq += 1;
        view.request_id = format!("apr-{}-{}", std::process::id(), g.seq);
        let attach_id = g
            .driver
            .as_ref()
            .map(|(_, attach_id, _)| attach_id.clone())
            .unwrap_or_default();
        let frame = ResponseEnvelope::approval_request(attach_id, view.clone());
        let tx = g.driver.as_ref().map(|(_, _, tx)| tx.clone());
        g.pending = Some(view);
        g.decision = None;
        drop(g);
        if let Some(tx) = tx {
            let _ = tx.send(frame);
        }
        let mut g = self.lock();
        while g.decision.is_none() && !g.closed {
            g = match self.ready.wait(g) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        g.pending = None;
        g.decision.take().unwrap_or(false)
    }

    /// Answer a pending approval. The request id *and* bound hash
    /// must match exactly; a mismatch decides nothing.
    pub fn decide(
        &self,
        client_id: &str,
        request_id: &str,
        bound_hash: &str,
        allow: bool,
    ) -> Result<(), DecideError> {
        let mut g = self.lock();
        let is_driver = matches!(&g.driver, Some((id, _, _)) if id == client_id);
        if !is_driver {
            return Err(DecideError::NotAttached);
        }
        let Some(pending) = &g.pending else {
            return Err(DecideError::NoPending);
        };
        if pending.request_id != request_id || pending.bound_hash != bound_hash {
            return Err(DecideError::Mismatch);
        }
        g.decision = Some(allow);
        self.ready.notify_all();
        Ok(())
    }

    /// Teardown: any blocked approver denies (fail-closed).
    pub fn close(&self) {
        let mut g = self.lock();
        g.closed = true;
        g.decision = g.decision.or(Some(false));
        self.ready.notify_all();
    }
}

impl Default for SessionHub {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachError {
    Busy,
    Unavailable,
    /// The caller is not the current driver (never attached, already
    /// detached, or a stale attach superseded by a reconnect). Used
    /// for prompt rejection so a lost prompt surfaces as an error
    /// instead of being silently dropped by the actor.
    NotAttached,
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AttachError::Busy => f.write_str("another TUI client is already driving this session"),
            AttachError::Unavailable => f.write_str("the daemon session engine is not running"),
            AttachError::NotAttached => f.write_str("this client does not drive the session"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecideError {
    NotAttached,
    NoPending,
    Mismatch,
}

/// `UiSink` installed on the daemon session: forwards every event to
/// the attached driver (and nowhere else).
pub struct HubSink {
    hub: Arc<SessionHub>,
}

impl UiSink for HubSink {
    fn emit(&mut self, event: crate::tui::UiEvent) {
        self.hub.send_ui(UiEventWire::from_event(&event));
    }
}

/// Daemon approver: `TuiApprover`'s rules over the socket transport.
pub struct DaemonApprover {
    pub mode: String,
    pub audit_path: Option<PathBuf>,
    pub hub: Arc<SessionHub>,
}

impl DaemonApprover {
    fn mode_decision(&self) -> Option<Decision> {
        if self.mode == "allow" {
            Some(Decision::Allow)
        } else if self.mode == "deny" {
            Some(Decision::Deny)
        } else {
            None
        }
    }

    fn ask_decision(&self, tool: &str, summary: &str, hash: String) -> Decision {
        if squash(summary).chars().count() > PROMPT_MAX_CHARS {
            return Decision::Deny;
        }
        let allow = self.hub.ask(ApprovalRequestView {
            request_id: String::new(),
            tool: tool.to_string(),
            summary: summary.to_string(),
            thread_id: String::new(),
            tool_call_id: String::new(),
            bound_hash: hash,
            bound: false,
        });
        if allow {
            Decision::Allow
        } else {
            Decision::Deny
        }
    }
}

impl Approver for DaemonApprover {
    fn approve(&self, tool: &str, summary: &str) -> Decision {
        let decision = match self.mode_decision() {
            Some(d) => d,
            None => self.ask_decision(tool, summary, crate::approver::args_hash(tool, summary)),
        };
        if let Some(path) = &self.audit_path {
            write_audit(path, tool, summary, decision);
        }
        decision
    }

    fn approve_bound(
        &self,
        tool: &str,
        summary: &str,
        thread_id: &str,
        tool_call_id: &str,
    ) -> Decision {
        let decision = match self.mode_decision() {
            Some(d) => d,
            None => {
                if squash(summary).chars().count() > PROMPT_MAX_CHARS {
                    Decision::Deny
                } else {
                    let allow = self.hub.ask(ApprovalRequestView {
                        request_id: String::new(),
                        tool: tool.to_string(),
                        summary: summary.to_string(),
                        thread_id: thread_id.to_string(),
                        tool_call_id: tool_call_id.to_string(),
                        bound_hash: bound_args_hash(tool, summary, thread_id, tool_call_id),
                        bound: true,
                    });
                    if allow {
                        Decision::Allow
                    } else {
                        Decision::Deny
                    }
                }
            }
        };
        if let Some(path) = &self.audit_path {
            write_audit_bound(path, tool, summary, thread_id, tool_call_id, decision);
        }
        decision
    }
}

// ------------------------------------------------------------- actor loop

/// Lightweight handshake result for `session.init` probes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitInfo {
    pub protocol_version: u32,
    pub root_thread_id: String,
    pub turn_active: bool,
    pub driver_attached: bool,
}

pub enum SessionCommand {
    Attach {
        client_id: String,
        attach_id: String,
        stream: DriverStream,
        reply: oneshot::Sender<Result<SessionSnapshot, AttachError>>,
    },
    Detach {
        client_id: String,
    },
    Prompt {
        client_id: String,
        prompt: String,
    },
    Interrupt {
        client_id: String,
    },
    Effect {
        client_id: String,
        effect: Effect,
    },
}

enum Queued {
    Prompt(String),
    Effect(Effect),
}

fn is_driver(hub: &SessionHub, client_id: &str) -> bool {
    // The hub is the ownership record the actor mirrors.
    hub.driver_is(client_id)
}

impl SessionHub {
    pub fn driver_is(&self, client_id: &str) -> bool {
        matches!(&self.lock().driver, Some((id, _, _)) if id == client_id)
    }

    /// The current attach id for `client_id`, if it drives.
    pub fn driver_attach(&self, client_id: &str) -> Option<(String, String, DriverStream)> {
        match &self.lock().driver {
            Some((id, att, tx)) if id == client_id => Some((id.clone(), att.clone(), tx.clone())),
            _ => None,
        }
    }
}

/// Run the session actor on the engine thread until shutdown. Owns
/// the session between turns; a turn task owns it while running
/// (exactly like the in-process TUI host loop).
pub(crate) async fn run_actor(
    mut session: Session,
    hub: Arc<SessionHub>,
    mut commands: mpsc::UnboundedReceiver<crate::daemon::runtime::EngineCommand>,
) {
    use crate::daemon::runtime::EngineCommand;
    use std::sync::atomic::Ordering;
    session.set_ui_sink(Box::new(HubSink { hub: hub.clone() }));
    let _ = session.resume_pending_jobs().await;
    let interrupt = session.interrupt_handle();
    let root_thread_id = session.thread_id();
    let mut session_opt: Option<Session> = Some(session);
    let mut turn: Option<tokio::task::JoinHandle<Option<Session>>> = None;
    let mut queued: VecDeque<Queued> = VecDeque::new();
    let mut shutting_down = false;
    loop {
        if shutting_down && turn.is_none() {
            break;
        }
        if turn.is_none() {
            if let Some(next) = queued.pop_front() {
                match next {
                    Queued::Prompt(prompt) => {
                        start_turn(&mut session_opt, &mut turn, &hub, prompt);
                    }
                    Queued::Effect(eff) => {
                        handle_effect(&session_opt, eff, &hub).await;
                    }
                }
                continue;
            }
        }
        tokio::select! {
            biased;
            cmd = commands.recv() => {
                let Some(cmd) = cmd else {
                    if turn.is_none() { break; }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                };
                match cmd {
                    EngineCommand::Status { reply } => {
                        let _ = reply.send(crate::daemon::runtime::EngineStatus {
                            root_thread_id: Some(root_thread_id.clone()),
                        });
                    }
                    EngineCommand::Interrupt { now, reply } => {
                        // Both strengths set the session interrupt flag;
                        // `now` (pause --now) skips any soft wait, which
                        // the in-process actor has no separate wait for.
                        let _ = now;
                        if let Some(s) = session_opt.as_ref() { s.request_interrupt(); }
                        interrupt.store(true, Ordering::SeqCst);
                        let _ = reply.send(());
                    }
                    EngineCommand::Shutdown { reply } => {
                        shutting_down = true;
                        hub.close();
                        if turn.is_none() {
                            if let Some(s) = session_opt.take() { s.shutdown().await; }
                            let _ = reply.send(());
                            return;
                        }
                        drop(reply);
                    }
                    EngineCommand::SessionInit { reply } => {
                        let _ = reply.send(Ok(InitInfo {
                            protocol_version: PROTOCOL_VERSION,
                            root_thread_id: root_thread_id.clone(),
                            turn_active: turn.is_some(),
                            driver_attached: hub.driver_attached(),
                        }));
                    }
                    EngineCommand::SessionAttach { client_id, attach_id, stream, reply } => {
                        match hub.set_driver(&client_id, &attach_id, stream) {
                            Ok(()) => {
                                let snap = match &session_opt {
                                    Some(s) => build_snapshot(s, turn.is_some()).await,
                                    None => SessionSnapshot { root_thread_id: root_thread_id.clone(), ..Default::default() },
                                };
                                let _ = reply.send(Ok(snap));
                            }
                            Err(e) => { let _ = reply.send(Err(e)); }
                        }
                    }
                    EngineCommand::SessionDetach { client_id, attach_id } => {
                        // Attach-scoped only: a stale detach (queued
                        // before a reconnect reused this client id)
                        // must never clear the newer attach. A missing
                        // id never matches (fail closed, no clear) —
                        // the disconnect path passes the conn's own
                        // attach id, so cleanup still works.
                        if let Some(att) = attach_id {
                            hub.clear_driver_attach(&client_id, &att);
                        }
                    }
                    EngineCommand::SessionPrompt { client_id, prompt, reply } => {
                        if is_driver(&hub, &client_id) {
                            if turn.is_some() || session_opt.is_none() {
                                queued.push_back(Queued::Prompt(prompt));
                            } else {
                                start_turn(&mut session_opt, &mut turn, &hub, prompt);
                            }
                            let _ = reply.send(Ok(()));
                        } else {
                            // Fail closed, never silently drop: the
                            // conn layer awaits this ack before its
                            // `accepted: true` reply, so a rejected
                            // prompt surfaces as an error to the client.
                            let _ = reply.send(Err(AttachError::NotAttached));
                        }
                    }
                    EngineCommand::SessionInterrupt { client_id } => {
                        if is_driver(&hub, &client_id) {
                            interrupt.store(true, Ordering::SeqCst);
                        }
                    }
                    EngineCommand::SessionEffect { client_id, effect } => {
                        if is_driver(&hub, &client_id) {
                            if turn.is_some() && !matches!(effect, Effect::Interrupt | Effect::Quit) {
                                queued.push_back(Queued::Effect(effect));
                            } else if matches!(effect, Effect::Interrupt) {
                                interrupt.store(true, Ordering::SeqCst);
                            } else if matches!(effect, Effect::Quit) {
                                // Driver-scoped inside the actor (the
                                // sender was just verified as driver):
                                // release only this attach's ownership,
                                // never a newer re-attach's.
                                if let Some((_, att, _)) = hub.driver_attach(&client_id) {
                                    hub.clear_driver_attach(&client_id, &att);
                                }
                            } else {
                                handle_effect(&session_opt, effect, &hub).await;
                            }
                        }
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
                hub.turn_active.store(false, Ordering::SeqCst);
                session_opt = res.and_then(Result::ok).flatten();
                if let Some(s) = &session_opt {
                    let snap = build_snapshot(s, false).await;
                    hub.send_snapshot(snap);
                }
                if shutting_down && session_opt.is_some() {
                    if let Some(s) = session_opt.take() { s.shutdown().await; }
                    return;
                }
            }
        }
    }
    if let Some(s) = session_opt.take() {
        s.shutdown().await;
    }
    hub.close();
}

fn start_turn(
    session_opt: &mut Option<Session>,
    turn: &mut Option<tokio::task::JoinHandle<Option<Session>>>,
    hub: &Arc<SessionHub>,
    prompt: String,
) {
    use std::sync::atomic::Ordering;
    if let Some(mut session) = session_opt.take() {
        hub.turn_active.store(true, Ordering::SeqCst);
        let hub2 = hub.clone();
        *turn = Some(tokio::task::spawn_local(async move {
            if let Err(e) = session.send_and_drive(&prompt).await {
                hub2.send_ui(UiEventWire::Notice {
                    text: format!("turn failed: {e}"),
                });
                hub2.send_ui(UiEventWire::TurnFinished);
            }
            Some(session)
        }));
    }
}

/// Idle-effect handling against the daemon session. Mirrors the
/// in-process host's `handle_idle_effect` notices/semantics exactly;
/// notices travel as `UiEvent`s to the attached driver.
async fn handle_effect(session: &Option<Session>, eff: Effect, hub: &Arc<SessionHub>) {
    let notice = |text: String| {
        hub.send_ui(UiEventWire::Notice { text });
    };
    match eff {
        Effect::PersistModel {
            provider_id,
            model_id,
            ..
        } => {
            if let Some(s) = session {
                if let Ok(mut guard) = s.selection.lock() {
                    guard.provider_id = provider_id.clone();
                    guard.model_id = Some(model_id.clone());
                }
                s.config.update_settings(|settings| {
                    settings.provider_id = Some(provider_id.clone());
                    settings.model_id = Some(model_id.clone());
                });
            }
        }
        Effect::ResumeSession(id) => {
            if let Some(s) = session {
                s.config
                    .update_settings(|st| st.thread_id = Some(id.clone()));
            }
            let short: String = id.chars().take(8).collect();
            notice(format!(
                "session {short} saved — restart Ember to resume it (in-process switch not supported)"
            ));
        }
        Effect::NewThread => {
            if let Some(s) = session {
                s.config.update_settings(|st| st.thread_id = None);
            }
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
            notice(format!(
                "memory row {id}: per-row purge unavailable (no tombstone API for single rows; /purge <thread> purges a whole scope)"
            ));
        }
        Effect::SendPrompt(_) | Effect::Quit | Effect::Interrupt | Effect::ApprovalDecision(_) => {}
    }
}

/// Error code for an attach rejection (control layer mapping).
pub fn attach_error_code(e: AttachError) -> ErrorCode {
    match e {
        AttachError::Busy => ErrorCode::SessionBusy,
        AttachError::Unavailable => ErrorCode::Internal,
        AttachError::NotAttached => ErrorCode::NotAttached,
    }
}

pub use super::session_conn::{detach_on_disconnect, dispatch_session, Attached, ConnWriter};
use super::snapshot::build_snapshot;
