//! P2 histories predate graph runs. Preserve identity even for stale evidence.
use super::{mem, run, run_with_migrations, table_columns, Connection, MIGRATIONS};
use rusqlite::types::Value;

const EVIDENCE: &str = "SELECT id,run_id,stage_key,kind,status,revision_hash,actor,command,
    exit_code,log_path,log_hash,summary,created_at FROM workflow_evidence ORDER BY id";
const APPROVALS: &str = "SELECT id,run_id,stage_key,action,revision_hash,approver,created_at
    FROM workflow_approvals ORDER BY id";

fn fixture() -> Connection {
    let mut conn = mem();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    run_with_migrations(&mut conn, &MIGRATIONS[..16]).unwrap();
    conn.execute_batch(
        "INSERT INTO workflow_runs(run_id,kind,title,created_by,status,current_stage,
           artifact_revision,artifact_manifest_json,artifact_source,artifact_snapshot,
           rework_attempts,created_at,updated_at) VALUES
         ('a','app','App title','owner','running','test','new','[]','src','snap',1,11,22),
         ('s','service','Service title','owner','previewed','private_preview','rev','[]','in','out',0,12,23);
         INSERT INTO workflow_stages(run_id,stage_key,ordinal,status,created_at,updated_at) VALUES
         ('a','design',0,'done',11,12),('a','build',1,'done',11,20),
         ('a','test',2,'running',11,22),('a','review',3,'pending',11,22),
         ('a','approve',4,'pending',11,22),('a','staging_deploy',5,'pending',11,22),
         ('s','brief',0,'done',12,13),('s','build',1,'done',12,14),
         ('s','test',2,'done',12,15),('s','review',3,'done',12,16),
         ('s','approve',4,'done',12,17),('s','private_preview',5,'done',12,23);
         INSERT INTO workflow_evidence VALUES
          (7,'a','test','test','pass','old','runner','test',0,'p','h','passed',13),
          (9,'a','review','review','fail','old','qa','',NULL,NULL,NULL,'redo',14),
          (30,'s','test','test','pass','rev','runner','test',0,'log','hash','ok',15),
          (31,'s','review','review','pass','rev','qa','',NULL,NULL,NULL,'passed',16);
         INSERT INTO workflow_approvals VALUES
          (3,'a','approve','staging_deploy','old','owner',13),
          (5,'s','approve','private_preview','rev','owner',17);
         INSERT INTO workflow_rework VALUES (1,'a','review',1,'redo',9,14);"
    ).unwrap();
    conn
}

fn rows(conn: &Connection, query: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(query).unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |r| (0..columns).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn count(conn: &Connection, query: &str) -> i64 {
    conn.query_row(query, [], |r| r.get(0)).unwrap()
}

#[test]
fn maps_both_templates_and_preserves_revision_bound_history() {
    let mut conn = fixture();
    let evidence = rows(&conn, EVIDENCE);
    let approvals = rows(&conn, APPROVALS);
    run(&mut conn).unwrap();
    assert_eq!(rows(&conn, EVIDENCE), evidence);
    assert_eq!(rows(&conn, APPROVALS), approvals);
    assert_eq!(count(&conn,"SELECT count(*) FROM runs WHERE def_version=1 AND created_by='owner'
        AND ((run_id='a' AND def_id='legacy-app' AND status='paused' AND title='App title')
        OR (run_id='s' AND def_id='legacy-service' AND status='succeeded' AND title='Service title'))"),2);
    assert_eq!(count(&conn,"SELECT count(*) FROM workflow_stages s JOIN node_runs n
        ON n.run_id=s.run_id AND n.node_key=s.stage_key WHERE n.branch_id='main' AND n.attempt=1
        AND n.status=CASE s.status WHEN 'done' THEN 'succeeded' WHEN 'running' THEN 'awaiting_continue'
        WHEN 'pending' THEN 'ready' END"),12);
    assert_eq!(count(&conn,"SELECT count(*) FROM run_artifacts a JOIN workflow_runs r USING(run_id)
        WHERE a.artifact_revision=r.artifact_revision AND a.artifact_manifest_json=r.artifact_manifest_json
        AND a.artifact_source=r.artifact_source AND a.artifact_snapshot=r.artifact_snapshot"),2);
    for (table, n) in [("workflow_evidence", 4), ("workflow_approvals", 2)] {
        assert_eq!(
            count(
                &conn,
                &format!(
                    "SELECT count(*) FROM {table} WHERE node_key=stage_key
            AND branch_id='main' AND attempt=1 AND role IS NULL"
                )
            ),
            n
        );
    }
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM workflow_rework r JOIN workflow_evidence e
        ON e.id=r.evidence_id AND e.run_id=r.run_id WHERE e.id=9 AND e.revision_hash='old'"
        ),
        1
    );
    assert!(rows(&conn, "PRAGMA foreign_key_check").is_empty());
}

#[test]
fn orphan_attempts_are_rejected() {
    let mut conn = fixture();
    run(&mut conn).unwrap();
    for table in ["workflow_evidence", "workflow_approvals"] {
        for change in ["attempt=99", "branch_id='unknown'", "run_id='absent'"] {
            let err = conn
                .execute(&format!("UPDATE {table} SET {change} WHERE run_id='a'"), [])
                .unwrap_err();
            assert_eq!(
                err.sqlite_error().unwrap().extended_code,
                rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
            );
        }
    }
    assert!(rows(&conn, "PRAGMA foreign_key_check").is_empty());
}

#[test]
fn ledger_and_sql_replay_do_not_duplicate_evidence_or_reset_graph_attempts() {
    let mut conn = fixture();
    run(&mut conn).unwrap();
    conn.execute_batch("INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status)
        VALUES ('a','legacy-app',1,'test','branch',2,'succeeded');
        INSERT INTO workflow_evidence(run_id,stage_key,node_key,branch_id,attempt,kind,status,revision_hash,created_at)
        VALUES ('a','test','test','branch',2,'test','pass','new',30);").unwrap();
    let snapshot = |db: &Connection| {
        [
            "runs",
            "node_runs",
            "workflow_evidence",
            "workflow_approvals",
            "run_artifacts",
            "workflow_rework",
        ]
        .map(|table| rows(db, &format!("SELECT * FROM {table} ORDER BY 1,2,3,4,5,6")))
    };
    let expected = snapshot(&conn);
    let changes = conn.total_changes();
    run(&mut conn).unwrap();
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(MIGRATIONS[16].version, 17);
    conn.execute_batch(MIGRATIONS[16].sql).unwrap();
    assert_eq!(snapshot(&conn), expected);
    assert!(rows(&conn, "PRAGMA foreign_key_check").is_empty());
}

#[test]
fn graph_identity_collision_rolls_back_upgrade() {
    let mut conn = fixture();
    conn.execute_batch(
        "INSERT INTO runs(run_id,def_id,def_version,status,created_by,created_at,updated_at)
        VALUES ('s','legacy-app',1,'running','other',1,1)",
    )
    .unwrap();
    let original = rows(&conn, "SELECT * FROM runs");
    let evidence = rows(&conn, EVIDENCE);
    let approvals = rows(&conn, APPROVALS);
    assert!(run(&mut conn).is_err());
    assert_eq!(
        count(&conn, "SELECT max(version) FROM schema_migrations"),
        16
    );
    assert_eq!(rows(&conn, "SELECT * FROM runs"), original);
    assert_eq!(rows(&conn, EVIDENCE), evidence);
    assert_eq!(rows(&conn, APPROVALS), approvals);
    assert!(table_columns(&conn, "run_artifacts").is_empty());
    assert!(!table_columns(&conn, "workflow_evidence").contains(&"node_key".to_string()));
    conn.execute("DELETE FROM runs WHERE run_id='s'", [])
        .unwrap();
    run(&mut conn).unwrap();
    assert_eq!(count(&conn, "SELECT count(*) FROM runs"), 2);
}

#[test]
fn reserved_template_names_do_not_block_existing_or_new_legacy_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let mut conn = Connection::open(&path).unwrap();
    run_with_migrations(&mut conn, &MIGRATIONS[..7]).unwrap();
    conn.execute_batch(
        "INSERT INTO workflow_defs(def_id,name,created_at)
        VALUES('legacy-app','Mine',1),('legacy-service','My service',1);
        INSERT INTO workflow_runs(run_id,kind,status,current_stage,created_at,updated_at)
        VALUES('old','app','running','build',1,2);
        INSERT INTO workflow_stages(run_id,stage_key,status,created_at,updated_at)
        VALUES('old','build','running',1,2);",
    )
    .unwrap();
    run(&mut conn).unwrap();
    drop(conn);
    let db = crate::store::Db::open(&path).unwrap();
    let new = crate::workflow::create_run(&db, "service", "new", "owner").unwrap();
    for (id, kind) in [("old", "app"), (new.as_str(), "service")] {
        let r = db.get_run(id).unwrap().unwrap();
        assert_eq!(r.def_id, format!("ember-p2-{kind}"));
        let snapshot = db.load_workflow_definition(&r.def_id, 1).unwrap();
        let digest = crate::workflow::canonical::canonical_checksum(
            &snapshot.definition,
            &snapshot.version,
            &snapshot.graph,
        )
        .unwrap();
        assert_eq!(snapshot.version.checksum, Some(digest));
        assert!(db
            .get_workflow_def_version(&format!("legacy-{kind}"), 1)
            .unwrap()
            .is_none());
        assert!(db.set_run_paused(id, false).is_err());
    }
}

#[test]
fn both_reserved_names_occupied_rolls_back_without_adopting_user_graphs() {
    let mut conn = mem();
    run_with_migrations(&mut conn, &MIGRATIONS[..7]).unwrap();
    conn.execute_batch(
        "INSERT INTO workflow_defs(def_id,name,created_at)
         VALUES('legacy-app','Mine',1),('ember-p2-app','Also mine',2);
         INSERT INTO workflow_runs(run_id,kind,status,current_stage,created_at,updated_at)
         VALUES('old','app','running','build',1,2);",
    )
    .unwrap();
    run_with_migrations(&mut conn, &MIGRATIONS[..16]).unwrap();
    let headers = rows(&conn, "SELECT * FROM workflow_defs ORDER BY def_id");
    let error = run(&mut conn).unwrap_err();
    assert!(error.to_string().contains("legacy workflow seeds"));
    assert_eq!(
        rows(&conn, "SELECT * FROM workflow_defs ORDER BY def_id"),
        headers
    );
    assert_eq!(count(&conn, "SELECT count(*) FROM workflow_runs"), 1);
    assert_eq!(count(&conn, "SELECT count(*) FROM runs"), 0);
    assert_eq!(
        count(&conn, "SELECT max(version) FROM schema_migrations"),
        16
    );
    assert!(table_columns(&conn, "run_artifacts").is_empty());
}

#[test]
fn unstamped_database_preserves_graph_foreign_keys_during_legacy_repair() {
    let mut conn = fixture();
    run(&mut conn).unwrap();
    let history = rows(&conn, EVIDENCE);
    conn.execute_batch(
        "INSERT INTO edge_traversals(run_id,def_id,def_version,edge_id,branch_id,count)
        VALUES('a','legacy-app',1,'start-ok','main',3);
        DROP INDEX idx_agent_roles_active;
        DROP TABLE schema_migrations",
    )
    .unwrap();
    run(&mut conn).unwrap();
    assert_eq!(rows(&conn, EVIDENCE), history);
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM sqlite_schema WHERE sql LIKE '%node_runs_0011%' OR sql LIKE '%thread_scopes_0011%'"
        ),
        0
    );
    assert!(rows(&conn, "PRAGMA foreign_key_check").is_empty());
    assert_eq!(count(&conn, "SELECT count(*) FROM live_agent_calls"), 0);
    assert_eq!(
        count(&conn, "SELECT count FROM edge_traversals WHERE run_id='a'"),
        3
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM pragma_index_list('agent_roles')
        WHERE name='idx_agent_roles_active' AND [unique]=1 AND partial=1"
        ),
        1
    );
}

#[test]
fn snapshot_epochs_preserve_existing_history_and_advance_on_replay_of_content() {
    let mut conn = fixture();
    run(&mut conn).unwrap();
    let epoch = |db: &Connection| {
        rows(db,
        "SELECT generation,evidence_floor,approval_floor FROM run_artifact_epochs WHERE run_id='a'")
    };
    assert_eq!(count(&conn, "SELECT count(*) FROM run_artifact_epochs WHERE generation=1 AND evidence_floor=0 AND approval_floor=0"), 2);
    conn.execute_batch(
        "UPDATE workflow_runs SET artifact_revision=artifact_revision WHERE run_id='a'",
    )
    .unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM run_artifact_epochs WHERE run_id='a' AND generation=2
        AND evidence_floor >= (SELECT max(id) FROM workflow_evidence)
        AND approval_floor >= (SELECT max(id) FROM workflow_approvals)"
        ),
        1
    );
    let expected = epoch(&conn);
    conn.execute_batch(MIGRATIONS[17].sql).unwrap();
    assert_eq!(epoch(&conn), expected);
    conn.execute_batch("UPDATE run_artifacts SET artifact_revision='new' WHERE run_id='a'")
        .unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT generation FROM run_artifact_epochs WHERE run_id='a'"
        ),
        3
    );
}
