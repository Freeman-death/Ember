//! `stop_child`: a parent-only model tool that stops a running subagent
//! child thread (P1 §4.4). It verifies parenthood in the store, sends a
//! plain-text interrupt to the child via its thread handle, records the
//! stop, and flips the child closed exactly once (`close_thread_if_open`).
//! Closing stops the child's loop; already-running tool side effects are
//! not killed.

use crate::agent::EmberSystem;
use crate::store::Db;
use async_trait::async_trait;
use infinity_agent_core::message::{InputMessage, InputMessageContent};
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_agent_core::traits::InputSender;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use rap_protocol::{ProviderCallId, ThreadId, ToolCallId};
use std::sync::{Arc, Mutex};

pub struct StopChildTool {
    pub db: Db,
    pub system_slot: Arc<Mutex<Option<EmberSystem>>>,
}

// SAFETY: upstream `LaunchingSystem` is `!Send`/`!Sync` (its launch registry
// is an `Rc`), so the slot cannot satisfy `Tool`'s `Send + Sync` bounds
// automatically. Every access to the boxed system goes through this mutex
// (held for the whole interrupt below) and happens on the local runtime's
// `spawn_local` thread — the same thread that drives every other tool and
// thread — so no concurrent access to the `Rc` registry can occur through
// this tool, and the system is never touched outside the lock.
unsafe impl Send for StopChildTool {}
unsafe impl Sync for StopChildTool {}

/// Deliver `text` back to the calling thread as this tool call's result,
/// following the `DelayedJobTool` denial pattern in `job.rs`.
async fn send_tool_result(
    context: &ToolContext<ChannelSender>,
    id: &ToolCallId,
    call_id: Option<ProviderCallId>,
    text: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let tool_call_id = id.as_str().to_owned();
    let msg = InputMessage {
        content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
            id: tool_call_id.clone(),
            call_id: call_id.map(|c| c.into_inner()),
            content: vec![ToolResultContent::Text(Text { text })],
        })),
        group_id: context.group_id.clone(),
        metadata: None,
        synthetic: None,
        display_as: None,
        subscription: false,
    };
    context
        .message_sender
        .send_to_input_queue(msg, &tool_call_id)
        .await
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
    Ok(())
}

#[async_trait]
impl Tool<ChannelSender> for StopChildTool {
    fn name(&self) -> &str {
        "stop_child"
    }
    fn description(&self) -> &str {
        "stop a running subagent child thread you spawned; use only for stuck or over-budget workers. Args: thread_id (string, required), report_to_parent (string, optional)."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "thread_id": {"type": "string", "description": "ID of the child thread to stop"},
                "report_to_parent": {"type": "string", "description": "Optional report appended to the stop result"}
            },
            "required": ["thread_id"]
        })
    }
    fn supports_sync(&self) -> bool {
        false
    }
    // The slot guard is held across the interrupt awaits on purpose: the
    // slot is the sole owner of the !Clone system and this runs on the
    // local thread via spawn_local (see the unsafe Send/Sync note above).
    #[allow(clippy::await_holding_lock)]
    async fn execute(
        &self,
        args: serde_json::Value,
        id: ToolCallId,
        call_id: Option<ProviderCallId>,
        context: &ToolContext<ChannelSender>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let caller = context.group_id.as_str().to_owned();
        let Some(target) = args.get("thread_id").and_then(|v| v.as_str()) else {
            return send_tool_result(
                context,
                &id,
                call_id,
                "Error: stop_child requires string arg 'thread_id'".into(),
            )
            .await;
        };
        let target = target.to_owned();
        let report_to_parent = args
            .get("report_to_parent")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned());

        // Only a parent can stop its own child.
        if self.db.thread_parent(&target).ok().flatten().as_deref() != Some(caller.as_str()) {
            return send_tool_result(
                context,
                &id,
                call_id,
                format!(
                    "Error: stop_child refused: thread {target} is not a child of this thread ({caller})"
                ),
            )
            .await;
        }

        // The system slot must hold a live system; checked without holding
        // the lock across any await.
        let system_present = match self.system_slot.lock() {
            Ok(guard) => guard.is_some(),
            Err(poisoned) => poisoned.into_inner().is_some(),
        };
        if !system_present {
            return send_tool_result(
                context,
                &id,
                call_id,
                "Error: stop_child unavailable: agent system is not installed".into(),
            )
            .await;
        }

        // Interrupt the child: plain user text via its thread handle, so an
        // in-flight completion winds down and flushes instead of being
        // abandoned mid-stream. Failures are ignored — the DB close below
        // is what stops the child's loop. `EmberSystem` is `!Send`, so the
        // handle work runs in a `spawn_local` task on the local runtime
        // (same pattern as `DelayedJobTool`'s watcher) and signals back
        // over a oneshot; this `execute` future stays `Send`.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let slot = self.system_slot.clone();
        let interrupt_target = target.clone();
        tokio::task::spawn_local(async move {
            {
                let guard = match slot.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if let Some(system) = guard.as_ref() {
                    let tid = ThreadId::from(interrupt_target);
                    if let Ok(Some(handle)) = system.thread_handle(&tid).await {
                        let _ = handle
                            .send_user_text("interrupt: stop requested by parent")
                            .await;
                    }
                }
            }
            let _ = done_tx.send(());
        });
        let _ = done_rx.await;

        // Flip first: only the caller that wins the close owns the stop
        // (and records the reason), so a duplicate stop can never
        // consume the first-wins reason or double-close. A store error
        // is reported as an error, never masked as "already closed".
        let flipped = match self.db.close_thread_if_open(&target) {
            Ok(f) => f,
            Err(e) => {
                return send_tool_result(
                    context,
                    &id,
                    call_id,
                    format!("Error: stop_child failed to close child {target}: {e}"),
                )
                .await;
            }
        };
        if !flipped {
            return send_tool_result(
                context,
                &id,
                call_id,
                format!(
                    "Child thread {target} was already closed; stop_child did not close it again."
                ),
            )
            .await;
        }
        let _ = self.db.record_stop(&target, "stopped from parent tool");

        let mut text = format!(
            "Stopped child thread {target}. Partial work may exist; in-flight tool side effects were not killed."
        );
        if let Some(report) = report_to_parent {
            text.push_str(&format!(" Report: {report}"));
        }
        send_tool_result(context, &id, call_id, text).await
    }
}
