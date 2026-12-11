use crate::store::{Db, SqliteConversationStore};
use infinity_agent_core::message::{
    InputMessage, InputMessageContent, SyntheticKind, TaggedSyntheticKind,
};
use infinity_agent_core::traits::ConversationStore as _;
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};

use super::EmberSystem;

/// One shared stop path (supervisor budget stops, the `stop_child` model
/// tool, and the REPL `/stop` command all funnel through here).
///
/// Order is deliberate: verify parenthood from the store, best-effort
/// interrupt the child so any in-flight completion flushes, then flip
/// `closed` 0->1 via `close_thread_if_open` — whoever wins that flip owns
/// the synthesized parent report, so a genuine child `close_thread`
/// report can never be duplicated by a stop. Returns `Ok(false)` when
/// the child was already closed (no report synthesized), `Ok(true)`
/// when this call stopped it. In-flight tool side effects are NOT
/// killed (upstream tools receive no cancellation token).
pub async fn stop_child_on_system(
    system: &EmberSystem,
    db: &Db,
    parent_id: &str,
    target_id: &str,
    reason: &str,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    match db.thread_parent(target_id)? {
        Some(actual) if actual == parent_id => {}
        Some(actual) => {
            return Err(format!(
                "stop_child: thread {target_id} has parent {actual}, not {parent_id}"
            )
            .into())
        }
        None => return Err(format!("stop_child: thread {target_id} has no parent").into()),
    }
    let target_tid = ThreadId::from(target_id.to_string());
    // Interrupt first (best effort): plain user text cancels the child's
    // in-flight completion and flushes partial output upstream.
    if let Ok(Some(handle)) = system.thread_handle(&target_tid).await {
        let _ = handle
            .send_user_text("interrupt: stop requested by parent".to_string())
            .await;
    }
    let flipped = db.close_thread_if_open(target_id)?;
    if !flipped {
        return Ok(false);
    }
    let _ = db.record_stop(target_id, reason);
    let text = format!(
        "Child thread with ID {target_id} was stopped by Ember ({reason}). \
         Partial work may exist; in-flight tool side effects were not killed."
    );
    deliver_thread_report(
        system,
        db,
        parent_id,
        target_id,
        &text,
        &format!("stop-{target_id}"),
    )
    .await?;
    Ok(true)
}

/// Deliver a synthesized child report to the parent the way upstream
/// `close_thread` does for normal children (tagged ThreadReport
/// carrying the spawn call id), via `handle.send` with a stable dedup
/// id so a retry after a crash deduplicates in the parent's history
/// instead of duplicating. Falls back to an untagged tool result when
/// the spawn call id is unavailable.
async fn deliver_thread_report(
    system: &EmberSystem,
    db: &Db,
    parent_id: &str,
    target_id: &str,
    text: &str,
    dedup_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let target_tid = ThreadId::from(target_id.to_string());
    let spawn_tool_call_id = SqliteConversationStore::new(db.clone())
        .get_thread_parent_info(&target_tid)
        .await
        .ok()
        .flatten()
        .map(|(_, call_id)| call_id);
    let synthetic = spawn_tool_call_id.map(|tool_call_id| {
        SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
            tool_call_id,
            child_thread_id: target_tid.clone(),
        })
    });
    let msg = InputMessage {
        content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
            id: String::new(),
            call_id: None,
            content: vec![ToolResultContent::Text(Text {
                text: text.to_string(),
            })],
        })),
        group_id: ThreadId::from(parent_id.to_string()),
        metadata: None,
        synthetic,
        display_as: None,
        subscription: false,
    };
    let parent_tid = ThreadId::from(parent_id.to_string());
    if let Ok(Some(parent_handle)) = system.thread_handle(&parent_tid).await {
        parent_handle.send(msg, dedup_id).await?;
    }
    Ok(())
}

/// Startup reconciliation for children left open by a previous process
/// (P1 T6). A restart reattaches only the root; open children keep
/// their persisted rows/scopes but their in-memory queued inputs are
/// gone, so nothing would ever drive them to close or report. For each
/// open child of the root (spawn order, so a parent receives its
/// child's report before the parent itself is reconciled) run the
/// shared hard-stop path with a restart reason — flip-once close plus
/// the synthesized parent report, exactly like a budget stop. Then, for
/// each already-closed child whose report never reached its parent's
/// history (crash between the upstream close flip and the parent
/// processing the in-memory report), synthesize an honest lost-report
/// with a stable dedup id. Repeated restarts stay exactly-once:
/// open children are closed by the flip, closed children are skipped
/// because the delivered report is now in the parent's history.
///
/// The second pass iterates the closed set snapshotted *before* the
/// first pass stopped anything (P1 review @7d7434b): report delivery
/// is enqueue-only, so a child stopped in pass 1 is `closed=1` but
/// its report is not yet in the parent's persisted history when pass
/// 2 re-checks — re-querying would deterministically synthesize a
/// second, bogus lost-report for it. Children stopped in pass 1 are
/// therefore excluded from pass 2 in the same startup (if pass 1's
/// delivery failed, pass 2 of the *next* startup picks them up).
pub async fn reconcile_children_on_startup(
    system: &EmberSystem,
    db: &Db,
    root_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Snapshot already-closed children BEFORE pass 1 flips open ones.
    let closed_before = db.closed_children_of_root(root_id)?;
    let open = db.open_children_of_root(root_id)?;
    for child_id in &open {
        let parent_id = db
            .thread_parent(child_id)?
            .unwrap_or_else(|| root_id.to_string());
        let reason = "restart: child thread was still open when the session restarted; \
                      stopped instead of resuming orphaned work";
        if let Err(e) = stop_child_on_system(system, db, &parent_id, child_id, reason).await {
            eprintln!("[restart] failed to reconcile open child {child_id}: {e}");
        } else {
            eprintln!("[restart] reconciled open child {child_id} (stopped, parent notified)");
        }
    }
    for (child_id, parent_id) in &closed_before {
        if db.parent_report_delivered(parent_id, child_id)? {
            continue;
        }
        let text = format!(
            "Child thread with ID {child_id} has shut down. Report from child thread: \
             (report lost when the previous session ended before it was delivered; \
             the child's result is unavailable)"
        );
        if let Err(e) = deliver_thread_report(
            system,
            db,
            parent_id,
            child_id,
            &text,
            &format!("restart-report-{child_id}"),
        )
        .await
        {
            eprintln!("[restart] failed to redeliver report for child {child_id}: {e}");
        } else {
            eprintln!("[restart] redelivered lost report for child {child_id}");
        }
    }
    Ok(())
}
