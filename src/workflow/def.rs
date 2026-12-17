//! Typed v1 graph definitions at the boundary of the SQLite records.
//!
//! Conversion checks the shape of a node's configuration. Graph topology
//! and references across nodes are checked separately at publication.

pub(super) mod json;

use crate::store::{
    WorkflowDefRecord, WorkflowDefVersionRecord, WorkflowEdgeRecord, WorkflowNodeRecord,
};
use serde::de::{value::MapAccessDeserializer, value::StrDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DefinitionError {
    #[error("node {node_key:?} has unknown kind {kind:?}")]
    UnknownKind { node_key: String, kind: String },
    #[error("node {node_key:?} has invalid {kind} config: {reason}")]
    InvalidConfig {
        node_key: String,
        kind: &'static str,
        reason: &'static str,
    },
    #[error("workflow {def_id:?} version {version} has invalid status")]
    InvalidStatus { def_id: String, version: i64 },
    #[error("workflow {def_id:?} version {version} has invalid {field} JSON")]
    InvalidVersionJson {
        def_id: String,
        version: i64,
        field: &'static str,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    pub def_id: String,
    pub name: String,
    pub description: String,
    pub created_at: i64,
}

impl From<WorkflowDefRecord> for WorkflowDefinition {
    fn from(record: WorkflowDefRecord) -> Self {
        Self {
            def_id: record.def_id,
            name: record.name,
            description: record.description,
            created_at: record.created_at,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionStatus {
    Draft,
    Published,
    Archived,
}

impl VersionStatus {
    pub(crate) fn parse(def_id: &str, version: i64, status: &str) -> Result<Self, DefinitionError> {
        match status {
            "draft" => Ok(Self::Draft),
            "published" => Ok(Self::Published),
            "archived" => Ok(Self::Archived),
            _ => Err(DefinitionError::InvalidStatus {
                def_id: def_id.to_owned(),
                version,
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowVersion {
    pub def_id: String,
    pub version: i64,
    pub status: VersionStatus,
    pub input_schema: Option<Value>,
    pub settings: Value,
    pub created_at: i64,
    pub published_at: Option<i64>,
    pub checksum: Option<String>,
}

impl TryFrom<WorkflowDefVersionRecord> for WorkflowVersion {
    type Error = DefinitionError;

    fn try_from(record: WorkflowDefVersionRecord) -> Result<Self, Self::Error> {
        let status = VersionStatus::parse(&record.def_id, record.version, &record.status)?;
        let parse = |field, json| {
            json::parse(json).map_err(|_| DefinitionError::InvalidVersionJson {
                def_id: record.def_id.clone(),
                version: record.version,
                field,
            })
        };
        let input_schema = record
            .input_schema_json
            .as_deref()
            .map(|json| parse("input_schema", json))
            .transpose()?;
        let settings = parse("settings", &record.settings_json)?;
        Ok(Self {
            def_id: record.def_id,
            version: record.version,
            status,
            input_schema,
            settings,
            created_at: record.created_at,
            published_at: record.published_at,
            checksum: record.checksum,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct WorkflowGraph {
    pub nodes: Vec<WorkflowNode>,
    pub edges: Vec<WorkflowEdge>,
}

/// Editable version content. The store assigns lifecycle metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowDraft {
    pub input_schema: Option<Value>,
    pub settings: Value,
    pub graph: WorkflowGraph,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowNode {
    pub node_key: String,
    pub label: String,
    pub config: NodeConfig,
    pub break_before: bool,
    pub pos_x: Option<f64>,
    pub pos_y: Option<f64>,
}

impl TryFrom<WorkflowNodeRecord> for WorkflowNode {
    type Error = DefinitionError;

    fn try_from(record: WorkflowNodeRecord) -> Result<Self, Self::Error> {
        let config = NodeConfig::parse(&record.node_key, &record.kind, &record.config_json)?;
        Ok(Self {
            node_key: record.node_key,
            label: record.label,
            config,
            break_before: record.break_before,
            pos_x: record.pos_x,
            pos_y: record.pos_y,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowEdge {
    pub edge_id: String,
    pub from_node: String,
    #[serde(default = "default_from_port")]
    pub from_port: String,
    pub to_node: String,
    pub max_traversals: Option<i64>,
    pub on_exhausted: Option<String>,
}

fn default_from_port() -> String {
    "ok".to_owned()
}

impl WorkflowEdge {
    /// Resolve shorthand before pinning the draft. Runtime routing always
    /// uses the persisted traversal guard, even after an environment change.
    pub(crate) fn traversal_limit(&self) -> Option<i64> {
        self.max_traversals.or_else(|| {
            if self.on_exhausted.is_none()
                || !matches!(self.from_port.as_str(), "fail" | "rejected")
            {
                return None;
            }
            let limit = crate::config::WorkflowConfig::from_env().max_rework_attempts;
            i64::try_from(limit).ok().filter(|n| *n > 0)
        })
    }
}

impl From<WorkflowEdgeRecord> for WorkflowEdge {
    fn from(record: WorkflowEdgeRecord) -> Self {
        Self {
            edge_id: record.edge_id,
            from_node: record.from_node,
            from_port: record.from_port,
            to_node: record.to_node,
            max_traversals: record.max_traversals,
            on_exhausted: record.on_exhausted,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Start,
    Agent,
    Command,
    Gate,
    Condition,
    Split,
    Foreach,
    Join,
    Notify,
    End,
}

impl NodeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Agent => "agent",
            Self::Command => "command",
            Self::Gate => "gate",
            Self::Condition => "condition",
            Self::Split => "split",
            Self::Foreach => "foreach",
            Self::Join => "join",
            Self::Notify => "notify",
            Self::End => "end",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "config", rename_all = "snake_case")]
pub enum NodeConfig {
    Start(EmptyConfig),
    Agent(AgentConfig),
    Command(CommandConfig),
    Gate(GateConfig),
    Condition(ConditionConfig),
    Split(EmptyConfig),
    Foreach(ForeachConfig),
    Join(JoinConfig),
    Notify(NotifyConfig),
    End(EndConfig),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateRequirement {
    TestPass,
    ReviewPass,
}

fn independent_default() -> bool {
    true
}
fn is_true(value: &bool) -> bool {
    *value
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotConfig {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<SnapshotKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    Dir,
    Git,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateAction {
    StagingDeploy,
    PrivatePreview,
    Send,
    Publish,
    Dns,
    Deploy,
}

impl GateAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StagingDeploy => "staging_deploy",
            Self::PrivatePreview => "private_preview",
            Self::Send => "send",
            Self::Publish => "publish",
            Self::Dns => "dns",
            Self::Deploy => "deploy",
        }
    }
}

impl GateConfig {
    pub(crate) fn approval_action(&self) -> &'static str {
        self.action.map_or("gate", GateAction::as_str)
    }
}

impl NodeConfig {
    pub fn snapshot(&self) -> Option<&SnapshotConfig> {
        match self {
            Self::Start(cfg) => cfg.snapshot.as_ref(),
            Self::Agent(cfg) => cfg.snapshot.as_ref(),
            Self::Command(cfg) => cfg.snapshot.as_ref(),
            Self::Gate(cfg) => cfg.snapshot.as_ref(),
            Self::Condition(cfg) => cfg.snapshot.as_ref(),
            Self::Split(cfg) => cfg.snapshot.as_ref(),
            Self::Foreach(cfg) => cfg.snapshot.as_ref(),
            Self::Join(cfg) => cfg.snapshot.as_ref(),
            Self::Notify(cfg) => cfg.snapshot.as_ref(),
            Self::End(cfg) => cfg.snapshot.as_ref(),
        }
    }

    pub const fn kind(&self) -> NodeKind {
        match self {
            Self::Start(_) => NodeKind::Start,
            Self::Agent(_) => NodeKind::Agent,
            Self::Command(_) => NodeKind::Command,
            Self::Gate(_) => NodeKind::Gate,
            Self::Condition(_) => NodeKind::Condition,
            Self::Split(_) => NodeKind::Split,
            Self::Foreach(_) => NodeKind::Foreach,
            Self::Join(_) => NodeKind::Join,
            Self::Notify(_) => NodeKind::Notify,
            Self::End(_) => NodeKind::End,
        }
    }

    pub fn parse(node_key: &str, kind: &str, config_json: &str) -> Result<Self, DefinitionError> {
        let kind: NodeKind = NodeKind::deserialize(
            StrDeserializer::<serde::de::value::Error>::new(kind),
        )
        .map_err(|_| DefinitionError::UnknownKind {
            node_key: node_key.to_owned(),
            kind: kind.to_owned(),
        })?;
        let bad_config = |reason| DefinitionError::InvalidConfig {
            node_key: node_key.to_owned(),
            kind: kind.as_str(),
            reason,
        };
        if !config_json.trim_start().starts_with('{') {
            return Err(bad_config("expected a JSON object"));
        }

        let parsed = json::parse(config_json).map_err(|_| bad_config("invalid JSON object"))?;
        if parsed.get("action").is_some_and(Value::is_null) {
            return Err(bad_config("action must be a supported action name"));
        }
        if parsed
            .get("snapshot")
            .is_some_and(|value| !value.is_object())
        {
            return Err(bad_config("snapshot must be an object"));
        }
        let config = match kind {
            NodeKind::Start => serde_json::from_value(parsed).map(Self::Start),
            NodeKind::Agent => serde_json::from_value(parsed).map(Self::Agent),
            NodeKind::Command => serde_json::from_value(parsed).map(Self::Command),
            NodeKind::Gate => serde_json::from_value(parsed).map(Self::Gate),
            NodeKind::Condition => serde_json::from_value(parsed).map(Self::Condition),
            NodeKind::Split => serde_json::from_value(parsed).map(Self::Split),
            NodeKind::Foreach => serde_json::from_value(parsed).map(Self::Foreach),
            NodeKind::Join => serde_json::from_value(parsed).map(Self::Join),
            NodeKind::Notify => serde_json::from_value(parsed).map(Self::Notify),
            NodeKind::End => serde_json::from_value(parsed).map(Self::End),
        }
        .map_err(|_| bad_config("invalid fields for this kind"))?;

        if config
            .snapshot()
            .is_some_and(|s| s.source.trim().is_empty())
        {
            return Err(bad_config("snapshot source must be nonblank"));
        }
        let required_text = match &config {
            Self::Agent(config) => Some(("role must be nonblank", &config.role)),
            Self::Command(config) => Some(("command must be nonblank", &config.command)),
            Self::Gate(config) => Some(("prompt must be nonblank", &config.prompt)),
            Self::Foreach(config) => Some(("items must be nonblank", &config.items)),
            Self::Notify(config) => Some(("message must be nonblank", &config.message)),
            _ => None,
        };
        if let Some((reason, text)) = required_text {
            if text.trim().is_empty() {
                return Err(bad_config(reason));
            }
        }
        Ok(config)
    }
}

// Internally tagged Serde enums also accept a positional sequence unless
// their deserializer explicitly requires a map.
fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct ObjectVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a configuration object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brief_template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<std::num::NonZeroU64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<std::num::NonZeroU64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<CommandEvidence>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandEvidence {
    Test,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<GateAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<GateRequirement>,
    #[serde(default = "independent_default", skip_serializing_if = "is_true")]
    pub independent: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    #[serde(deserialize_with = "deserialize_object")]
    pub expression: ConditionExpression,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum ConditionExpression {
    #[serde(rename = "==")]
    Equal { left: String, right: Value },
    #[serde(rename = "!=")]
    NotEqual { left: String, right: Value },
    #[serde(rename = "in")]
    In { left: String, right: Vec<Value> },
    #[serde(rename = "exists")]
    Exists { left: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForeachConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    pub items: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    #[serde(deserialize_with = "deserialize_object")]
    pub wait_for: JoinPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum JoinPolicy {
    All {},
    Any {},
    N { count: std::num::NonZeroU32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    pub outcome: EndOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndOutcome {
    Succeeded,
    Failed,
    Escalated,
}
