//! Pure transitions for a workflow run pinned to one definition version.

use super::def::{NodeKind, WorkflowGraph};
use crate::store::runs::{NodeRunStatus, RunStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct NodeAttempt {
    pub node_key: String,
    pub branch_id: String,
    pub attempt: i64,
}

#[derive(Debug)]
pub(crate) enum AttemptEvent {
    Ready,
    Completed { port: String, output: Value },
    Failed { error: String },
}

pub(crate) enum AttemptTransition<'a> {
    Unchanged,
    Begin,
    Complete { port: &'a str, output: &'a Value },
    Fail { error: &'a str },
}

/// Start only the single start node of the pinned graph, on its main branch.
pub(crate) fn start_attempt(graph: &WorkflowGraph) -> Option<NodeAttempt> {
    let mut starts = graph
        .nodes
        .iter()
        .filter(|node| node.config.kind() == NodeKind::Start);
    let start = starts.next()?;
    if starts.next().is_some() {
        return None;
    }
    Some(NodeAttempt {
        node_key: start.node_key.clone(),
        branch_id: "main".into(),
        attempt: 1,
    })
}

pub(crate) fn run_start_needed(run: RunStatus) -> bool {
    run == RunStatus::Pending
}

/// Only ready attempts begin and only running attempts settle. Terminal
/// attempts acknowledge duplicate events without changing their result.
pub(crate) fn reduce_attempt(
    run: RunStatus,
    attempt: NodeRunStatus,
    event: &AttemptEvent,
) -> Option<AttemptTransition<'_>> {
    use AttemptEvent::{Completed, Failed, Ready};

    match (attempt, event) {
        (
            NodeRunStatus::Succeeded
            | NodeRunStatus::Failed
            | NodeRunStatus::Skipped
            | NodeRunStatus::Cancelled,
            _,
        )
        | (NodeRunStatus::Running, Ready) => Some(AttemptTransition::Unchanged),
        (NodeRunStatus::Ready, Ready) if run == RunStatus::Running => {
            Some(AttemptTransition::Begin)
        }
        (NodeRunStatus::Running, Completed { port, output }) => {
            Some(AttemptTransition::Complete { port, output })
        }
        (NodeRunStatus::Running, Failed { error }) => Some(AttemptTransition::Fail { error }),
        _ => None,
    }
}
