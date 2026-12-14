//! SQLite storage for versioned workflow definitions.

mod interchange;
mod lifecycle;

pub use interchange::{WorkflowDefinitionSnapshot, WorkflowVersionSummary};
pub(super) use lifecycle::load_graph;
pub use lifecycle::WorkflowLifecycleError;

use super::{
    Db, SqliteStoreError, WorkflowDefRecord, WorkflowDefVersionRecord, WorkflowEdgeRecord,
    WorkflowNodeRecord,
};
use rusqlite::{params, Connection, OptionalExtension};

impl Db {
    pub fn get_workflow_def(
        &self,
        def_id: &str,
    ) -> Result<Option<WorkflowDefRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        get_definition(&conn, def_id)
    }

    pub fn get_workflow_def_version(
        &self,
        def_id: &str,
        version: i64,
    ) -> Result<Option<WorkflowDefVersionRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        get_version(&conn, def_id, version)
    }

    pub fn list_workflow_nodes(
        &self,
        def_id: &str,
        version: i64,
    ) -> Result<Vec<WorkflowNodeRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        list_nodes(&conn, def_id, version)
    }

    pub fn list_workflow_edges(
        &self,
        def_id: &str,
        version: i64,
    ) -> Result<Vec<WorkflowEdgeRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        list_edges(&conn, def_id, version)
    }
}

fn get_definition(
    conn: &Connection,
    def_id: &str,
) -> Result<Option<WorkflowDefRecord>, SqliteStoreError> {
    Ok(conn
        .query_row(
            "SELECT def_id, name, description, created_at FROM workflow_defs WHERE def_id=?1",
            [def_id],
            |r| {
                Ok(WorkflowDefRecord {
                    def_id: r.get(0)?,
                    name: r.get(1)?,
                    description: r.get(2)?,
                    created_at: r.get(3)?,
                })
            },
        )
        .optional()?)
}

pub(super) fn get_version(
    conn: &Connection,
    def_id: &str,
    version: i64,
) -> Result<Option<WorkflowDefVersionRecord>, SqliteStoreError> {
    Ok(conn.query_row(
        "SELECT def_id, version, status, input_schema_json, settings_json, created_at, published_at, checksum
         FROM workflow_def_versions WHERE def_id=?1 AND version=?2",
        params![def_id, version],
        |r| Ok(WorkflowDefVersionRecord {
            def_id: r.get(0)?,
            version: r.get(1)?,
            status: r.get(2)?,
            input_schema_json: r.get(3)?,
            settings_json: r.get(4)?,
            created_at: r.get(5)?,
            published_at: r.get(6)?,
            checksum: r.get(7)?,
        }),
    ).optional()?)
}

fn list_nodes(
    conn: &Connection,
    def_id: &str,
    version: i64,
) -> Result<Vec<WorkflowNodeRecord>, SqliteStoreError> {
    let mut stmt = conn.prepare(
        "SELECT def_id, version, node_key, kind, label, config_json, break_before, pos_x, pos_y
         FROM workflow_nodes WHERE def_id=?1 AND version=?2 ORDER BY node_key",
    )?;
    let rows = stmt.query_map(params![def_id, version], |r| {
        Ok(WorkflowNodeRecord {
            def_id: r.get(0)?,
            version: r.get(1)?,
            node_key: r.get(2)?,
            kind: r.get(3)?,
            label: r.get(4)?,
            config_json: r.get(5)?,
            break_before: r.get(6)?,
            pos_x: r.get(7)?,
            pos_y: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn list_edges(
    conn: &Connection,
    def_id: &str,
    version: i64,
) -> Result<Vec<WorkflowEdgeRecord>, SqliteStoreError> {
    let mut stmt = conn.prepare(
        "SELECT def_id, version, edge_id, from_node, from_port, to_node, max_traversals, on_exhausted
         FROM workflow_edges WHERE def_id=?1 AND version=?2 ORDER BY edge_id",
    )?;
    let rows = stmt.query_map(params![def_id, version], |r| {
        Ok(WorkflowEdgeRecord {
            def_id: r.get(0)?,
            version: r.get(1)?,
            edge_id: r.get(2)?,
            from_node: r.get(3)?,
            from_port: r.get(4)?,
            to_node: r.get(5)?,
            max_traversals: r.get(6)?,
            on_exhausted: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
