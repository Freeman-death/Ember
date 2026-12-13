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
    pub fn clear_driver_attach(&self, client_id: &str, attach_id: &str) -> bool {
        let mut g = self.lock();
        let mine = matches!(&g.driver, Some((id, att, _)) if id == client_id && att == attach_id);
        if mine {
            g.driver = None;
            if g.pending.is_some() {
                g.decision = Some(false);
                self.ready.notify_all();
            }
        }
        mine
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

    pub(crate) fn send_snapshot(&self, snapshot: Result<SessionSnapshot, AttachError>) {
        let attach_id = {
            let g = self.lock();
            match &g.driver {
                Some((_, attach_id, _)) => attach_id.clone(),
                None => return,
            }
        };
        self.send(match snapshot {
            Ok(snapshot) => ResponseEnvelope::snapshot(attach_id, snapshot),
            Err(err) => ResponseEnvelope::error(attach_id, attach_error_code(err), err.to_string()),
        });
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
        attach_id: Option<&str>,
        request_id: &str,
        bound_hash: &str,
        allow: bool,
    ) -> Result<(), DecideError> {
        let mut g = self.lock();
        let is_driver = matches!(&g.driver, Some((id, att, _)) if id == client_id && Some(att.as_str()) == attach_id);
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
    SnapshotTooLarge,
    /// Not the current `(client_id, attach_id)` driver.
    NotAttached,
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AttachError::Busy => f.write_str("another TUI client is already driving this session"),
            AttachError::Unavailable => f.write_str("the daemon session engine is not running"),
            AttachError::SnapshotTooLarge => f.write_str("response exceeds the maximum size"),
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

enum Queued {
    Prompt {
        prompt: String,
        reply: oneshot::Sender<Result<(), AttachError>>,
    },
    Effect(Effect),
}

fn fail_queued(queued: &mut VecDeque<Queued>, error: AttachError) {
    for item in queued.drain(..) {
        if let Queued::Prompt { reply, .. } = item {
            let _ = reply.send(Err(error));
        }
    }
}

fn is_driver(hub: &SessionHub, client_id: &str, attach_id: Option<&str>) -> bool {
    // The hub is the ownership record the actor mirrors.
    hub.driver_is(client_id, attach_id)
}

impl SessionHub {
    pub fn driver_is(&self, client_id: &str, attach_id: Option<&str>) -> bool {
        matches!(&self.lock().driver, Some((id, att, _)) if id == client_id && Some(att.as_str()) == attach_id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActorStep {
    Continue,
    Stop,
}

struct Actor {
    session: Option<Session>,
    turn: Option<tokio::task::JoinHandle<Option<Session>>>,
    queued: VecDeque<Queued>,
    shutting_down: bool,
    root_thread_id: String,
    interrupt: Arc<std::sync::atomic::AtomicBool>,
}

impl Actor {
    fn new(session: Session) -> Self {
        Actor {
            interrupt: session.interrupt_handle(),
            root_thread_id: session.thread_id(),
            session: Some(session),
            turn: None,
            queued: VecDeque::new(),
            shutting_down: false,
        }
    }

    async fn run(
        mut self,
        hub: Arc<SessionHub>,
        mut commands: mpsc::UnboundedReceiver<crate::daemon::runtime::EngineCommand>,
    ) {
        use std::sync::atomic::Ordering;
        loop {
            if self.shutting_down && self.turn.is_none() {
                break;
            }
            if self.turn.is_none() && !self.shutting_down && self.run_next_queued(&hub).await {
                continue;
            }
            tokio::select! {
                biased;
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else {
                        if self.turn.is_none() { break; }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    };
                    if self.handle_command(cmd, &hub).await == ActorStep::Stop {
                        break;
                    }
                }
                res = async {
                    match &mut self.turn {
                        Some(h) => Some(h.await),
                        None => std::future::pending().await,
                    }
                } => {
                    self.turn = None;
                    hub.turn_active.store(false, Ordering::SeqCst);
                    self.session = res.and_then(Result::ok).flatten();
                    if self.session.is_none() {
                        fail_queued(&mut self.queued, AttachError::Unavailable);
                    }
                    if let Some(s) = &self.session {
                        let snap = build_snapshot(s, false).await;
                        hub.send_snapshot(snap.map_err(|error| snapshot_error(&error)));
                    }
                    if self.shutting_down && self.session.is_some() {
                        if let Some(s) = self.session.take() { s.shutdown().await; }
                        break;
                    }
                }
            }
        }
        fail_queued(&mut self.queued, AttachError::Unavailable);
        if let Some(s) = self.session.take() {
            s.shutdown().await;
        }
        hub.close();
    }

    async fn run_next_queued(&mut self, hub: &Arc<SessionHub>) -> bool {
        let Some(next) = self.queued.pop_front() else {
            return false;
        };
        match next {
            Queued::Prompt { prompt, reply } => {
                let result = start_turn(&mut self.session, &mut self.turn, hub, prompt);
                let _ = reply.send(result);
            }
            Queued::Effect(eff) => handle_effect(&self.session, eff, hub).await,
        }
        true
    }

    fn prompt(
        &mut self,
        client_id: &str,
        attach_id: Option<&str>,
        prompt: String,
        reply: oneshot::Sender<Result<(), AttachError>>,
        hub: &Arc<SessionHub>,
    ) {
        if !is_driver(hub, client_id, attach_id) {
            let _ = reply.send(Err(AttachError::NotAttached));
        } else if self.turn.is_some() {
            self.queued.push_back(Queued::Prompt { prompt, reply });
        } else {
            let result = start_turn(&mut self.session, &mut self.turn, hub, prompt);
            let _ = reply.send(result);
        }
    }

    async fn effect(
        &mut self,
        client_id: String,
        attach_id: Option<String>,
        effect: Effect,
        hub: &Arc<SessionHub>,
    ) {
        use std::sync::atomic::Ordering;
        if !is_driver(hub, &client_id, attach_id.as_deref()) {
            return;
        }
        if matches!(effect, Effect::Interrupt) {
            self.interrupt.store(true, Ordering::SeqCst);
        } else if matches!(effect, Effect::Quit) {
            if let Some(att) = attach_id {
                let _ = hub.clear_driver_attach(&client_id, &att);
            }
        } else if self.turn.is_some() {
            self.queued.push_back(Queued::Effect(effect));
        } else {
            handle_effect(&self.session, effect, hub).await;
        }
    }

    async fn handle_command(
        &mut self,
        cmd: crate::daemon::runtime::EngineCommand,
        hub: &Arc<SessionHub>,
    ) -> ActorStep {
        use crate::daemon::runtime::EngineCommand;
        use std::sync::atomic::Ordering;
        match cmd {
            EngineCommand::Status { reply } => self.status(reply),
            EngineCommand::Interrupt { now, reply } => self.interrupt_all(now, reply),
            EngineCommand::Shutdown { reply } => return self.shutdown(reply, hub).await,
            EngineCommand::SessionInit { reply } => self.session_init(reply, hub),
            EngineCommand::SessionAttach {
                client_id,
                attach_id,
                stream,
                reply,
            } => self.attach(client_id, attach_id, stream, reply, hub).await,
            EngineCommand::SessionDetach {
                client_id,
                attach_id,
            } => {
                if let Some(att) = attach_id {
                    let _ = hub.clear_driver_attach(&client_id, &att);
                }
            }
            EngineCommand::SessionPrompt {
                client_id,
                attach_id,
                prompt,
                reply,
            } => {
                self.prompt(&client_id, attach_id.as_deref(), prompt, reply, hub);
            }
            EngineCommand::SessionInterrupt {
                client_id,
                attach_id,
            } => {
                if is_driver(hub, &client_id, attach_id.as_deref()) {
                    self.interrupt.store(true, Ordering::SeqCst);
                }
            }
            EngineCommand::SessionEffect {
                client_id,
                attach_id,
                effect,
            } => {
                self.effect(client_id, attach_id, effect, hub).await;
            }
        }
        ActorStep::Continue
    }

    fn status(&self, reply: oneshot::Sender<crate::daemon::runtime::EngineStatus>) {
        let _ = reply.send(crate::daemon::runtime::EngineStatus {
            root_thread_id: Some(self.root_thread_id.clone()),
        });
    }

    fn interrupt_all(&self, now: bool, reply: oneshot::Sender<()>) {
        use std::sync::atomic::Ordering;
        // Both strengths set the session interrupt flag; `now` (pause
        // --now) skips any soft wait, which has no separate path here.
        let _ = now;
        if let Some(s) = self.session.as_ref() {
            s.request_interrupt();
        }
        self.interrupt.store(true, Ordering::SeqCst);
        let _ = reply.send(());
    }

    async fn shutdown(&mut self, reply: oneshot::Sender<()>, hub: &Arc<SessionHub>) -> ActorStep {
        self.shutting_down = true;
        fail_queued(&mut self.queued, AttachError::Unavailable);
        hub.close();
        if self.turn.is_some() {
            drop(reply);
            return ActorStep::Continue;
        }
        if let Some(s) = self.session.take() {
            s.shutdown().await;
        }
        let _ = reply.send(());
        ActorStep::Stop
    }

    fn session_init(&self, reply: oneshot::Sender<Result<InitInfo, String>>, hub: &SessionHub) {
        let _ = reply.send(Ok(InitInfo {
            protocol_version: PROTOCOL_VERSION,
            root_thread_id: self.root_thread_id.clone(),
            turn_active: self.turn.is_some(),
            driver_attached: hub.driver_attached(),
        }));
    }

    async fn attach(
        &mut self,
        client_id: String,
        attach_id: String,
        stream: DriverStream,
        reply: oneshot::Sender<Result<SessionSnapshot, AttachError>>,
        hub: &Arc<SessionHub>,
    ) {
        match hub.set_driver(&client_id, &attach_id, stream) {
            Ok(()) => {
                let snap = match &self.session {
                    Some(s) => build_snapshot(s, self.turn.is_some()).await,
                    None => Ok(SessionSnapshot {
                        root_thread_id: self.root_thread_id.clone(),
                        ..Default::default()
                    }),
                };
                if snap.is_err() {
                    hub.clear_driver_attach(&client_id, &attach_id);
                }
                let _ = reply.send(snap.map_err(|error| snapshot_error(&error)));
            }
            Err(e) => {
                let _ = reply.send(Err(e));
            }
        }
    }
}

/// Run the session actor on the engine thread until shutdown. Owns
/// the session between turns; a turn task owns it while running
/// (exactly like the in-process TUI host loop).
pub(crate) async fn run_actor(
    mut session: Session,
    hub: Arc<SessionHub>,
    commands: mpsc::UnboundedReceiver<crate::daemon::runtime::EngineCommand>,
) {
    session.set_ui_sink(Box::new(HubSink { hub: hub.clone() }));
    let _ = session.resume_pending_jobs().await;
    Actor::new(session).run(hub, commands).await;
}

fn start_turn(
    session_opt: &mut Option<Session>,
    turn: &mut Option<tokio::task::JoinHandle<Option<Session>>>,
    hub: &Arc<SessionHub>,
    prompt: String,
) -> Result<(), AttachError> {
    use std::sync::atomic::Ordering;
    let Some(mut session) = session_opt.take() else {
        return Err(AttachError::Unavailable);
    };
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
    Ok(())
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
        AttachError::SnapshotTooLarge => ErrorCode::PayloadTooLarge,
        AttachError::NotAttached => ErrorCode::NotAttached,
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

pub use super::session_conn::{
    detach_on_disconnect, dispatch_session, handle_session_request, Attached, ConnWriter,
    DispatchOutcome,
};
use super::snapshot::{build_snapshot, snapshot_error};
