//! Control-socket session dispatch (T01 slice 6): `session.*` and
//! `approval.decide` requests on a real connection, where the
//! attached driver's frames stream back over the shared writer.

use super::transport;
use crate::daemon::protocol::{ErrorCode, Request, RequestEnvelope, ResponseEnvelope};
use crate::daemon::runtime::EngineControl;
use crate::daemon::session::{attach_error_code, AttachError, DecideError, SessionHub};
use crate::tui::Effect;
use std::io;
use std::sync::Arc;
use tokio::io::BufWriter;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

// ------------------------------------------------- control-socket dispatch

/// Shared connection writer (session streams forward onto it too).
pub type ConnWriter = Arc<tokio::sync::Mutex<BufWriter<OwnedWriteHalf>>>;

/// A live attach on this connection: aborting `abort` stops the
/// frame forwarder; disconnect also detaches the driver.
pub struct Attached {
    pub client_id: String,
    pub attach_id: String,
    pub abort: AbortHandle,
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
) -> io::Result<DispatchOutcome> {
    match &env.cmd {
        Request::SessionInit { .. } => session_init(env, engine, &writer).await,
        Request::SessionAttach { client_id } => {
            session_attach(env, client_id, engine, hub, &writer).await
        }
        Request::SessionDetach {
            client_id,
            attach_id,
        } => session_detach(env, client_id, attach_id, engine, hub, &writer, attached).await,
        Request::SessionPrompt {
            client_id,
            attach_id,
            prompt,
        } => session_prompt(env, client_id, attach_id, prompt, engine, hub, writer).await,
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
) -> io::Result<DispatchOutcome> {
    let (tx, mut rx) = mpsc::unbounded_channel::<ResponseEnvelope>();
    let fwd_writer = writer.clone();
    let abort = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if transport::write_response(&fwd_writer, &frame)
                .await
                .is_err()
            {
                break;
            }
        }
    })
    .abort_handle();
    match engine.session_attach(client_id, &env.id, tx).await {
        Ok(snap) => {
            let result = serde_json::to_value(&snap).unwrap_or(serde_json::Value::Null);
            let attached = Attached {
                client_id: client_id.to_string(),
                attach_id: env.id.clone(),
                abort,
            };
            if let Err(err) = write_conn(writer, &ResponseEnvelope::reply(&env.id, result)).await {
                detach_on_disconnect(engine, hub, &attached);
                return Err(err);
            }
            Ok(DispatchOutcome::Attached(attached))
        }
        Err(e) => {
            abort.abort();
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
    let reply = ResponseEnvelope::reply(&env.id, serde_json::json!({ "detached": cleared }));
    write_conn(writer, &reply).await?;
    Ok(DispatchOutcome::Detached {
        attach_id: resolved,
        cleared,
    })
}

async fn session_prompt(
    env: &RequestEnvelope,
    client_id: &str,
    attach_id: &Option<String>,
    prompt: &str,
    engine: &EngineControl,
    hub: &SessionHub,
    writer: ConnWriter,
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
    tokio::spawn(async move {
        let result = match verdict {
            Ok(rx) => rx.await.unwrap_or(Err(AttachError::Unavailable)),
            Err(e) => Err(e),
        };
        let frame = match result {
            Ok(()) => ResponseEnvelope::reply(id, serde_json::json!({ "accepted": true })),
            Err(e) => ResponseEnvelope::error(id, attach_error_code(e), e.to_string()),
        };
        let _ = write_conn(&writer, &frame).await;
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
) -> io::Result<()> {
    match dispatch_session(env, engine, hub, writer.clone(), attached).await? {
        DispatchOutcome::Attached(new_attached) => {
            if let Some(old) = attached.take() {
                let _guard = writer.lock().await;
                detach_on_disconnect(engine, hub, &old);
            }
            *attached = Some(new_attached);
        }
        DispatchOutcome::Detached { attach_id, cleared } => {
            let mine = attached
                .as_ref()
                .is_some_and(|att| attach_id.as_deref() == Some(att.attach_id.as_str()));
            if cleared && mine {
                if let Some(old) = attached.take() {
                    // On a live connection, let any in-progress logical
                    // response finish before cancelling its forwarder.
                    let _guard = writer.lock().await;
                    old.abort.abort();
                }
            }
        }
        DispatchOutcome::None => {}
    }
    Ok(())
}

/// Disconnect cleanup for one connection's attach: stop forwarding,
/// release ownership. The daemon session itself survives.
pub fn detach_on_disconnect(engine: &EngineControl, hub: &SessionHub, attached: &Attached) {
    attached.abort.abort();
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
