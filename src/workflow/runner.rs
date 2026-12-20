//! Pure transitions for a workflow run pinned to one definition version.

pub(crate) mod branches;

use super::def::{EndOutcome, NodeConfig, NodeKind, WorkflowEdge, WorkflowGraph};
use super::validate::{ports, DEFAULT_PORT};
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
        | (NodeRunStatus::Running | NodeRunStatus::AwaitingContinue, Ready) => {
            Some(AttemptTransition::Unchanged)
        }
        (NodeRunStatus::Ready, Ready)
            if matches!(run, RunStatus::Running | RunStatus::WaitingInput) =>
        {
            Some(AttemptTransition::Begin)
        }
        (NodeRunStatus::Running, Completed { port, output }) => {
            Some(AttemptTransition::Complete { port, output })
        }
        (NodeRunStatus::Running, Failed { error }) => Some(AttemptTransition::Fail { error }),
        _ => None,
    }
}

pub(crate) enum SettlementRoute<'a> {
    Finish(EndOutcome),
    Follow(&'a WorkflowEdge),
}

#[derive(Debug)]
pub(crate) enum RouteError {
    InvalidGraph,
    MissingItems,
    InvalidOutputPort,
}

/// Operational failures carry no completion port but may follow a declared
/// `fail` route. Only a declared completion port may use the default edge.
pub(crate) fn settlement_route<'a>(
    graph: &'a WorkflowGraph,
    node_key: &str,
    completed_port: Option<&str>,
) -> Result<SettlementRoute<'a>, RouteError> {
    let node = graph
        .nodes
        .iter()
        .find(|node| node.node_key == node_key)
        .ok_or(RouteError::InvalidGraph)?;
    if let NodeConfig::End(config) = &node.config {
        return match completed_port {
            Some("") => Ok(SettlementRoute::Finish(config.outcome)),
            Some(_) => Err(RouteError::InvalidOutputPort),
            None => Ok(SettlementRoute::Finish(EndOutcome::Failed)),
        };
    }

    let port = completed_port.unwrap_or("fail");
    if !ports(node)
        .map_err(|_| RouteError::InvalidGraph)?
        .contains(port)
    {
        return match completed_port {
            Some(_) => Err(RouteError::InvalidOutputPort),
            None => Ok(SettlementRoute::Finish(EndOutcome::Failed)),
        };
    }

    let mut candidates = graph.edges.iter().filter(|edge| edge.from_node == node_key);
    let (mut exact, mut fallback) = (None, None);
    for edge in &mut candidates {
        let selection = match edge.from_port.as_str() {
            value if value == port => &mut exact,
            DEFAULT_PORT => &mut fallback,
            _ => continue,
        };
        if selection.replace(edge).is_some() {
            return Err(RouteError::InvalidGraph);
        }
    }
    exact
        .or(fallback)
        .map(SettlementRoute::Follow)
        .ok_or(RouteError::InvalidGraph)
}

pub(crate) struct EdgeRoute<'a> {
    pub target: &'a str,
    pub traversed: bool,
}

/// The cap admits exactly `limit` regular traversals. An exhausted edge
/// redirects to its alternate target without consuming another traversal.
pub(crate) fn edge_route(edge: &WorkflowEdge, count: i64) -> Result<EdgeRoute<'_>, RouteError> {
    match (edge.max_traversals, edge.on_exhausted.as_deref()) {
        (Some(limit), Some(target)) if limit > 0 && count >= limit => Ok(EdgeRoute {
            target,
            traversed: false,
        }),
        (Some(1..), Some(_)) | (None, None) => Ok(EdgeRoute {
            target: &edge.to_node,
            traversed: true,
        }),
        _ => Err(RouteError::InvalidGraph),
    }
}
