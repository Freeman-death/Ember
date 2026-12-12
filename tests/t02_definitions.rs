//! T02 Step 1: durable schema for workflow definitions.

use ember::migrate;
use ember::store::Db;
use rusqlite::{types::Value, Connection};

const GRAPH: &str = "
    INSERT INTO workflow_defs (def_id, name, created_at)
        VALUES ('pilot', 'Pilot', 10), ('release', 'Release', 20);
    INSERT INTO workflow_def_versions (def_id, version, status, created_at)
        VALUES ('pilot', 1, 'draft', 11), ('pilot', 2, 'draft', 12),
               ('release', 1, 'published', 21);
    INSERT INTO workflow_nodes (def_id, version, node_key, kind)
        VALUES ('pilot', 1, 'start', 'start'), ('pilot', 1, 'end', 'end'),
               ('pilot', 2, 'start', 'start'), ('pilot', 2, 'other', 'end'),
               ('release', 1, 'start', 'start'), ('release', 1, 'review', 'notify'),
               ('release', 1, 'end', 'end');
    INSERT INTO workflow_edges (def_id, version, edge_id, from_node, to_node)
        VALUES ('pilot', 1, 'go', 'start', 'end'), ('pilot', 2, 'go', 'start', 'other'),
               ('release', 1, 'go', 'start', 'review'), ('release', 1, 'finish', 'review', 'end');";

#[test]
fn fresh_schema_enforces_graph_keys_and_indexes() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    migrate::run(&mut conn).unwrap();
    conn.execute_batch(GRAPH).unwrap();
    for sql in [
        "INSERT INTO workflow_def_versions (def_id, version, status, created_at) VALUES ('missing', 1, 'draft', 0)",
        "INSERT INTO workflow_nodes (def_id, version, node_key, kind) VALUES ('pilot', 3, 'x', 'end')",
        "UPDATE workflow_edges SET from_node='other' WHERE def_id='pilot' AND version=1",
        "UPDATE workflow_edges SET to_node='other' WHERE def_id='pilot' AND version=1",
        "UPDATE workflow_edges SET on_exhausted='other' WHERE def_id='pilot' AND version=1",
        "UPDATE workflow_def_versions SET status='typo'",
        "UPDATE workflow_edges SET max_traversals=0",
        "UPDATE workflow_nodes SET break_before=2",
        "INSERT INTO workflow_defs SELECT * FROM workflow_defs",
        "INSERT INTO workflow_def_versions SELECT * FROM workflow_def_versions",
        "INSERT INTO workflow_nodes SELECT * FROM workflow_nodes",
        "INSERT INTO workflow_edges SELECT * FROM workflow_edges",
    ] {
        assert_eq!(
            conn.execute(sql, []).unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation),
            "{sql}"
        );
    }
    for (index, columns) in [
        ("idx_workflow_def_versions_status", "def_id,status,version"),
        (
            "idx_workflow_edges_from",
            "def_id,version,from_node,from_port",
        ),
        ("idx_workflow_edges_to", "def_id,version,to_node"),
    ] {
        let actual: String = conn
            .query_row(
                "SELECT group_concat(name, ',' ORDER BY seqno) FROM pragma_index_info(?1)",
                [index],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(actual, columns);
    }
}

#[test]
fn traversal_limit_accepts_only_null_or_positive_integers() {
    let mut conn = Connection::open_in_memory().unwrap();
    migrate::run(&mut conn).unwrap();
    conn.execute_batch(GRAPH).unwrap();
    let update = "UPDATE workflow_edges SET max_traversals=?1
                  WHERE def_id='pilot' AND version=1 AND edge_id='go'";
    for value in [Some(3_i64), None] {
        assert_eq!(conn.execute(update, [value]).unwrap(), 1);
    }
    for value in [
        Value::Integer(0),
        Value::Integer(-1),
        Value::Real(1.5),
        Value::Text("invalid".into()),
    ] {
        let err = conn.execute(update, [&value]).unwrap_err();
        assert_eq!(
            err.sqlite_error().unwrap().extended_code,
            rusqlite::ffi::SQLITE_CONSTRAINT_CHECK,
            "{value:?}"
        );
    }
}

#[test]
fn store_reads_records_for_the_requested_definition_and_version() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ember.db");
    let db = Db::open(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(GRAPH).unwrap();
    conn.execute_batch(
        "UPDATE workflow_nodes SET pos_x=1.5, pos_y=-2.0, break_before=1
             WHERE def_id='pilot' AND version=1 AND node_key='end';
         UPDATE workflow_edges SET max_traversals=3, on_exhausted='end'
             WHERE def_id='pilot' AND version=1;",
    )
    .unwrap();

    let def = db.get_workflow_def("pilot").unwrap().unwrap();
    assert_eq!(def.name, "Pilot");
    assert_eq!(def.description, "");
    assert_eq!(def.created_at, 10);
    assert!(db.get_workflow_def("missing").unwrap().is_none());
    let v1 = db.get_workflow_def_version("pilot", 1).unwrap().unwrap();
    assert_eq!(v1.status, "draft");
    assert_eq!(v1.created_at, 11);
    assert_eq!(v1.input_schema_json, None);
    assert_eq!(v1.settings_json, "{}");
    assert_eq!(v1.published_at, None);
    assert_eq!(v1.checksum, None);
    assert!(db.get_workflow_def_version("pilot", 3).unwrap().is_none());
    assert!(db.get_workflow_def_version("missing", 1).unwrap().is_none());

    let nodes = db.list_workflow_nodes("pilot", 1).unwrap();
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0].node_key, "end");
    assert!(nodes[0].break_before);
    assert_eq!((nodes[0].pos_x, nodes[0].pos_y), (Some(1.5), Some(-2.0)));
    assert_eq!(nodes[1].node_key, "start");
    assert!(!nodes[1].break_before);
    assert_eq!(nodes[1].label, "");
    assert_eq!(nodes[1].config_json, "{}");
    assert_eq!((nodes[1].pos_x, nodes[1].pos_y), (None, None));
    let edges = db.list_workflow_edges("pilot", 1).unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].from_port, "ok");
    assert_eq!(edges[0].max_traversals, Some(3));
    assert_eq!(edges[0].on_exhausted.as_deref(), Some("end"));
    let v2 = db.list_workflow_edges("pilot", 2).unwrap();
    assert_eq!(v2.len(), 1);
    assert_eq!(v2[0].to_node, "other");
    assert_eq!(v2[0].on_exhausted, None);
    assert!(db.list_workflow_nodes("missing", 1).unwrap().is_empty());
    assert!(db.list_workflow_edges("missing", 1).unwrap().is_empty());
}

#[test]
fn reused_graph_keys_are_scoped_by_definition_and_version() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ember.db");
    let db = Db::open(&path).unwrap();
    Connection::open(path)
        .unwrap()
        .execute_batch(GRAPH)
        .unwrap();

    for (def_id, version, status, created_at, node_keys, edge_destinations) in [
        (
            "pilot",
            1,
            "draft",
            11,
            &["end", "start"][..],
            &[("go", "end")][..],
        ),
        (
            "pilot",
            2,
            "draft",
            12,
            &["other", "start"],
            &[("go", "other")],
        ),
        (
            "release",
            1,
            "published",
            21,
            &["end", "review", "start"],
            &[("finish", "end"), ("go", "review")],
        ),
    ] {
        let record = db
            .get_workflow_def_version(def_id, version)
            .unwrap()
            .unwrap();
        assert_eq!((record.def_id.as_str(), record.version), (def_id, version));
        assert_eq!(
            (record.status.as_str(), record.created_at),
            (status, created_at)
        );

        let nodes = db.list_workflow_nodes(def_id, version).unwrap();
        assert!(nodes
            .iter()
            .all(|n| n.def_id == def_id && n.version == version));
        assert_eq!(
            nodes
                .iter()
                .map(|n| n.node_key.as_str())
                .collect::<Vec<_>>(),
            node_keys
        );
        let edges = db.list_workflow_edges(def_id, version).unwrap();
        assert!(edges
            .iter()
            .all(|e| e.def_id == def_id && e.version == version));
        assert_eq!(
            edges
                .iter()
                .map(|e| (e.edge_id.as_str(), e.to_node.as_str()))
                .collect::<Vec<_>>(),
            edge_destinations
        );
    }
}

#[test]
fn rerun_leaves_schema_and_populated_graph_untouched() {
    let mut conn = Connection::open_in_memory().unwrap();
    migrate::run(&mut conn).unwrap();
    conn.execute_batch(GRAPH).unwrap();
    let schema_version = |conn: &Connection| {
        conn.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let version = schema_version(&conn);
    let writes = conn.total_changes();
    migrate::run(&mut conn).unwrap();
    // The embedded DDL itself is also safe to replay.
    conn.execute_batch(include_str!(
        "../src/migrations/0005_workflow_definitions.sql"
    ))
    .unwrap();
    assert_eq!(conn.total_changes(), writes);
    assert_eq!(schema_version(&conn), version);
}
