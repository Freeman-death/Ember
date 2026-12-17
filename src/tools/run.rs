//! Main conversation only. All writes go through the same daemon as ember run.
use super::{send_tool_result, Approver, Db};
use crate::daemon::{client, control::ControlConfig, protocol::Request};
use async_trait::async_trait;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use rap_protocol::{ProviderCallId, ToolCallId};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc, time::Duration};

pub(super) fn register(
    tools: &mut crate::safety::Registry,
    db: &Db,
    approver: &Arc<dyn Approver>,
    dir: &Path,
) {
    use crate::safety::Id;
    for id in [Id::RunStart, Id::RunStatus, Id::RunCommand] {
        tools.push(RunTool {
            id,
            db: db.clone(),
            approver: approver.clone(),
            socket: ControlConfig::resolve(dir).socket_path,
        });
    }
}
impl crate::safety::Classified for RunTool {
    fn catalog_id(&self) -> crate::safety::Id {
        self.id
    }
}
struct RunTool {
    id: crate::safety::Id,
    db: Db,
    approver: Arc<dyn Approver>,
    socket: std::path::PathBuf,
}

fn request(name: &str, args: &Value) -> Option<Request> {
    let field = |key: &str| {
        args.get(key)?
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    let run = || field("run_id");
    Some(match name {
        "run_start" => Request::RunStart {
            def_id: field("def_id")?,
            input: args.get("input").cloned().unwrap_or_else(|| json!({})),
            mode: match args.get("mode") {
                None => "auto".into(),
                Some(v) if v == "auto" || v == "step" => v.as_str()?.into(),
                _ => return None,
            },
        },
        "run_status" => Request::RunStatus { run_id: run()? },
        "run_command" => match args.get("command")?.as_str()? {
            "pause" => Request::WorkflowPause { run_id: run()? },
            "resume" => Request::WorkflowResume { run_id: run()? },
            "cancel" => Request::RunCancel { run_id: run()? },
            "continue" => Request::RunContinue {
                run_id: run()?,
                node_key: None,
                branch_id: None,
            },
            _ => return None,
        },
        _ => return None,
    })
}
impl RunTool {
    async fn invoke(&self, thread: &str, id: &str, args: &Value) -> Result<String, &'static str> {
        let allowed: bool = self
            .db
            .lock()
            .and_then(|db| {
                Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM threads t LEFT JOIN thread_scopes s USING(thread_id)
             JOIN agent_roles a ON a.role='main' AND a.status='active'
             WHERE t.thread_id=?1 AND t.parent_thread_id IS NULL AND s.run_id IS NULL
             AND t.deleted_at IS NULL AND t.is_compaction=0 AND t.closed=0
             AND COALESCE(s.role,'root')='root'
             AND s.parent_thread_id IS NULL AND COALESCE(s.agent_role,'main')='main')",
             [thread],|r|r.get(0))?)
            })
            .unwrap_or(false);
        if !allowed {
            return Err("main conversation required");
        }
        let cmd = request(self.id.name(), args).ok_or("invalid run arguments")?;
        if self.id.name() != "run_status" {
            let summary = args.to_string();
            if summary.len() > 4096
                || crate::safety::authorize(
                    &self.db,
                    self.approver.as_ref(),
                    self.id.name(),
                    &summary,
                    thread,
                    id,
                )
                .is_err()
            {
                return Err("run action denied");
            }
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let frames = tokio::time::timeout(
            Duration::from_secs(15),
            client::run_command(&self.socket, &request_id, cmd),
        )
        .await
        .map_err(|_| "run outcome unknown, check status")?
        .map_err(|_| "daemon request failed")?;
        if frames.last().is_none_or(|f| f.id != request_id) {
            return Err("invalid daemon response");
        }
        client::reply_value(&frames)
            .map(|v| v.to_string())
            .map_err(|_| "run request rejected")
    }
}
#[async_trait]
impl Tool<ChannelSender> for RunTool {
    fn name(&self) -> &str {
        self.id.name()
    }
    fn description(&self) -> &str {
        match self.id.name() {
            "run_start" => "Start a published workflow definition",
            "run_status" => "Inspect one workflow run",
            _ => "Pause, resume, continue or cancel a workflow run",
        }
    }
    fn parameters(&self) -> Value {
        let text = json!({"type":"string"});
        let (properties, required) = match self.id.name() {
            "run_start" => (
                json!({"def_id":text,"mode":{"enum":["auto","step"]},"input":{"type":"object"}}),
                json!(["def_id"]),
            ),
            "run_status" => (json!({"run_id":text}), json!(["run_id"])),
            _ => (
                json!({"run_id":text,"command":{"enum":["pause","resume","continue","cancel"]}}),
                json!(["run_id", "command"]),
            ),
        };
        json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
    }
    fn supports_sync(&self) -> bool {
        false
    }
    async fn execute(
        &self,
        args: Value,
        id: ToolCallId,
        call_id: Option<ProviderCallId>,
        context: &ToolContext<ChannelSender>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let text = self
            .invoke(context.group_id.as_str(), id.as_str(), &args)
            .await
            .unwrap_or_else(|e| format!("Error: {e}"));
        send_tool_result(context, &id, call_id, text).await?;
        Ok(())
    }
}
#[test]
fn run_commands_cannot_forward_approval_decisions() {
    assert!(request("run_command", &json!({"command":"decide","run_id":"r"})).is_none());
    assert!(matches!(
        request("run_command", &json!({"command":"pause","run_id":"r"})),
        Some(Request::WorkflowPause { .. })
    ));
}
