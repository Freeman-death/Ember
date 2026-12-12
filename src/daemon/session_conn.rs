//! Control-socket session dispatch (T01 slice 6): `session.*` and
//! `approval.decide` requests on a real connection, where the
//! attached driver's frames stream back over the shared writer.

use crate::daemon::protocol::{ErrorCode, Request, RequestEnvelope, ResponseEnvelope};
use crate::daemon::runtime::EngineControl;
use crate::daemon::session::{attach_error_code, DecideError, SessionHub};
use crate::tui::Effect;
use std::io;
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufWriter};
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

pub async fn write_conn(writer: &ConnWriter, frame: &ResponseEnvelope) -> io::Result<()> {
    let line = crate::daemon::protocol::to_line(frame).map_err(|_| io::Error::other("encode"))?;
    let mut g = writer.lock().await;
    g.write_all(line.as_bytes()).await?;
    g.flush().await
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
) -> io::Result<Option<Attached>> {
    match &env.cmd {
        Request::SessionInit { .. } => {
            match engine.session_init().await {
                Ok(info) => {
                    let result = serde_json::json!({
                        "protocol_version": info.protocol_version,
                        "root_thread_id": info.root_thread_id,
                        "turn_active": info.turn_active,
                        "driver_attached": info.driver_attached,
                    });
                    write_conn(&writer, &ResponseEnvelope::reply(&env.id, result)).await?;
                }
                Err(e) => {
                    write_conn(
                        &writer,
                        &ResponseEnvelope::error(&env.id, ErrorCode::Internal, e.to_string()),
                    )
                    .await?;
                }
            }
            Ok(None)
        }
        Request::SessionAttach { client_id } => {
            let (tx, mut rx) = mpsc::unbounded_channel::<ResponseEnvelope>();
            let fwd_writer = writer.clone();
            let abort = tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    if write_conn(&fwd_writer, &frame).await.is_err() {
                        break;
                    }
                }
            })
            .abort_handle();
            match engine.session_attach(client_id, &env.id, tx).await {
                Ok(snap) => {
                    let result = serde_json::to_value(&snap).unwrap_or(serde_json::Value::Null);
                    write_conn(&writer, &ResponseEnvelope::reply(&env.id, result)).await?;
                    Ok(Some(Attached {
                        client_id: client_id.clone(),
                        attach_id: env.id.clone(),
                        abort,
                    }))
                }
                Err(e) => {
                    abort.abort();
                    write_conn(
                        &writer,
                        &ResponseEnvelope::error(&env.id, attach_error_code(e), e.to_string()),
                    )
                    .await?;
                    Ok(None)
                }
            }
        }
        Request::SessionDetach {
            client_id,
            attach_id,
        } => {
            // Scoped to the attach that issued the frame. A missing
            // or mismatched id never clears (fail closed): a stale
            // detach queued before a same-id reconnect must not evict
            // the newer attach. The synchronous hub clear keeps the
            // `detached` reply honest; the actor command carries the
            // same scope for session state.
            let attach_id = attach_id.as_deref().or_else(|| {
                attached
                    .as_ref()
                    .filter(|a| a.client_id == *client_id)
                    .map(|a| a.attach_id.as_str())
            });
            engine.session_detach(client_id, attach_id);
            if let Some(att) = attach_id {
                hub.clear_driver_attach(client_id, att);
            }
            write_conn(
                &writer,
                &ResponseEnvelope::reply(&env.id, serde_json::json!({ "detached": true })),
            )
            .await?;
            Ok(None)
        }
        Request::SessionPrompt { client_id, prompt } => {
            if !hub.driver_is(client_id) {
                write_conn(
                    &writer,
                    &ResponseEnvelope::error(
                        &env.id,
                        ErrorCode::NotAttached,
                        "this client does not drive the session",
                    ),
                )
                .await?;
            } else {
                // Await the actor's verdict before claiming acceptance:
                // a prompt rejected at the actor (e.g. driver state
                // changed between the check above and dispatch)
                // surfaces as an error, never a silent drop.
                match engine.session_prompt(client_id, prompt).await {
                    Ok(()) => {
                        write_conn(
                            &writer,
                            &ResponseEnvelope::reply(
                                &env.id,
                                serde_json::json!({ "accepted": true }),
                            ),
                        )
                        .await?;
                    }
                    Err(e) => {
                        write_conn(
                            &writer,
                            &ResponseEnvelope::error(&env.id, attach_error_code(e), e.to_string()),
                        )
                        .await?;
                    }
                }
            }
            Ok(None)
        }
        Request::SessionInterrupt { client_id } => {
            if !hub.driver_is(client_id) {
                write_conn(
                    &writer,
                    &ResponseEnvelope::error(
                        &env.id,
                        ErrorCode::NotAttached,
                        "this client does not drive the session",
                    ),
                )
                .await?;
            } else {
                engine.session_interrupt(client_id);
                write_conn(
                    &writer,
                    &ResponseEnvelope::reply(&env.id, serde_json::json!({ "accepted": true })),
                )
                .await?;
            }
            Ok(None)
        }
        Request::SessionEffect { client_id, effect } => {
            if !hub.driver_is(client_id) {
                write_conn(
                    &writer,
                    &ResponseEnvelope::error(
                        &env.id,
                        ErrorCode::NotAttached,
                        "this client does not drive the session",
                    ),
                )
                .await?;
            } else {
                engine.session_effect(client_id, Effect::from(effect.clone()));
                write_conn(
                    &writer,
                    &ResponseEnvelope::reply(&env.id, serde_json::json!({ "accepted": true })),
                )
                .await?;
            }
            Ok(None)
        }
        Request::ApprovalDecide {
            client_id,
            request_id,
            bound_hash,
            allow,
        } => {
            let frame = match hub.decide(client_id, request_id, bound_hash, *allow) {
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
            write_conn(&writer, &frame).await?;
            Ok(None)
        }
        _ => Ok(None),
    }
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
