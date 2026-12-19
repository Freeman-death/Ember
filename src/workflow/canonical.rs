//! Stable workflow definition bytes for interchange and version checksums.

use super::def::{
    NodeConfig, WorkflowDefinition, WorkflowEdge, WorkflowGraph, WorkflowNode, WorkflowVersion,
};
use super::manifest::sha256_hex;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CanonicalError {
    #[error("workflow {def_id:?} cannot encode a version belonging to {version_def_id:?}")]
    DefinitionMismatch {
        def_id: String,
        version_def_id: String,
    },
    #[error("duplicate workflow node {node_key:?}")]
    DuplicateNode { node_key: String },
    #[error("duplicate workflow edge {edge_id:?}")]
    DuplicateEdge { edge_id: String },
    #[error("workflow node {node_key:?} has a non-finite {axis} coordinate")]
    NonFinitePosition {
        node_key: String,
        axis: &'static str,
    },
    #[error("could not encode canonical workflow JSON")]
    Encoding(#[from] serde_json::Error),
}

#[derive(Serialize)]
struct CanonicalGraph<'a> {
    def_id: &'a str,
    name: &'a str,
    description: &'a str,
    version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_schema: Option<&'a Value>,
    settings: &'a Value,
    nodes: Vec<CanonicalNode<'a>>,
    edges: Vec<&'a WorkflowEdge>,
}

#[derive(Serialize)]
struct CanonicalNode<'a> {
    node_key: &'a str,
    label: &'a str,
    #[serde(flatten)]
    config: &'a NodeConfig,
    break_before: bool,
    pos_x: Option<f64>,
    pos_y: Option<f64>,
}

impl<'a> TryFrom<&'a WorkflowNode> for CanonicalNode<'a> {
    type Error = CanonicalError;

    fn try_from(node: &'a WorkflowNode) -> Result<Self, Self::Error> {
        validate_position(node)?;
        Ok(Self {
            node_key: &node.node_key,
            label: &node.label,
            config: &node.config,
            break_before: node.break_before,
            pos_x: canonical_position(node.pos_x),
            pos_y: canonical_position(node.pos_y),
        })
    }
}

pub(crate) fn validate_position(node: &WorkflowNode) -> Result<(), CanonicalError> {
    for (axis, coordinate) in [("pos_x", node.pos_x), ("pos_y", node.pos_y)] {
        if coordinate.is_some_and(|coordinate| !coordinate.is_finite()) {
            return Err(CanonicalError::NonFinitePosition {
                node_key: node.node_key.clone(),
                axis,
            });
        }
    }
    Ok(())
}

// SQLite REAL preserves the position's value and can drop the sign of zero.
fn canonical_position(coordinate: Option<f64>) -> Option<f64> {
    coordinate.map(|value| if value == 0.0 { 0.0 } else { value })
}

/// Encode the definition and its version as compact JSON with a trailing LF.
/// Object keys and graph records are sorted. Other arrays retain their order.
pub fn canonical_json(
    definition: &WorkflowDefinition,
    version: &WorkflowVersion,
    graph: &WorkflowGraph,
) -> Result<Vec<u8>, CanonicalError> {
    if definition.def_id != version.def_id {
        return Err(CanonicalError::DefinitionMismatch {
            def_id: definition.def_id.clone(),
            version_def_id: version.def_id.clone(),
        });
    }

    let mut nodes = graph
        .nodes
        .iter()
        .map(CanonicalNode::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    nodes.sort_unstable_by(|a, b| a.node_key.cmp(b.node_key));
    if let Some(pair) = nodes
        .windows(2)
        .find(|pair| pair[0].node_key == pair[1].node_key)
    {
        return Err(CanonicalError::DuplicateNode {
            node_key: pair[0].node_key.to_owned(),
        });
    }

    let mut edges: Vec<_> = graph.edges.iter().collect();
    edges.sort_unstable_by(|a, b| a.edge_id.cmp(&b.edge_id));
    if let Some(pair) = edges
        .windows(2)
        .find(|pair| pair[0].edge_id == pair[1].edge_id)
    {
        return Err(CanonicalError::DuplicateEdge {
            edge_id: pair[0].edge_id.clone(),
        });
    }

    let mut value = serde_json::to_value(CanonicalGraph {
        def_id: &definition.def_id,
        name: &definition.name,
        description: &definition.description,
        version: version.version,
        input_schema: version.input_schema.as_ref(),
        settings: &version.settings,
        nodes,
        edges,
    })?;
    value.sort_all_objects();
    let mut bytes = serde_json::to_vec(&value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Compute the lowercase hexadecimal SHA-256 of the full canonical JSON.
pub fn canonical_checksum(
    definition: &WorkflowDefinition,
    version: &WorkflowVersion,
    graph: &WorkflowGraph,
) -> Result<String, CanonicalError> {
    let bytes = canonical_json(definition, version, graph)?;
    Ok(sha256_hex(&bytes))
}
