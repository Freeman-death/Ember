//! `stop_child`: a parent-only model tool that stops a running subagent
//! child thread (P1 §4.4). It verifies parenthood in the store, sends a
//! plain-text interrupt to the child via its thread handle, records the
//! stop, and flips the child closed exactly once (`close_thread_if_open`).
//! Closing stops the child's loop; already-running tool side effects are
//! not killed.

use crate::store::Db;
use crate::tools::send_tool_result;
use async_trait::async_trait;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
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
        let Some((target, report_to_parent)) = parse_stop_args(&args) else {
            send_tool_result(
                context,
                &id,
                call_id,
                "Error: stop_child requires string arg 'thread_id'".into(),
            )
            .await?;
            return Ok(());
        };

        // Only a parent can stop its own child.
        if self.db.thread_parent(&target).ok().flatten().as_deref() != Some(caller.as_str()) {
            send_tool_result(
                context,
                &id,
                call_id,
                format!(
                    "Error: stop_child refused: thread {target} is not a child of this thread ({caller})"
                ),
            )
            .await?;
            return Ok(());
        }

        if !interrupt_child(&self.stop_sender, &target).await {
            send_tool_result(
                context,
                &id,
                call_id,
                "Error: stop_child unavailable: agent system is not installed".into(),
            )
            .await?;
            return Ok(());
        }

        // Flip first: only the caller that wins the close owns the stop
        // (and records the reason), so a duplicate stop can never
        // consume the first-wins reason or double-close. A store error
        // is reported as an error, never masked as "already closed".
        let flipped = match self.db.close_thread_if_open(&target) {
            Ok(f) => f,
            Err(e) => {
                send_tool_result(
                    context,
                    &id,
                    call_id,
                    format!("Error: stop_child failed to close child {target}: {e}"),
                )
                .await?;
                return Ok(());
            }
        };
        if !flipped {
            send_tool_result(
                context,
                &id,
                call_id,
                format!(
                    "Child thread {target} was already closed; stop_child did not close it again."
                ),
            )
            .await?;
            return Ok(());
        }
        let _ = self.db.record_stop(&target, "stopped from parent tool");

        send_tool_result(
            context,
            &id,
            call_id,
            stopped_text(&target, report_to_parent.as_deref()),
        )
        .await?;
        Ok(())
    }
}

/// `(thread_id, report_to_parent)` from tool args; `None` when
/// `thread_id` is missing/not a string. Extracted verbatim from
/// `execute`.
fn parse_stop_args(args: &serde_json::Value) -> Option<(String, Option<String>)> {
    let target = args.get("thread_id").and_then(|v| v.as_str())?;
    let report_to_parent = args
        .get("report_to_parent")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned());
    Some((target.to_owned(), report_to_parent))
}

/// Interrupt the child: plain user text via its thread handle, so an
/// in-flight completion winds down and flushes instead of being
/// abandoned mid-stream. Failures to resolve the handle are
/// ignored by the control task — the DB close in `execute` is what
/// stops the child's loop. The handles live in a LocalSet
/// control task (spawned by `Session::start`) because upstream
/// `EmberSystem` is `!Send`; this tool only sends a
/// `StopChildRequest` and awaits the reply. A closed channel
/// or a `false` reply (no system installed) returns `false`.
async fn interrupt_child(stop_sender: &StopChildSender, target: &str) -> bool {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<bool>();
    let sent = stop_sender.send(StopChildRequest {
        thread_id: target.to_owned(),
        reply: reply_tx,
    });
    sent.is_ok() && matches!(reply_rx.await, Ok(true))
}

/// Success text for a won stop. Extracted verbatim from `execute`.
fn stopped_text(target: &str, report_to_parent: Option<&str>) -> String {
    let mut text = format!(
        "Stopped child thread {target}. Partial work may exist; in-flight tool side effects were not killed."
    );
    if let Some(report) = report_to_parent {
        text.push_str(&format!(" Report: {report}"));
    }
    text
}
