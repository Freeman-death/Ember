use super::*;
use rusqlite::types::Value;

const ORIGINAL: &str = include_str!("../migrations/history/c4995be.sql");
const STRICT: &str = include_str!("../migrations/0005_workflow_definitions.sql");

fn branch_database(sql: &'static str) -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    run_with_migrations(&mut conn, &MIGRATIONS[..4]).unwrap();
    conn.execute_batch(sql).unwrap();
    conn.execute(
        "INSERT INTO schema_migrations VALUES (5, 42, ?1)",
        [checksum(sql)],
    )
    .unwrap();
    conn.execute_batch(
        "
        INSERT INTO workflow_defs VALUES ('a','A','',1);
        INSERT INTO workflow_def_versions (def_id,version,status,created_at)
            VALUES ('a',1,'published',1), ('a',2,'draft',2);
        INSERT INTO workflow_nodes (def_id,version,node_key,kind)
            VALUES ('a',1,'x','agent'), ('a',1,'y','end'), ('a',2,'x','start'), ('a',2,'z','end');
        INSERT INTO workflow_edges VALUES
            ('a',1,'go','x','fail','x',3,'y'), ('a',2,'go','x','ok','z',NULL,NULL);
    ",
    )
    .unwrap();
    conn
}

fn rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

const EDGES: &str = "SELECT * FROM workflow_edges ORDER BY version";
const SCHEMA: &str =
    "SELECT name, sql FROM sqlite_schema WHERE tbl_name='workflow_edges' ORDER BY name";
const HISTORY: &str = "SELECT * FROM schema_migrations ORDER BY version";

#[test]
fn both_branch_graphs_upgrade_without_rewriting_history() {
    let mut fresh = Connection::open_in_memory().unwrap();
    run(&mut fresh).unwrap();
    for sql in [ORIGINAL, STRICT] {
        let mut conn = branch_database(sql);
        let edges = rows(&conn, EDGES);
        let history = rows(&conn, HISTORY);
        run(&mut conn).unwrap();
        assert_eq!(rows(&conn, HISTORY)[..5], history);
        assert_eq!(rows(&conn, HISTORY).len(), 6);
        assert_eq!(rows(&conn, EDGES), edges);
        assert_eq!(rows(&conn, SCHEMA), rows(&fresh, SCHEMA));
        assert!(rows(&conn, "PRAGMA foreign_key_check").is_empty());
        for (assignment, code) in [
            ("to_node='z'", rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
            ("max_traversals=1.5", rusqlite::ffi::SQLITE_CONSTRAINT_CHECK),
        ] {
            let err = conn
                .execute(
                    &format!("UPDATE workflow_edges SET {assignment} WHERE version=1"),
                    [],
                )
                .unwrap_err();
            assert_eq!(err.sqlite_error().unwrap().extended_code, code);
        }
        let changes = conn.total_changes();
        run(&mut conn).unwrap();
        assert_eq!(conn.total_changes(), changes);
        assert_eq!(rows(&conn, EDGES), edges);
    }
}

#[test]
fn invalid_branch_limit_preserves_schema_history_and_all_edges() {
    for value in [
        Value::Real(1.5),
        Value::Text("bad".into()),
        Value::Blob(vec![1]),
    ] {
        let mut conn = branch_database(ORIGINAL);
        conn.execute(
            "UPDATE workflow_edges SET max_traversals=?1 WHERE version=2",
            [value],
        )
        .unwrap();
        let snapshot = |c: &Connection| [rows(c, EDGES), rows(c, HISTORY), rows(c, SCHEMA)];
        let before = snapshot(&conn);
        let error = run(&mut conn).unwrap_err();
        assert!(error.to_string().contains("max_traversals"), "{error}");
        assert_eq!(snapshot(&conn), before);
        assert!(conn.is_autocommit());
        conn.execute(
            "UPDATE workflow_edges SET max_traversals=2 WHERE version=2",
            [],
        )
        .unwrap();
        run(&mut conn).unwrap();
    }
}

#[test]
fn unknown_branch_checksum_blocks_rebuild() {
    let mut conn = branch_database(ORIGINAL);
    conn.execute(
        "UPDATE schema_migrations SET checksum='unknown' WHERE version=5",
        [],
    )
    .unwrap();
    let before = rows(&conn, HISTORY);
    assert!(matches!(
        run(&mut conn),
        Err(MigrateError::ChecksumMismatch { version: 5, .. })
    ));
    assert_eq!(rows(&conn, HISTORY), before);
}

#[test]
fn branch_sql_matches_both_recorded_digests() {
    assert_eq!(
        checksum(ORIGINAL),
        "d05a6ba4bf0b5f20e6e074c5a0f2ebe030884258a94e23cf01110f76634eff9f"
    );
    assert_eq!(
        checksum(STRICT),
        "26d52edd5bd785e0d42532ff3a55e891fb623d640e7bc433bc22e9f0907e788c"
    );
}

#[test]
fn missing_branch_endpoint_rolls_back_rebuild() {
    let mut conn = branch_database(ORIGINAL);
    conn.execute_batch(
        "PRAGMA foreign_keys=OFF;
        UPDATE workflow_edges SET on_exhausted='z' WHERE version=1;
        PRAGMA foreign_keys=ON;",
    )
    .unwrap();
    let before = rows(&conn, EDGES);
    let history = rows(&conn, HISTORY);
    let error = run(&mut conn).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("missing workflow edge endpoints"),
        "{error}"
    );
    assert_eq!(rows(&conn, EDGES), before);
    assert_eq!(rows(&conn, HISTORY), history);
}
