use super::{get_definition, get_version, list_edges, list_nodes};
use crate::store::{now_unix, Db, SqliteStoreError, WorkflowDefVersionRecord};
use crate::workflow::canonical::{canonical_checksum, validate_position, CanonicalError};
use crate::workflow::def::{
    DefinitionError, NodeConfig, VersionStatus, WorkflowDraft, WorkflowGraph, WorkflowVersion,
};
use crate::workflow::validate::{validate, RoleCatalog, ValidationError};
use rusqlite::{params, Connection, TransactionBehavior};
use std::collections::BTreeSet;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorkflowLifecycleError {
    #[error("workflow definition {def_id:?} already exists")]
    AlreadyExists { def_id: String },
    #[error("workflow import version must be positive")]
    InvalidImportVersion,
    #[error("cannot import workflow definition {def_id:?} version {version}: {reason}")]
    ImportConflict {
        def_id: String,
        version: i64,
        reason: &'static str,
    },
    #[error("workflow definition {def_id:?} was not found")]
    MissingDefinition { def_id: String },
    #[error("workflow definition {def_id:?} version {version} was not found")]
    MissingVersion { def_id: String, version: i64 },
    #[error(
        "cannot {action} workflow definition {def_id:?} version {version} in {found:?} status"
    )]
    WrongStatus {
        def_id: String,
        version: i64,
        action: &'static str,
        found: VersionStatus,
    },
    #[error("workflow definition {def_id:?} has no available version number")]
    VersionLimit { def_id: String },
    #[error("workflow definition {def_id:?} version {version} did not record its transition")]
    TransitionNotRecorded { def_id: String, version: i64 },
    #[error(transparent)]
    Store(#[from] SqliteStoreError),
    #[error(transparent)]
    Definition(#[from] DefinitionError),
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error(transparent)]
    Canonical(#[from] CanonicalError),
}

impl From<rusqlite::Error> for WorkflowLifecycleError {
    fn from(error: rusqlite::Error) -> Self {
        SqliteStoreError::from(error).into()
    }
}

impl Db {
    /// Atomically create a definition and its first draft.
    pub fn create_workflow_definition(
        &self,
        def_id: &str,
        name: &str,
        description: &str,
        draft: &WorkflowDraft,
    ) -> Result<WorkflowVersion, WorkflowLifecycleError> {
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let created_at = now_unix();
        insert_definition(&tx, def_id, name, description, created_at)?;
        insert_draft(&tx, def_id, 1, created_at, draft)?;
        let version = require_version(&tx, def_id, 1)?.try_into()?;
        tx.commit()?;
        Ok(version)
    }

    /// Replace a draft, or derive a new draft from a published version.
    pub fn edit_workflow_definition(
        &self,
        def_id: &str,
        version: i64,
        draft: &WorkflowDraft,
    ) -> Result<WorkflowVersion, WorkflowLifecycleError> {
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_version(&tx, def_id, version)?;
        let target = match VersionStatus::parse(def_id, version, &record.status)? {
            VersionStatus::Draft => {
                replace_draft(&tx, def_id, version, draft)?;
                version
            }
            VersionStatus::Published => {
                let target = next_version(&tx, def_id)?;
                insert_draft(&tx, def_id, target, now_unix(), draft)?;
                target
            }
            VersionStatus::Archived => {
                return Err(wrong_status(&record, "edit", VersionStatus::Archived));
            }
        };
        let version = require_version(&tx, def_id, target)?.try_into()?;
        tx.commit()?;
        Ok(version)
    }

    /// Validate and publish the stored draft atomically. Resolve role names
    /// before calling this method so validation needs no I/O or DB reentry.
    pub fn publish_workflow_definition(
        &self,
        def_id: &str,
        version: i64,
        available_roles: &BTreeSet<String>,
    ) -> Result<WorkflowVersion, WorkflowLifecycleError> {
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_version(&tx, def_id, version)?;
        require_status(&record, "publish", VersionStatus::Draft)?;
        let draft = WorkflowVersion::try_from(record)?;
        let definition = get_definition(&tx, def_id)?.ok_or_else(|| {
            WorkflowLifecycleError::MissingDefinition {
                def_id: def_id.to_owned(),
            }
        })?;
        let graph = load_graph(&tx, def_id, version)?;
        crate::workflow::validate::command_env(&draft.settings)?;
        validate(&graph, &PreloadedRoles(available_roles))?;
        let checksum = canonical_checksum(&definition.into(), &draft, &graph)?;
        let changed = tx.execute(
            "UPDATE workflow_def_versions
             SET status = 'published', published_at = ?3, checksum = ?4
             WHERE def_id = ?1 AND version = ?2 AND status = 'draft'",
            params![def_id, version, now_unix(), checksum],
        )?;
        ensure_changed(changed, def_id, version)?;
        let published = require_version(&tx, def_id, version)?.try_into()?;
        tx.commit()?;
        Ok(published)
    }

    /// Archive a published version, preserving its graph and publication proof.
    pub fn archive_workflow_definition(
        &self,
        def_id: &str,
        version: i64,
    ) -> Result<WorkflowVersion, WorkflowLifecycleError> {
        let mut connection = self.lock()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_version(&tx, def_id, version)?;
        require_status(&record, "archive", VersionStatus::Published)?;
        let changed = tx.execute(
            "UPDATE workflow_def_versions SET status = 'archived'
             WHERE def_id = ?1 AND version = ?2 AND status = 'published'",
            params![def_id, version],
        )?;
        ensure_changed(changed, def_id, version)?;
        let archived = require_version(&tx, def_id, version)?.try_into()?;
        tx.commit()?;
        Ok(archived)
    }
}

struct PreloadedRoles<'a>(&'a BTreeSet<String>);

impl RoleCatalog for PreloadedRoles<'_> {
    fn contains_role(&self, role: &str) -> bool {
        self.0.contains(role)
    }
}

pub(super) fn insert_definition(
    conn: &Connection,
    def_id: &str,
    name: &str,
    description: &str,
    created_at: i64,
) -> Result<(), WorkflowLifecycleError> {
    let inserted = conn.execute(
        "INSERT INTO workflow_defs (def_id, name, description, created_at)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT(def_id) DO NOTHING",
        params![def_id, name, description, created_at],
    )?;
    if inserted == 0 {
        return Err(WorkflowLifecycleError::AlreadyExists {
            def_id: def_id.to_owned(),
        });
    }
    Ok(())
}

fn next_version(conn: &Connection, def_id: &str) -> Result<i64, WorkflowLifecycleError> {
    let max: i64 = conn.query_row(
        "SELECT MAX(version) FROM workflow_def_versions WHERE def_id = ?1",
        [def_id],
        |row| row.get(0),
    )?;
    max.checked_add(1)
        .ok_or_else(|| WorkflowLifecycleError::VersionLimit {
            def_id: def_id.to_owned(),
        })
}

pub(super) fn require_version(
    conn: &Connection,
    def_id: &str,
    version: i64,
) -> Result<WorkflowDefVersionRecord, WorkflowLifecycleError> {
    get_version(conn, def_id, version)?.ok_or_else(|| WorkflowLifecycleError::MissingVersion {
        def_id: def_id.to_owned(),
        version,
    })
}

fn require_status(
    record: &WorkflowDefVersionRecord,
    action: &'static str,
    required: VersionStatus,
) -> Result<(), WorkflowLifecycleError> {
    let found = VersionStatus::parse(&record.def_id, record.version, &record.status)?;
    if found != required {
        return Err(wrong_status(record, action, found));
    }
    Ok(())
}

fn wrong_status(
    record: &WorkflowDefVersionRecord,
    action: &'static str,
    found: VersionStatus,
) -> WorkflowLifecycleError {
    WorkflowLifecycleError::WrongStatus {
        def_id: record.def_id.clone(),
        version: record.version,
        action,
        found,
    }
}

fn ensure_changed(
    changed: usize,
    def_id: &str,
    version: i64,
) -> Result<(), WorkflowLifecycleError> {
    if changed != 1 {
        return Err(WorkflowLifecycleError::TransitionNotRecorded {
            def_id: def_id.to_owned(),
            version,
        });
    }
    Ok(())
}

pub(in crate::store) fn load_graph(
    conn: &Connection,
    def_id: &str,
    version: i64,
) -> Result<WorkflowGraph, WorkflowLifecycleError> {
    let nodes = list_nodes(conn, def_id, version)?
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<Vec<_>, DefinitionError>>()?;
    let edges = list_edges(conn, def_id, version)?
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(WorkflowGraph { nodes, edges })
}

pub(super) fn insert_draft(
    conn: &Connection,
    def_id: &str,
    version: i64,
    created_at: i64,
    draft: &WorkflowDraft,
) -> Result<(), WorkflowLifecycleError> {
    let (input_schema, settings) = encode_version_fields(draft)?;
    let inserted = conn.execute(
        "INSERT INTO workflow_def_versions
         (def_id, version, status, input_schema_json, settings_json, created_at)
         VALUES (?1, ?2, 'draft', ?3, ?4, ?5)",
        params![def_id, version, input_schema, settings, created_at],
    )?;
    ensure_changed(inserted, def_id, version)?;
    insert_graph(conn, def_id, version, &draft.graph)
}

fn replace_draft(
    conn: &Connection,
    def_id: &str,
    version: i64,
    draft: &WorkflowDraft,
) -> Result<(), WorkflowLifecycleError> {
    let (input_schema, settings) = encode_version_fields(draft)?;
    let changed = conn.execute(
        "UPDATE workflow_def_versions
         SET input_schema_json = ?3, settings_json = ?4, published_at = NULL, checksum = NULL
         WHERE def_id = ?1 AND version = ?2 AND status = 'draft'",
        params![def_id, version, input_schema, settings],
    )?;
    ensure_changed(changed, def_id, version)?;
    conn.execute(
        "DELETE FROM workflow_edges WHERE def_id = ?1 AND version = ?2",
        params![def_id, version],
    )?;
    conn.execute(
        "DELETE FROM workflow_nodes WHERE def_id = ?1 AND version = ?2",
        params![def_id, version],
    )?;
    insert_graph(conn, def_id, version, &draft.graph)
}

fn encode_version_fields(
    draft: &WorkflowDraft,
) -> Result<(Option<String>, String), SqliteStoreError> {
    let input_schema = draft
        .input_schema
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    Ok((input_schema, serde_json::to_string(&draft.settings)?))
}

fn insert_graph(
    conn: &Connection,
    def_id: &str,
    version: i64,
    graph: &WorkflowGraph,
) -> Result<(), WorkflowLifecycleError> {
    let mut node_insert = conn.prepare(
        "INSERT INTO workflow_nodes
         (def_id, version, node_key, kind, label, config_json, break_before, pos_x, pos_y)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for node in &graph.nodes {
        validate_position(node)?;
        let config = encode_config(&node.config)?;
        let kind = node.config.kind().as_str();
        let decoded = NodeConfig::parse(&node.node_key, kind, &config)?;
        if decoded != node.config {
            return Err(DefinitionError::InvalidConfig {
                node_key: node.node_key.clone(),
                kind,
                reason: "configuration changes when read back",
            }
            .into());
        }
        let inserted = node_insert.execute(params![
            def_id,
            version,
            node.node_key,
            kind,
            node.label,
            config,
            node.break_before,
            node.pos_x,
            node.pos_y,
        ])?;
        ensure_changed(inserted, def_id, version)?;
    }
    let mut edge_insert = conn.prepare(
        "INSERT INTO workflow_edges
         (def_id, version, edge_id, from_node, from_port, to_node, max_traversals, on_exhausted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for edge in &graph.edges {
        let limit = edge.traversal_limit();
        if edge.on_exhausted.is_some() && limit.is_none() {
            return Err(ValidationError::InvalidGuard {
                edge_id: edge.edge_id.clone(),
            }
            .into());
        }
        let inserted = edge_insert.execute(params![
            def_id,
            version,
            edge.edge_id,
            edge.from_node,
            edge.from_port,
            edge.to_node,
            limit,
            edge.on_exhausted,
        ])?;
        ensure_changed(inserted, def_id, version)?;
    }
    Ok(())
}

fn encode_config(config: &NodeConfig) -> Result<String, SqliteStoreError> {
    let json = match config {
        NodeConfig::Start(config) | NodeConfig::Split(config) => serde_json::to_string(config),
        NodeConfig::Agent(config) => serde_json::to_string(config),
        NodeConfig::Command(config) => serde_json::to_string(config),
        NodeConfig::Gate(config) => serde_json::to_string(config),
        NodeConfig::Condition(config) => serde_json::to_string(config),
        NodeConfig::Foreach(config) => serde_json::to_string(config),
        NodeConfig::Join(config) => serde_json::to_string(config),
        NodeConfig::Notify(config) => serde_json::to_string(config),
        NodeConfig::End(config) => serde_json::to_string(config),
    }?;
    Ok(json)
}
