//! Validate an in-memory workflow definition before publishing a version.

mod tarjan;
mod templates;

use super::def::{JoinPolicy, NodeConfig, NodeKind, WorkflowEdge, WorkflowGraph, WorkflowNode};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// Resolve role names against the catalog available to the caller.
pub trait RoleCatalog {
    fn contains_role(&self, role: &str) -> bool;
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ValidationError {
    #[error("invalid workflow env_allow")]
    InvalidEnvAllow,
    #[error("duplicate workflow node {node_key:?}")]
    DuplicateNode { node_key: String },
    #[error("duplicate workflow edge {edge_id:?}")]
    DuplicateEdge { edge_id: String },
    #[error("workflow must have exactly one start node, found {nodes:?}")]
    StartCount { nodes: Vec<String> },
    #[error("workflow must have at least one end node")]
    NoEnd,
    #[error("edge {edge_id:?} has unknown {endpoint} node {node_key:?}")]
    UnknownEndpoint {
        edge_id: String,
        endpoint: &'static str,
        node_key: String,
    },
    #[error("edge {edge_id:?} leaves terminal node {node_key:?}")]
    TerminalEdge { edge_id: String, node_key: String },
    #[error("edge {edge_id:?} uses invalid port {port:?} on node {node_key:?}")]
    InvalidPort {
        edge_id: String,
        node_key: String,
        port: String,
    },
    #[error("edge {edge_id:?} duplicates route for port {port:?} on node {node_key:?}")]
    DuplicatePort {
        edge_id: String,
        node_key: String,
        port: String,
    },
    #[error("node {node_key:?} has empty, reserved or repeated declared port {port:?}")]
    InvalidDeclaredPort { node_key: String, port: String },
    #[error("node {node_key:?} is missing an edge for port {port:?}")]
    MissingPort { node_key: String, port: String },
    #[error("edge {edge_id:?} is an unused fallback on node {node_key:?}; every port is routed explicitly")]
    ShadowedFallback { edge_id: String, node_key: String },
    #[error("split node {node_key:?} has no outgoing branches")]
    EmptySplit { node_key: String },
    #[error("join node {node_key:?} requires {required} incoming branches, found {found}")]
    JoinArity {
        node_key: String,
        required: usize,
        found: usize,
    },
    #[error("edge {edge_id:?} needs both positive max_traversals and an on_exhausted target")]
    InvalidGuard { edge_id: String },
    #[error(
        "edge {edge_id:?} participates in an unguarded cycle (exhaustion route: {exhaustion})"
    )]
    UnguardedCycle { edge_id: String, exhaustion: bool },
    #[error("node {node_key:?} is unreachable from start")]
    Unreachable { node_key: String },
    #[error("node {node_key:?} uses unavailable role {role:?}")]
    MissingRole { node_key: String, role: String },
    #[error("node {node_key:?} has a malformed {field} template")]
    MalformedTemplate {
        node_key: String,
        field: &'static str,
    },
    #[error(
        "node {node_key:?} {field} template references node {ref_node:?}, which is not upstream"
    )]
    TemplateUpstream {
        node_key: String,
        field: &'static str,
        ref_node: String,
    },
}

pub(crate) fn command_env(settings: &serde_json::Value) -> Result<Vec<String>, ValidationError> {
    let Some(entries) = settings.get("env_allow") else {
        return Ok(Vec::new());
    };
    entries
        .as_array()
        .ok_or(ValidationError::InvalidEnvAllow)?
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .filter(|name| super::command::valid_allow(name))
                .map(str::to_owned)
                .ok_or(ValidationError::InvalidEnvAllow)
        })
        .collect()
}

/// Validate topology, traversal bounds, template namespaces and role names.
pub fn validate(graph: &WorkflowGraph, roles: &dyn RoleCatalog) -> Result<(), ValidationError> {
    let topology = Topology::build(graph)?;
    let all_edges = topology.adjacency(|_| true);
    let reachable = walk(topology.start, &all_edges);

    for (index, node) in topology.nodes.iter().enumerate() {
        if !reachable[index] {
            return Err(ValidationError::Unreachable {
                node_key: node.node_key.clone(),
            });
        }
    }

    let residual = topology.adjacency(|arc| arc.kind != RouteKind::Guarded);
    let components = tarjan::components(&residual);
    if let Some(arc) = topology
        .transitions
        .iter()
        .find(|arc| arc.kind != RouteKind::Guarded && components[arc.from] == components[arc.to])
    {
        return Err(ValidationError::UnguardedCycle {
            edge_id: arc.edge.edge_id.clone(),
            exhaustion: arc.kind == RouteKind::Exhaustion,
        });
    }

    let first_pass = topology.predecessors(&tarjan::components(&all_edges));
    for (index, node) in topology.nodes.iter().enumerate() {
        if let NodeConfig::Agent(config) = &node.config {
            if !roles.contains_role(&config.role) {
                return Err(ValidationError::MissingRole {
                    node_key: node.node_key.clone(),
                    role: config.role.clone(),
                });
            }
        }
        let mut upstream = None;
        templates::validate(node, |reference| {
            topology.positions.get(reference).is_some_and(|&source| {
                source != index && upstream.get_or_insert_with(|| walk(index, &first_pass))[source]
            })
        })?;
    }
    Ok(())
}

pub(super) const DEFAULT_PORT: &str = "default";

#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteKind {
    Ordinary,
    Guarded,
    Exhaustion,
}

struct Transition<'a> {
    edge: &'a WorkflowEdge,
    from: usize,
    to: usize,
    kind: RouteKind,
}

struct Topology<'a> {
    start: usize,
    nodes: Vec<&'a WorkflowNode>,
    positions: BTreeMap<&'a str, usize>,
    transitions: Vec<Transition<'a>>,
}

impl<'a> Topology<'a> {
    fn build(graph: &'a WorkflowGraph) -> Result<Self, ValidationError> {
        let nodes = sorted_nodes(graph)?;
        let start = start_index(&nodes)?;
        if !nodes.iter().any(|node| node.config.kind() == NodeKind::End) {
            return Err(ValidationError::NoEnd);
        }
        let positions = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.node_key.as_str(), index))
            .collect();
        let mut topology = Self {
            start,
            nodes,
            positions,
            transitions: Vec::new(),
        };
        topology.collect_edges(graph)?;
        Ok(topology)
    }

    fn collect_edges(&mut self, graph: &'a WorkflowGraph) -> Result<(), ValidationError> {
        let expected_ports = self
            .nodes
            .iter()
            .map(|node| ports(node))
            .collect::<Result<Vec<_>, _>>()?;
        let mut seen_ports = vec![BTreeMap::new(); self.nodes.len()];
        let mut inbound = vec![0; self.nodes.len()];
        let mut join_sources = BTreeSet::new();

        for edge in sorted_edges(graph)? {
            let from = self.endpoint(edge, "from_node", &edge.from_node)?;
            let to = self.endpoint(edge, "to_node", &edge.to_node)?;
            check_route(
                self.nodes[from],
                edge,
                &expected_ports[from],
                &mut seen_ports[from],
            )?;

            let exhausted = match (edge.traversal_limit(), edge.on_exhausted.as_deref()) {
                (None, None) => None,
                (Some(limit), Some(target)) if limit > 0 => {
                    Some(self.endpoint(edge, "on_exhausted", target)?)
                }
                _ => {
                    return Err(ValidationError::InvalidGuard {
                        edge_id: edge.edge_id.clone(),
                    });
                }
            };

            if self.nodes[to].config.kind() == NodeKind::Join
                && (self.nodes[from].config.kind() == NodeKind::Split
                    || join_sources.insert((from, to)))
            {
                inbound[to] += 1;
            }
            self.transitions.push(Transition {
                edge,
                from,
                to,
                kind: if exhausted.is_some() {
                    RouteKind::Guarded
                } else {
                    RouteKind::Ordinary
                },
            });
            if let Some(to) = exhausted {
                self.transitions.push(Transition {
                    edge,
                    from,
                    to,
                    kind: RouteKind::Exhaustion,
                });
            }
        }

        for (index, node) in self.nodes.iter().enumerate() {
            check_node(
                node,
                &expected_ports[index],
                &seen_ports[index],
                inbound[index],
            )?;
        }
        Ok(())
    }

    fn endpoint(
        &self,
        edge: &WorkflowEdge,
        endpoint: &'static str,
        node_key: &str,
    ) -> Result<usize, ValidationError> {
        self.positions
            .get(node_key)
            .copied()
            .ok_or_else(|| ValidationError::UnknownEndpoint {
                edge_id: edge.edge_id.clone(),
                endpoint,
                node_key: node_key.to_owned(),
            })
    }

    fn adjacency(&self, keep: impl Fn(&Transition<'_>) -> bool) -> Vec<Vec<usize>> {
        let mut edges = vec![Vec::new(); self.nodes.len()];
        for arc in self.transitions.iter().filter(|arc| keep(arc)) {
            edges[arc.from].push(arc.to);
        }
        edges
    }

    fn predecessors(&self, components: &[usize]) -> Vec<Vec<usize>> {
        let mut predecessors = vec![Vec::new(); self.nodes.len()];
        for arc in &self.transitions {
            match arc.kind {
                RouteKind::Ordinary | RouteKind::Exhaustion => {
                    predecessors[arc.to].push(arc.from);
                }
                RouteKind::Guarded if components[arc.from] != components[arc.to] => {
                    predecessors[arc.to].push(arc.from);
                }
                _ => {}
            }
        }
        predecessors
    }
}

fn sorted_nodes(graph: &WorkflowGraph) -> Result<Vec<&WorkflowNode>, ValidationError> {
    let mut nodes: Vec<_> = graph.nodes.iter().collect();
    nodes.sort_unstable_by(|left, right| left.node_key.cmp(&right.node_key));
    if let Some(pair) = nodes
        .windows(2)
        .find(|pair| pair[0].node_key == pair[1].node_key)
    {
        return Err(ValidationError::DuplicateNode {
            node_key: pair[0].node_key.clone(),
        });
    }
    Ok(nodes)
}

fn sorted_edges(graph: &WorkflowGraph) -> Result<Vec<&WorkflowEdge>, ValidationError> {
    let mut edges: Vec<_> = graph.edges.iter().collect();
    edges.sort_unstable_by(|left, right| left.edge_id.cmp(&right.edge_id));
    if let Some(pair) = edges
        .windows(2)
        .find(|pair| pair[0].edge_id == pair[1].edge_id)
    {
        return Err(ValidationError::DuplicateEdge {
            edge_id: pair[0].edge_id.clone(),
        });
    }
    Ok(edges)
}

fn start_index(nodes: &[&WorkflowNode]) -> Result<usize, ValidationError> {
    let mut starts = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.config.kind() == NodeKind::Start);
    if let (Some((start, _)), None) = (starts.next(), starts.next()) {
        return Ok(start);
    }
    Err(ValidationError::StartCount {
        nodes: nodes
            .iter()
            .filter(|node| node.config.kind() == NodeKind::Start)
            .map(|node| node.node_key.clone())
            .collect(),
    })
}

pub(super) fn ports(node: &WorkflowNode) -> Result<BTreeSet<&str>, ValidationError> {
    let built_ins: &[&str] = match node.config.kind() {
        NodeKind::Start | NodeKind::Notify => &["ok"],
        NodeKind::Agent | NodeKind::Command | NodeKind::Join => &["ok", "fail"],
        NodeKind::Gate => &["approved", "rejected"],
        NodeKind::Condition => &["true", "false"],
        NodeKind::Foreach => &["item", "done"],
        NodeKind::Split | NodeKind::End => &[],
    };
    let mut ports: BTreeSet<_> = built_ins.iter().copied().collect();
    if let NodeConfig::Agent(config) = &node.config {
        let mut declared = BTreeSet::new();
        for port in &config.ports {
            if port.trim().is_empty() || port == DEFAULT_PORT || !declared.insert(port.as_str()) {
                return Err(ValidationError::InvalidDeclaredPort {
                    node_key: node.node_key.clone(),
                    port: port.clone(),
                });
            }
        }
        ports.extend(declared);
    }
    Ok(ports)
}

fn check_route<'a>(
    node: &WorkflowNode,
    edge: &'a WorkflowEdge,
    expected: &BTreeSet<&str>,
    seen: &mut BTreeMap<&'a str, &'a WorkflowEdge>,
) -> Result<(), ValidationError> {
    let kind = node.config.kind();
    let port = edge.from_port.as_str();
    if kind == NodeKind::End {
        return Err(ValidationError::TerminalEdge {
            edge_id: edge.edge_id.clone(),
            node_key: node.node_key.clone(),
        });
    }

    let split = kind == NodeKind::Split;
    let valid = if split {
        !port.trim().is_empty() && port != DEFAULT_PORT
    } else {
        expected.contains(port) || port == DEFAULT_PORT
    };
    if !valid {
        return Err(ValidationError::InvalidPort {
            edge_id: edge.edge_id.clone(),
            node_key: node.node_key.clone(),
            port: edge.from_port.clone(),
        });
    }

    if seen.insert(port, edge).is_some() && !split {
        return Err(ValidationError::DuplicatePort {
            edge_id: edge.edge_id.clone(),
            node_key: node.node_key.clone(),
            port: edge.from_port.clone(),
        });
    }
    Ok(())
}

fn check_node(
    node: &WorkflowNode,
    expected: &BTreeSet<&str>,
    seen: &BTreeMap<&str, &WorkflowEdge>,
    inbound: usize,
) -> Result<(), ValidationError> {
    match &node.config {
        NodeConfig::Split(_) if seen.is_empty() => {
            return Err(ValidationError::EmptySplit {
                node_key: node.node_key.clone(),
            });
        }
        NodeConfig::Join(config) => {
            let required = match config.wait_for {
                JoinPolicy::N { count } => (count.get() as usize).max(2),
                JoinPolicy::All {} | JoinPolicy::Any {} => 2,
            };
            if inbound < required {
                return Err(ValidationError::JoinArity {
                    node_key: node.node_key.clone(),
                    required,
                    found: inbound,
                });
            }
        }
        _ => {}
    }

    let missing = expected
        .iter()
        .copied()
        .find(|port| !seen.contains_key(port));
    match (seen.get(DEFAULT_PORT), missing) {
        (Some(fallback), None) => {
            return Err(ValidationError::ShadowedFallback {
                edge_id: fallback.edge_id.clone(),
                node_key: node.node_key.clone(),
            });
        }
        (None, Some(port)) => {
            return Err(ValidationError::MissingPort {
                node_key: node.node_key.clone(),
                port: port.to_owned(),
            });
        }
        _ => {}
    }
    Ok(())
}

fn walk(start: usize, edges: &[Vec<usize>]) -> Vec<bool> {
    let mut visited = vec![false; edges.len()];
    let mut pending = vec![start];
    visited[start] = true;
    while let Some(node) = pending.pop() {
        for &neighbor in &edges[node] {
            if !visited[neighbor] {
                visited[neighbor] = true;
                pending.push(neighbor);
            }
        }
    }
    visited
}
