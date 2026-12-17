use super::lifecycle::{insert_definition, insert_draft, load_graph, require_version};
use super::{get_definition, get_version, WorkflowLifecycleError};
use crate::store::{now_unix, Db, SqliteStoreError};
use crate::workflow::canonical::canonical_json;
use crate::workflow::def::{WorkflowDefinition, WorkflowGraph, WorkflowVersion};
use crate::workflow::interchange::WorkflowDocument;
use rusqlite::{Connection, TransactionBehavior};

/// A single consistent database snapshot of one complete workflow version.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowDefinitionSnapshot {
    pub definition: WorkflowDefinition,
    pub version: WorkflowVersion,
    pub graph: WorkflowGraph,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowVersionSummary {
    pub def_id: String,
    pub version: i64,
    pub status: String,
    pub checksum: Option<String>,
}

impl Db {
    pub fn list_workflow_def_versions(
        &self,
    ) -> Result<Vec<WorkflowVersionSummary>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT def_id, version, status, checksum
             FROM workflow_def_versions ORDER BY def_id, version",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(WorkflowVersionSummary {
                def_id: row.get(0)?,
                version: row.get(1)?,
                status: row.get(2)?,
                checksum: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn load_workflow_definition(
        &self,
        def_id: &str,
        version: i64,
    ) -> Result<WorkflowDefinitionSnapshot, WorkflowLifecycleError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let definition = require_definition(&tx, def_id)?;
        let snapshot = WorkflowDefinitionSnapshot {
            definition,
            version: require_version(&tx, def_id, version)?.try_into()?,
            graph: load_graph(&tx, def_id, version)?,
        };
        tx.commit()?;
        Ok(snapshot)
    }

    /// Import the requested version as draft. Repeating identical content
    /// returns the stored version with its existing lifecycle metadata.
    pub fn import_workflow_definition(
        &self,
        document: &WorkflowDocument,
    ) -> Result<WorkflowVersion, WorkflowLifecycleError> {
        if document.version <= 0 {
            return Err(WorkflowLifecycleError::InvalidImportVersion);
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let def_id = &document.def_id;
        let version = document.version;
        let created_at = now_unix();
        let definition = match get_definition(&tx, def_id)? {
            Some(existing)
                if existing.name == document.name
                    && existing.description == document.description =>
            {
                existing.into()
            }
            Some(_) => {
                return Err(import_conflict(
                    document,
                    "definition name or description differs",
                ))
            }
            None => {
                insert_definition(
                    &tx,
                    def_id,
                    &document.name,
                    &document.description,
                    created_at,
                )?;
                require_definition(&tx, def_id)?
            }
        };
        let imported = if let Some(existing) = get_version(&tx, def_id, version)? {
            let version = existing.try_into()?;
            compare_existing(&tx, &definition, &version, document)?;
            version
        } else {
            insert_draft(&tx, def_id, version, created_at, &document.draft)?;
            require_version(&tx, def_id, version)?.try_into()?
        };
        tx.commit()?;
        Ok(imported)
    }
}

fn require_definition(
    conn: &Connection,
    def_id: &str,
) -> Result<WorkflowDefinition, WorkflowLifecycleError> {
    get_definition(conn, def_id)?
        .map(Into::into)
        .ok_or_else(|| WorkflowLifecycleError::MissingDefinition {
            def_id: def_id.to_owned(),
        })
}

fn compare_existing(
    conn: &Connection,
    definition: &WorkflowDefinition,
    version: &WorkflowVersion,
    document: &WorkflowDocument,
) -> Result<(), WorkflowLifecycleError> {
    let graph = load_graph(conn, &definition.def_id, version.version)?;
    let stored_bytes = canonical_json(definition, version, &graph)?;
    let draft = WorkflowVersion {
        input_schema: document.draft.input_schema.clone(),
        settings: document.draft.settings.clone(),
        ..version.clone()
    };
    let mut imported = document.draft.graph.clone();
    for edge in &mut imported.edges {
        edge.max_traversals = edge.traversal_limit();
    }
    let imported_bytes = canonical_json(definition, &draft, &imported)?;
    if stored_bytes != imported_bytes {
        return Err(import_conflict(document, "version content differs"));
    }
    Ok(())
}

fn import_conflict(document: &WorkflowDocument, reason: &'static str) -> WorkflowLifecycleError {
    WorkflowLifecycleError::ImportConflict {
        def_id: document.def_id.clone(),
        version: document.version,
        reason,
    }
}
