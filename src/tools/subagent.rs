//! `stop_child`: a parent-only model tool that stops a running subagent
//! child thread (P1 §4.4). It verifies parenthood in the store, sends a
//! plain-text interrupt to the child via its thread handle, records the
//! stop, and flips the child closed exactly once (`close_thread_if_open`).
//! Closing stops the child's loop; already-running tool side effects are
//! not killed.

use crate::store::Db;
use async_trait::async_trait;
use infinity_agent_core::message::{InputMessage, InputMessageContent};
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_agent_core::traits::InputSender;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use rap_protocol::{ProviderCallId, ToolCallId};

/// Control message for the LocalSet task that owns the (non-`Send`)
/// `EmberSystem` handles (T00 Q7). The tool sends one of these and
/// awaits `reply` (`true` iff a system was installed and the
/// interrupt was attempted) instead of touching the system — this
/// replaces the former `unsafe impl Send/Sync` on a tool struct
/// holding `Arc<Mutex<Option<EmberSystem>>>`.
pub struct StopChildRequest {
    pub thread_id: String,
    pub reply: tokio::sync::oneshot::Sender<bool>,
}

/// Send half of the stop-child control channel.
pub type StopChildSender = tokio::sync::mpsc::UnboundedSender<StopChildRequest>;

pub struct StopChildTool {
    pub db: Db,
    pub stop_sender: StopChildSender,
}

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

        // Interrupt the child: plain user text via its thread handle, so an
        // in-flight completion winds down and flushes instead of being
        // abandoned mid-stream. Failures to resolve the handle are
        // ignored by the control task — the DB close below is what
        // stops the child's loop. The handles live in a LocalSet
        // control task (spawned by `Session::start`) because upstream
        // `EmberSystem` is `!Send`; this tool only sends a
        // `StopChildRequest` and awaits the reply. A closed channel
        // or a `false` reply (no system installed) is the former
        // "system is not installed" error, unchanged.
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<bool>();
        let sent = self.stop_sender.send(StopChildRequest {
            thread_id: target.clone(),
            reply: reply_tx,
        });
        if sent.is_err() || !matches!(reply_rx.await, Ok(true)) {
            return send_tool_result(
                context,
                &id,
                call_id,
                "Error: stop_child unavailable: agent system is not installed".into(),
            )
            .await;
        }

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
