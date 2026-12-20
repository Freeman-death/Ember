//! Control-socket session dispatch (T01 slice 6): `session.*` and
//! `approval.decide` requests on a real connection, where the
//! attached driver's frames stream back over the shared writer.

use super::transport;
use crate::daemon::protocol::{ErrorCode, Request, RequestEnvelope, ResponseEnvelope};
use crate::daemon::runtime::EngineControl;
use crate::daemon::session::{attach_error_code, AttachError, DecideError, SessionHub};
use crate::tui::Effect;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::BufWriter;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{mpsc, Notify};

// ------------------------------------------------- control-socket dispatch

/// Shared connection writer (session streams forward onto it too).
pub type ConnWriter = Arc<tokio::sync::Mutex<BufWriter<OwnedWriteHalf>>>;

/// Connection liveness. A frame that could not be published whole leaves the
/// stream untrustworthy, so the connection must stop instead of keeping its
/// [`MAX_CONNECTIONS`] slot for a peer that stopped draining. The read loop
/// waits on this alongside the next request.
#[derive(Clone, Default)]
pub struct ConnHealth(Arc<ConnHealthInner>);

#[derive(Default)]
struct ConnHealthInner {
    dead: AtomicBool,
    closed: Notify,
}

impl ConnHealth {
    pub fn is_dead(&self) -> bool {
        self.0.dead.load(Ordering::SeqCst)
    }

    /// Record an unpublishable frame. `notify_one` keeps a permit, so a wake
    /// that lands before the read loop parks is not lost.
    pub fn mark_dead(&self) {
        self.0.dead.store(true, Ordering::SeqCst);
        self.0.closed.notify_one();
    }

    /// Resolve once the connection has been marked dead (immediately if it
    /// already was).
    pub async fn wait_dead(&self) {
        if self.is_dead() {
            return;
        }
        let notified = self.0.closed.notified();
        if self.is_dead() {
            return;
        }
        notified.await;
    }
}

/// A live attach on this connection. Its frame forwarder is stopped
/// cooperatively — never aborted — so a logical response is always either
/// wholly on the wire or never started. Aborting the task instead could
/// cancel it inside a socket write, truncating a response and leaving the
/// stream unparseable for every frame that followed.
pub struct Attached {
    pub client_id: String,
    pub attach_id: String,
    /// Set before the daemon writes anything after a detach. The
    /// forwarder checks it while holding the connection writer lock, so
    /// it is totally ordered against every other frame.
    stop: Arc<AtomicBool>,
    /// Wakes the forwarder so it observes `stop` without waiting for
    /// another event. `notify_one` keeps a permit, so a wake that lands
    /// before the forwarder parks is not lost.
    wake: Arc<Notify>,
}

impl Attached {
    /// Ask the forwarder to stop after the frame it is writing (if any).
    fn stop_and_wake(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }
}

/// Result of one session request on a connection.
pub enum DispatchOutcome {
    None,
    Attached(Attached),
    /// Explicit detach: `attach_id` was the frame/connection scope and
    /// `cleared` reports whether it actually released the driver.
    Detached {
        attach_id: Option<String>,
        cleared: bool,
    },
}

pub async fn write_conn(writer: &ConnWriter, frame: &ResponseEnvelope) -> io::Result<()> {
    transport::write_required_response(writer, frame).await
}

/// Handle one `session.*` / `approval.decide` request on a real
/// connection. Writes the reply frame itself; returns the attach
/// guard when ownership was claimed.
pub async fn dispatch_session(
    env: &RequestEnvelope,
    engine: &EngineControl,
    hub: &Arc<SessionHub>,
    writer: ConnWriter,
    attached: &Option<Attached>,
    health: &ConnHealth,
) -> io::Result<DispatchOutcome> {
    match &env.cmd {
        Request::SessionInit { .. } => session_init(env, engine, &writer).await,
        Request::SessionAttach { client_id } => {
            session_attach(env, client_id, engine, hub, &writer, health).await
        }
        Request::SessionDetach {
            client_id,
            attach_id,
        } => session_detach(env, client_id, attach_id, engine, hub, &writer, attached).await,
        Request::SessionPrompt {
            client_id,
            attach_id,
            prompt,
        } => {
            session_prompt(
                env, client_id, attach_id, prompt, engine, hub, writer, health,
            )
            .await
        }
        Request::SessionInterrupt {
            client_id,
            attach_id,
        } => session_interrupt(env, client_id, attach_id, engine, hub, &writer).await,
        Request::SessionEffect {
            client_id,
            attach_id,
            effect,
        } => session_effect(env, client_id, attach_id, effect, engine, hub, &writer).await,
        Request::ApprovalDecide {
            client_id,
            attach_id,
            request_id,
            bound_hash,
            allow,
        } => {
            approval_decide(
                env, client_id, attach_id, request_id, bound_hash, *allow, hub, &writer,
            )
            .await
        }
        _ => Ok(DispatchOutcome::None),
    }
}

async fn not_attached(writer: &ConnWriter, id: &str) -> io::Result<()> {
    let frame = ResponseEnvelope::error(
        id,
        ErrorCode::NotAttached,
        "this client does not drive the session",
    );
    write_conn(writer, &frame).await
}

async fn accepted(writer: &ConnWriter, id: &str) -> io::Result<()> {
    write_conn(
        writer,
        &ResponseEnvelope::reply(id, serde_json::json!({ "accepted": true })),
    )
    .await
}

async fn session_init(
    env: &RequestEnvelope,
    engine: &EngineControl,
    writer: &ConnWriter,
) -> io::Result<DispatchOutcome> {
    match engine.session_init().await {
        Ok(info) => {
            let result = serde_json::json!({
                "protocol_version": info.protocol_version,
                "root_thread_id": info.root_thread_id,
                "turn_active": info.turn_active,
                "driver_attached": info.driver_attached,
            });
            write_conn(writer, &ResponseEnvelope::reply(&env.id, result)).await?;
        }
        Err(e) => {
            let frame = ResponseEnvelope::error(&env.id, ErrorCode::Internal, e.to_string());
            write_conn(writer, &frame).await?;
        }
    }
    Ok(DispatchOutcome::None)
}

async fn session_attach(
    env: &RequestEnvelope,
    client_id: &str,
    engine: &EngineControl,
    hub: &SessionHub,
    writer: &ConnWriter,
    health: &ConnHealth,
) -> io::Result<DispatchOutcome> {
    let (tx, mut rx) = mpsc::unbounded_channel::<ResponseEnvelope>();
    let stop = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(Notify::new());
    let fwd_writer = writer.clone();
    let fwd_stop = Arc::clone(&stop);
    let fwd_wake = Arc::clone(&wake);
    let fwd_health = health.clone();
    // The forwarder exits only between frames. `write_response_unless_stopped`
    // re-checks the stop flag under the writer lock, so a frame is either
    // published whole or not at all — no interleaving, no truncation.
    tokio::spawn(async move {
        loop {
            if fwd_stop.load(Ordering::SeqCst) {
                break;
            }
            let frame = tokio::select! {
                biased;
                () = fwd_wake.notified() => break,
                frame = rx.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            };
            match transport::write_response_unless_stopped(&fwd_writer, &frame, &fwd_stop).await {
                // The attach was released before this frame started.
                Ok(None) => break,
                // The socket could not take the whole frame: stop, and tell
                // the read loop to release the connection.
                Err(_) => {
                    fwd_health.mark_dead();
                    break;
                }
                // `false` means an oversized frame was replaced by a
                // correlated error and forwarding may continue.
                Ok(Some(_)) => {}
            }
        }
    });
    match engine.session_attach(client_id, &env.id, tx).await {
        Ok(snap) => {
            let attached = Attached {
                client_id: client_id.to_string(),
                attach_id: env.id.clone(),
                stop,
                wake,
            };
            if let Err(err) = transport::write_reply(writer, &env.id, &snap).await {
                detach_on_disconnect(engine, hub, &attached);
                return Err(err);
            }
            Ok(DispatchOutcome::Attached(attached))
        }
        Err(e) => {
            // No attach guard exists yet, so stop the forwarder directly.
            stop.store(true, Ordering::SeqCst);
            wake.notify_one();
            let frame = ResponseEnvelope::error(&env.id, attach_error_code(e), e.to_string());
            write_conn(writer, &frame).await?;
            Ok(DispatchOutcome::None)
        }
    }
}

async fn session_detach(
    env: &RequestEnvelope,
    client_id: &str,
    attach_id: &Option<String>,
    engine: &EngineControl,
    hub: &SessionHub,
    writer: &ConnWriter,
    attached: &Option<Attached>,
) -> io::Result<DispatchOutcome> {
    // Scoped to the attach that issued the frame. An explicit id must
    // match the live attach; a missing id falls back only to this
    // connection's own attach (the old field-less shape). A stale
    // scope never clears, and the reply reports the real outcome.
    let resolved = attach_id.clone().or_else(|| {
        attached
            .as_ref()
            .filter(|a| a.client_id == client_id)
            .map(|a| a.attach_id.clone())
    });
    engine.session_detach(client_id, resolved.as_deref());
    let cleared = resolved
        .as_deref()
        .map(|att| hub.clear_driver_attach(client_id, att))
        .unwrap_or(false);
    // Stop this connection's own forwarder before acknowledging the
    // detach: `write_response_unless_stopped` checks the flag under the
    // writer lock, so no queued frame can be published after the reply
    // and the frame already in flight (if any) still finishes whole.
    // Only an explicit detach that actually released *this* attachment may
    // stop it: a rejected or stale frame (wrong client id, or an attach id
    // the hub does not attribute to this connection) reports
    // `detached: false` and must leave the live stream running.
    if let Some(att) = attached.as_ref().filter(|att| {
        cleared && att.client_id == client_id && resolved.as_deref() == Some(att.attach_id.as_str())
    }) {
        att.stop_and_wake();
    }
    let reply = ResponseEnvelope::reply(&env.id, serde_json::json!({ "detached": cleared }));
    write_conn(writer, &reply).await?;
    Ok(DispatchOutcome::Detached {
        attach_id: resolved,
        cleared,
    })
}

#[allow(clippy::too_many_arguments)]
async fn session_prompt(
    env: &RequestEnvelope,
    client_id: &str,
    attach_id: &Option<String>,
    prompt: &str,
    engine: &EngineControl,
    hub: &SessionHub,
    writer: ConnWriter,
    health: &ConnHealth,
) -> io::Result<DispatchOutcome> {
    if !hub.driver_is(client_id, attach_id.as_deref()) {
        not_attached(&writer, &env.id).await?;
        return Ok(DispatchOutcome::None);
    }
    // Enqueue synchronously to preserve connection order, then await
    // the verdict independently. In particular, an approval decision
    // behind a queued prompt remains readable while the engine thread
    // waits for it.
    let verdict = engine.session_prompt(client_id, attach_id.as_deref(), prompt);
    let id = env.id.clone();
    let verdict_health = health.clone();
    tokio::spawn(async move {
        let result = match verdict {
            Ok(rx) => rx.await.unwrap_or(Err(AttachError::Unavailable)),
            Err(e) => Err(e),
        };
        let frame = match result {
            Ok(()) => ResponseEnvelope::reply(id, serde_json::json!({ "accepted": true })),
            Err(e) => ResponseEnvelope::error(id, attach_error_code(e), e.to_string()),
        };
        if write_conn(&writer, &frame).await.is_err() {
            verdict_health.mark_dead();
        }
    });
    Ok(DispatchOutcome::None)
}

async fn session_interrupt(
    env: &RequestEnvelope,
    client_id: &str,
    attach_id: &Option<String>,
    engine: &EngineControl,
    hub: &SessionHub,
    writer: &ConnWriter,
) -> io::Result<DispatchOutcome> {
    if !hub.driver_is(client_id, attach_id.as_deref()) {
        not_attached(writer, &env.id).await?;
    } else {
        engine.session_interrupt(client_id, attach_id.as_deref());
        accepted(writer, &env.id).await?;
    }
    Ok(DispatchOutcome::None)
}

async fn session_effect(
    env: &RequestEnvelope,
    client_id: &str,
    attach_id: &Option<String>,
    effect: &crate::daemon::protocol::EffectWire,
    engine: &EngineControl,
    hub: &SessionHub,
    writer: &ConnWriter,
) -> io::Result<DispatchOutcome> {
    if !hub.driver_is(client_id, attach_id.as_deref()) {
        not_attached(writer, &env.id).await?;
    } else {
        engine.session_effect(
            client_id,
            attach_id.as_deref(),
            Effect::from(effect.clone()),
        );
        accepted(writer, &env.id).await?;
    }
    Ok(DispatchOutcome::None)
}

#[allow(clippy::too_many_arguments)]
async fn approval_decide(
    env: &RequestEnvelope,
    client_id: &str,
    attach_id: &Option<String>,
    request_id: &str,
    bound_hash: &str,
    allow: bool,
    hub: &SessionHub,
    writer: &ConnWriter,
) -> io::Result<DispatchOutcome> {
    let frame = match hub.decide(
        client_id,
        attach_id.as_deref(),
        request_id,
        bound_hash,
        allow,
    ) {
        Ok(()) => ResponseEnvelope::reply(&env.id, serde_json::json!({ "decided": true })),
        Err(DecideError::NotAttached) => ResponseEnvelope::error(
            &env.id,
            ErrorCode::NotAttached,
            "this client does not drive the session",
        ),
        Err(DecideError::NoPending | DecideError::Mismatch) => ResponseEnvelope::error(
            &env.id,
            ErrorCode::BadRequest,
            "approval decision does not match the pending request",
        ),
    };
    write_conn(writer, &frame).await?;
    Ok(DispatchOutcome::None)
}

/// Apply one parsed session request to the connection's attach state.
pub async fn handle_session_request(
    env: &RequestEnvelope,
    engine: &EngineControl,
    hub: &Arc<SessionHub>,
    writer: ConnWriter,
    attached: &mut Option<Attached>,
    health: &ConnHealth,
) -> io::Result<()> {
    match dispatch_session(env, engine, hub, writer, attached, health).await? {
        DispatchOutcome::Attached(new_attached) => {
            if let Some(old) = attached.take() {
                detach_on_disconnect(engine, hub, &old);
            }
            *attached = Some(new_attached);
        }
        DispatchOutcome::Detached { attach_id, cleared } => {
            let mine = attached
                .as_ref()
                .is_some_and(|att| attach_id.as_deref() == Some(att.attach_id.as_str()));
            if cleared && mine {
                // `session_detach` already asked the forwarder to stop
                // before it acknowledged; dropping the guard only releases
                // the rest of the attach state.
                let _ = attached.take();
            }
        }
        DispatchOutcome::None => {}
    }
    Ok(())
}

/// Disconnect cleanup for one connection's attach: stop forwarding,
/// release ownership. The daemon session itself survives.
pub fn detach_on_disconnect(engine: &EngineControl, hub: &SessionHub, attached: &Attached) {
    attached.stop_and_wake();
    engine.session_detach(&attached.client_id, Some(&attached.attach_id));
    hub.clear_driver_attach(&attached.client_id, &attached.attach_id);
}

/// Whether a request belongs to the slice-6 session surface.
pub fn is_session_request(cmd: &Request) -> bool {
    matches!(
        cmd,
        Request::SessionInit { .. }
            | Request::SessionAttach { .. }
            | Request::SessionDetach { .. }
            | Request::SessionPrompt { .. }
            | Request::SessionInterrupt { .. }
            | Request::SessionEffect { .. }
            | Request::ApprovalDecide { .. }
    )
}
