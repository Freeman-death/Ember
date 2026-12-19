//! T03 uses the same leased queue and dispatcher as ingress. Notification
//! events are durable evidence only until a channel owns delivery.
use super::now_unix;
use crate::dispatcher::{DaemonCtx, EventHandler, HandlerOutcome, HandlerRegistry};
use crate::store::{runs::WorkflowRunError, EventRecord};
use async_trait::async_trait;
use std::sync::Arc;

struct WorkflowHandler;

pub(super) fn register(registry: &mut HandlerRegistry) {
    let handler: Arc<dyn EventHandler> = Arc::new(WorkflowHandler);
    registry.register(&handler);
}

#[async_trait]
impl EventHandler for WorkflowHandler {
    fn kinds(&self) -> &[&'static str] {
        &[
            "run.started",
            "node.ready",
            "node.completed",
            "node.failed",
            "user.command",
            "node.cancel_requested",
            "node.awaiting_continue",
            "node.notify_audit",
            "run.escalated",
            "run.budget_paused",
        ]
    }

    async fn handle(
        &self,
        ev: &EventRecord,
        ctx: &DaemonCtx,
    ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>> {
        let now = now_unix();
        let result = match ev.kind.as_str() {
            "node.awaiting_continue"
            | "node.notify_audit"
            | "run.escalated"
            | "run.budget_paused" => return Ok(HandlerOutcome::Done),
            "node.ready" => ctx.db.dispatch_workflow_ready(ev.claim(), now).await,
            "node.completed" if ctx.db.command_workspace.is_some() => {
                // Copying a declared snapshot can include Git and large files.
                let db = ctx.db.clone();
                let claim = ev.claim();
                tokio::task::spawn_blocking(move || db.apply_claimed_workflow_event(claim, now))
                    .await?
                    .map(|_| HandlerOutcome::Done)
            }
            _ => ctx
                .db
                .apply_claimed_workflow_event(ev.claim(), now)
                .map(|_| HandlerOutcome::Done),
        };
        match result {
            Ok(outcome) => Ok(outcome),
            Err(WorkflowRunError::Store(_)) => Err("workflow store unavailable".into()),
            Err(error) => Ok(HandlerOutcome::Fail(error.to_string())),
        }
    }
}
