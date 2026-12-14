//! Versioned workflow definition documents for JSON and YAML interchange.

mod yaml;

use super::canonical::{canonical_json, CanonicalError};
use super::def::{
    json, DefinitionError, NodeConfig, WorkflowDraft, WorkflowEdge, WorkflowGraph, WorkflowNode,
};
use crate::store::workflow_defs::WorkflowDefinitionSnapshot;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{value::RawValue, Map, Value};
use thiserror::Error;

pub const MAX_DOCUMENT_BYTES: usize = 48 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowFormat {
    Json,
    Yaml,
}

/// Definition content without database-assigned lifecycle metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowDocument {
    pub def_id: String,
    pub name: String,
    pub description: String,
    pub version: i64,
    pub draft: WorkflowDraft,
}

#[derive(Debug, Error)]
pub enum InterchangeError {
    #[error("workflow document exceeds the {MAX_DOCUMENT_BYTES}-byte limit")]
    TooLarge,
    #[error("workflow document must be UTF-8")]
    Utf8,
    #[error("invalid workflow JSON at line {line}, column {column}")]
    Json { line: usize, column: usize },
    #[error("invalid or unsupported workflow YAML at line {line}, column {column}")]
    Yaml { line: u64, column: u64 },
    #[error("workflow document has missing or invalid definition fields")]
    Fields,
    #[error("workflow document version must be positive")]
    InvalidVersion,
    #[error("could not encode workflow YAML")]
    YamlEncoding,
    #[error(transparent)]
    Definition(#[from] DefinitionError),
    #[error(transparent)]
    Canonical(#[from] CanonicalError),
}

pub fn decode_document(
    bytes: &[u8],
    format: WorkflowFormat,
) -> Result<WorkflowDocument, InterchangeError> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(InterchangeError::TooLarge);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| InterchangeError::Utf8)?;
    let value = match format {
        WorkflowFormat::Json => json::parse(text).map_err(|error| InterchangeError::Json {
            line: error.line(),
            column: error.column(),
        })?,
        WorkflowFormat::Yaml => yaml::decode(text)?,
    };
    require_object_records(&value)?;
    let document =
        serde_json::from_value::<DocumentFields>(value).map_err(|_| InterchangeError::Fields)?;
    document.try_into()
}

fn require_object_records(value: &Value) -> Result<(), InterchangeError> {
    let fields = value.as_object().ok_or(InterchangeError::Fields)?;
    for field in ["nodes", "edges"] {
        let entries = fields
            .get(field)
            .and_then(Value::as_array)
            .ok_or(InterchangeError::Fields)?;
        if !entries.iter().all(Value::is_object) {
            return Err(InterchangeError::Fields);
        }
    }
    Ok(())
}

pub fn encode_document(
    snapshot: &WorkflowDefinitionSnapshot,
    format: WorkflowFormat,
) -> Result<Vec<u8>, InterchangeError> {
    let canonical = canonical_json(&snapshot.definition, &snapshot.version, &snapshot.graph)?;
    let bytes = match format {
        WorkflowFormat::Json => canonical,
        WorkflowFormat::Yaml => {
            let text = std::str::from_utf8(&canonical).map_err(|_| InterchangeError::Utf8)?;
            let value = json::parse(text).map_err(|_| InterchangeError::YamlEncoding)?;
            yaml::encode(&value)?
        }
    };
    // Apply the import byte limit and the format's actual parser budget to
    // the emitted document. This also catches expansion during YAML encoding.
    decode_document(&bytes, format)?;
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentFields {
    def_id: String,
    name: String,
    #[serde(default)]
    description: String,
    version: i64,
    #[serde(default, deserialize_with = "present")]
    input_schema: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present")]
    settings: Option<Box<RawValue>>,
    nodes: Vec<NodeFields>,
    edges: Vec<WorkflowEdge>,
}

impl TryFrom<DocumentFields> for WorkflowDocument {
    type Error = InterchangeError;

    fn try_from(fields: DocumentFields) -> Result<Self, Self::Error> {
        if fields.version <= 0 {
            return Err(InterchangeError::InvalidVersion);
        }
        let input_schema = parse_literal(fields.input_schema.as_deref())?;
        let settings =
            parse_literal(fields.settings.as_deref())?.unwrap_or_else(|| Value::Object(Map::new()));
        let nodes = fields
            .nodes
            .into_iter()
            .map(WorkflowNode::try_from)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            def_id: fields.def_id,
            name: fields.name,
            description: fields.description,
            version: fields.version,
            draft: WorkflowDraft {
                input_schema,
                settings,
                graph: WorkflowGraph {
                    nodes,
                    edges: fields.edges,
                },
            },
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeFields {
    node_key: String,
    kind: String,
    #[serde(default)]
    label: String,
    #[serde(default, deserialize_with = "present")]
    config: Option<Box<RawValue>>,
    #[serde(default)]
    break_before: bool,
    pos_x: Option<f64>,
    pos_y: Option<f64>,
}

impl TryFrom<NodeFields> for WorkflowNode {
    type Error = DefinitionError;

    fn try_from(fields: NodeFields) -> Result<Self, Self::Error> {
        let config_json = fields.config.as_deref().map_or("{}", RawValue::get);
        let config = NodeConfig::parse(&fields.node_key, &fields.kind, config_json)?;
        Ok(Self {
            node_key: fields.node_key,
            config,
            label: fields.label,
            break_before: fields.break_before,
            pos_x: fields.pos_x,
            pos_y: fields.pos_y,
        })
    }
}

// The raw value keeps an explicit null distinguishable from an omitted member.
fn present<'de, D: Deserializer<'de>>(decoder: D) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::<RawValue>::deserialize(decoder).map(Some)
}

fn parse_literal(value: Option<&RawValue>) -> Result<Option<Value>, InterchangeError> {
    value
        .map(|raw| json::parse(raw.get()).map_err(|_| InterchangeError::Fields))
        .transpose()
}
