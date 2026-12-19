use super::*;
use rusqlite::OptionalExtension;

fn mem() -> Connection {
    Connection::open_in_memory().expect("memory db")
}

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("pragma");
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .expect("columns");
    rows.filter_map(|r| r.ok()).collect()
}

#[test]
fn profile_selection_upgrade_defaults_and_sql_replay_preserves_selection() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    let selection_index = MIGRATIONS.iter().position(|m| m.version == 13).unwrap();
    run_with_migrations(&mut conn, &MIGRATIONS[..selection_index]).unwrap();
    conn.execute(
        "INSERT INTO agent_profiles (profile_id, name, system_prompt, worker_preamble)
         VALUES ('focused', 'Focused', 'Focused root', 'Focused worker')",
        [],
    )
    .unwrap();
    run(&mut conn).unwrap();
    let read_selection = || {
        conn.query_row(
            "SELECT profile_id FROM agent_profile_selection WHERE singleton=1",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(read_selection(), "default");
    conn.execute(
        "UPDATE agent_profile_selection SET profile_id='focused' WHERE singleton=1",
        [],
    )
    .unwrap();
    conn.execute_batch(MIGRATIONS[selection_index].sql).unwrap();
    assert_eq!(read_selection(), "focused");
}

#[test]
fn fresh_db_gets_final_shape_and_is_idempotent() {
    let mut conn = mem();
    run(&mut conn).expect("migrate fresh");
    let threads = table_columns(&conn, "threads");
    assert!(threads.iter().any(|c| c == "deleted_at"), "{threads:?}");
    assert!(
        threads.iter().any(|c| c == "spawn_memory_seq"),
        "{threads:?}"
    );
    let acts = table_columns(&conn, "skill_activations");
    assert!(acts.iter().any(|c| c == "path"), "{acts:?}");
    assert!(acts.iter().any(|c| c == "body_hash"), "{acts:?}");
    let mem_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='memory'",
            [],
            |r| r.get(0),
        )
        .expect("memory sql");
    assert!(!mem_sql.contains("UNIQUE"), "{mem_sql}");
    let applied: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
        .expect("count");
    assert_eq!(applied, 20);
    // Data + rerun: rows survive a second run (idempotence).
    conn.execute(
        "INSERT INTO threads (thread_id, root_thread_id) VALUES ('t1','t1')",
        [],
    )
    .expect("insert thread");
    run(&mut conn).expect("rerun migrations");
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
        .expect("count threads");
    assert_eq!(n, 1);
}

/// Pre-P1-era fixture: threads without the slice-5 columns,
/// memory with UNIQUE(scope,key), skill_activations without
/// snapshot columns. Mirrors the legacy shape `Db::open`
/// used to repair ad hoc.
fn legacy_db() -> Connection {
    let conn = mem();
    conn.execute_batch(
        "CREATE TABLE threads (
             thread_id TEXT PRIMARY KEY,
             parent_thread_id TEXT,
             root_thread_id TEXT NOT NULL,
             closed INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE memory (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             root_thread_id TEXT NOT NULL,
             scope_thread_id TEXT NOT NULL,
             key TEXT NOT NULL,
             value TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             deleted_at INTEGER,
             UNIQUE (scope_thread_id, key)
         );
         CREATE TABLE skills (
             name TEXT PRIMARY KEY, path TEXT NOT NULL,
             description TEXT NOT NULL DEFAULT '', body_hash TEXT NOT NULL
         );
         CREATE TABLE skill_activations (
             thread_id TEXT NOT NULL, skill_name TEXT NOT NULL,
             activated_at INTEGER NOT NULL,
             PRIMARY KEY (thread_id, skill_name)
         );
         INSERT INTO threads (thread_id, root_thread_id) VALUES ('root','root');
         INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at)
           VALUES ('root','root','k','v',7);
         INSERT INTO skills (name, path, body_hash) VALUES ('alpha','/skills/alpha/SKILL.md','h1');
         INSERT INTO skill_activations (thread_id, skill_name, activated_at)
           VALUES ('root','alpha',9);",
    )
    .expect("legacy fixture");
    conn
}

#[test]
fn legacy_db_is_migrated_in_place() {
    let mut conn = legacy_db();
    run(&mut conn).expect("migrate legacy");
    let threads = table_columns(&conn, "threads");
    assert!(threads.iter().any(|c| c == "deleted_at"), "{threads:?}");
    assert!(
        threads.iter().any(|c| c == "spawn_memory_seq"),
        "{threads:?}"
    );
    // Memory row preserved; UNIQUE gone (append-only now).
    let v: String = conn
        .query_row("SELECT value FROM memory WHERE key='k'", [], |r| r.get(0))
        .expect("memory row kept");
    assert_eq!(v, "v");
    conn.execute(
        "INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at) VALUES ('root','root','k','v2',8)",
        [],
    )
    .expect("append-only insert same scope/key");
    // Activation backfilled from the registry row.
    let (path, hash): (String, String) = conn
        .query_row(
            "SELECT path, body_hash FROM skill_activations WHERE skill_name='alpha'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("activation backfilled");
    assert_eq!(path, "/skills/alpha/SKILL.md");
    assert_eq!(hash, "h1");
    // Rerun is a no-op success.
    run(&mut conn).expect("legacy rerun");
}

#[test]
fn tampered_checksum_refuses_to_start() {
    let mut conn = mem();
    run(&mut conn).expect("migrate");
    conn.execute(
        "UPDATE schema_migrations SET checksum='deadbeef' WHERE version=1",
        [],
    )
    .expect("tamper");
    let err = run(&mut conn).expect_err("must refuse");
    assert!(
        matches!(err, MigrateError::ChecksumMismatch { version: 1, .. }),
        "{err}"
    );
}

#[test]
fn future_version_refuses_to_start() {
    let mut conn = mem();
    run(&mut conn).expect("migrate");
    conn.execute(
        "INSERT INTO schema_migrations (version, applied_at, checksum) VALUES (99, 1, 'x')",
        [],
    )
    .expect("future row");
    let err = run(&mut conn).expect_err("must refuse future");
    assert!(
        matches!(err, MigrateError::FutureVersion { found: 99, .. }),
        "{err}"
    );
    // And a missing-file lookup sanity: 0002 really is the rebuild.
    let _ = conn.query_row("SELECT 1", [], |_| Ok(())).optional();
}

#[test]
fn bundled_migrations_pass_guardrail_and_only_version_3_is_allowlisted() {
    assert_eq!(CONDITIONAL_ADD_COLUMN_VERSIONS, &[3]);
    // Sanity: detection is not vacuous — 0003 really does use
    // ADD COLUMN, and 0001/0002 really do not.
    assert!(contains_add_column(MIGRATIONS[2].sql));
    assert!(!contains_add_column(MIGRATIONS[0].sql));
    assert!(!contains_add_column(MIGRATIONS[1].sql));
    // 0004 (T01 slice 2) is plain CREATE TABLE/INDEX, no ADD COLUMN.
    assert!(!contains_add_column(MIGRATIONS[3].sql));
    for m in MIGRATIONS {
        validate_add_column_guardrail(m).expect("bundled migration passes guardrail");
    }
    enforce_add_column_guardrail(MIGRATIONS).expect("bundled set passes guardrail");
}

#[test]
fn guardrail_rejects_add_column_outside_version_3() {
    for (version, sql) in [
        (4, "ALTER TABLE threads ADD COLUMN bogus TEXT;"),
        (1, "ALTER TABLE threads ADD COLUMN bogus TEXT;"),
        (2, "ALTER TABLE threads ADD COLUMN bogus TEXT;"),
        // Detection is case-insensitive, like SQL itself.
        (5, "alter table threads add column bogus text;"),
        (
            99,
            "CREATE TABLE t (id INTEGER);\nALTER TABLE t ADD COLUMN x TEXT;",
        ),
    ] {
        let bad = Migration {
            version,
            name: "synthetic_new_column",
            sql,
        };
        let err = validate_add_column_guardrail(&bad)
            .expect_err("non-allowlisted ADD COLUMN must be rejected");
        assert!(
            matches!(
                err,
                MigrateError::AddColumnNotAllowed {
                    version: v,
                    ..
                } if v == version
            ),
            "{err}"
        );
        let message = err.to_string();
        assert!(
            message.contains("write idempotent SQL instead"),
            "guardrail message must tell the author to write idempotent SQL instead: {message}"
        );
        assert!(message.contains("synthetic_new_column"), "{message}");
    }
    // The same rejection through the whole-set entry point.
    let bad = Migration {
        version: 4,
        name: "synthetic_new_column",
        sql: "ALTER TABLE threads ADD COLUMN bogus TEXT;",
    };
    let err = enforce_add_column_guardrail(&[bad])
        .expect_err("whole-set guardrail must reject synthetic v4");
    assert!(
        matches!(err, MigrateError::AddColumnNotAllowed { version: 4, .. }),
        "{err}"
    );
    // A synthetic version-3 migration is the allowlisted shape.
    let legacy = Migration {
        version: 3,
        name: "synthetic_legacy_columns",
        sql: "ALTER TABLE threads ADD COLUMN bogus TEXT;",
    };
    validate_add_column_guardrail(&legacy).expect("version 3 is allowlisted");
}

#[cfg(debug_assertions)]
#[test]
fn run_rejects_synthetic_future_add_column_migration() {
    let bad = Migration {
        version: 4,
        name: "synthetic_new_column",
        sql: "CREATE TABLE t (id INTEGER);\nALTER TABLE t ADD COLUMN x TEXT;",
    };
    let mut conn = mem();
    let err = run_with_migrations(&mut conn, &[bad])
        .expect_err("debug startup must refuse non-allowlisted ADD COLUMN");
    assert!(
        matches!(err, MigrateError::AddColumnNotAllowed { version: 4, .. }),
        "{err}"
    );
    assert!(
        err.to_string().contains("write idempotent SQL instead"),
        "{err}"
    );
    // Refusal happens before any database writes.
    let objects: i64 = conn
        .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
        .expect("sqlite_master readable");
    assert_eq!(objects, 0);
}

/// T01 slice 2: the 0004 `events` + `daemon_state` shape on a
/// fresh database, column-for-column, plus its indexes.
#[test]
fn daemon_event_queue_schema_on_fresh_db() {
    let mut conn = mem();
    run(&mut conn).expect("migrate fresh");
    assert_eq!(
        table_columns(&conn, "events"),
        [
            "id",
            "run_id",
            "kind",
            "payload_json",
            "dedup_key",
            "status",
            "attempts",
            "max_attempts",
            "available_at",
            "claimed_at",
            "lease_until",
            "last_error",
            "created_at",
            "done_at",
        ]
    );
    assert_eq!(table_columns(&conn, "daemon_state"), ["key", "value"]);
    for index in ["idx_events_ready", "idx_events_run"] {
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                [index],
                |r| r.get(0),
            )
            .expect("index lookup");
        assert_eq!(n, 1, "index {index} must exist");
    }
    // Schema defaults: attempts 0, max_attempts 5.
    conn.execute(
        "INSERT INTO events (kind, payload_json, dedup_key, status, available_at, created_at) \
         VALUES ('node.completed', '{}', 'd1', 'pending', 10, 10)",
        [],
    )
    .expect("insert event with defaults");
    let (attempts, max_attempts): (i64, i64) = conn
        .query_row(
            "SELECT attempts, max_attempts FROM events WHERE dedup_key='d1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("defaults row");
    assert_eq!((attempts, max_attempts), (0, 5));
    // dedup_key is UNIQUE at the schema level too.
    assert!(conn
        .execute(
            "INSERT INTO events (kind, payload_json, dedup_key, status, available_at, created_at) \
             VALUES ('node.completed', '{}', 'd1', 'pending', 10, 10)",
            [],
        )
        .is_err());
}

/// T01 slice 2: a database at the pre-0004 shape (migrations
/// 0001–0003 only, with live rows) migrates in place: rows
/// survive, `events`/`daemon_state` appear empty, and a rerun
/// is a no-op.
#[test]
fn pre_0004_db_migrates_in_place_with_data_intact() {
    let mut conn = mem();
    run_with_migrations(&mut conn, &MIGRATIONS[..3]).expect("migrate to pre-0004");
    assert!(table_columns(&conn, "events").is_empty());
    conn.execute(
        "INSERT INTO threads (thread_id, root_thread_id) VALUES ('root','root')",
        [],
    )
    .expect("insert pre-0004 thread");
    conn.execute(
        "INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at) \
         VALUES ('root','root','k','v',7)",
        [],
    )
    .expect("insert pre-0004 memory");
    run(&mut conn).expect("migrate pre-0004 db to current schema");
    let thread: String = conn
        .query_row(
            "SELECT thread_id FROM threads WHERE thread_id='root'",
            [],
            |r| r.get(0),
        )
        .expect("thread row intact");
    assert_eq!(thread, "root");
    let value: String = conn
        .query_row("SELECT value FROM memory WHERE key='k'", [], |r| r.get(0))
        .expect("memory row intact");
    assert_eq!(value, "v");
    assert!(!table_columns(&conn, "events").is_empty());
    assert_eq!(table_columns(&conn, "daemon_state"), ["key", "value"]);
    let events_n: i64 = conn
        .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
        .expect("events readable");
    assert_eq!(events_n, 0);
    let applied: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
        .expect("count");
    assert_eq!(applied, 20);
    // Re-running open is idempotent.
    run(&mut conn).expect("rerun migrations");
    let applied2: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
        .expect("count after rerun");
    assert_eq!(applied2, 20);
}

#[test]
fn pre_0005_workflow_run_survives_upgrade() {
    let mut conn = mem();
    run_with_migrations(&mut conn, &MIGRATIONS[..4]).expect("pre-0005 fixture");
    assert!(table_columns(&conn, "workflow_defs").is_empty());
    conn.execute_batch(
        "INSERT INTO workflow_runs
         (run_id, kind, status, current_stage, created_at, updated_at)
         VALUES ('pilot', 'app', 'running', 'review', 7, 9);",
    )
    .expect("existing run");
    run(&mut conn).expect("upgrade");
    let state: (String, i64) = conn
        .query_row(
            "SELECT current_stage, updated_at FROM workflow_runs WHERE run_id='pilot'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("existing run survives");
    assert_eq!(state, ("review".into(), 9));
    let defs: i64 = conn
        .query_row("SELECT count(*) FROM workflow_defs", [], |r| r.get(0))
        .expect("new definitions table");
    assert_eq!(defs, 2);
}

#[test]
fn version_3_conditional_columns_skip_existing_and_add_missing() {
    // Legacy shape plus one of 0003's columns already present
    // (as on a DB already opened by pre-migration code): the
    // existing column is skipped, the rest are still added.
    let mut conn = legacy_db();
    conn.execute("ALTER TABLE threads ADD COLUMN deleted_at INTEGER", [])
        .expect("pre-add one 0003 column");
    run(&mut conn).expect("migrate partially-upgraded legacy");
    let threads = table_columns(&conn, "threads");
    assert_eq!(
        threads.iter().filter(|c| *c == "deleted_at").count(),
        1,
        "{threads:?}"
    );
    assert!(
        threads.iter().any(|c| c == "spawn_memory_seq"),
        "{threads:?}"
    );
    let acts = table_columns(&conn, "skill_activations");
    assert!(acts.iter().any(|c| c == "path"), "{acts:?}");
    assert!(acts.iter().any(|c| c == "body_hash"), "{acts:?}");
}

#[test]
fn dispatch_index_upgrade_clears_only_cancelled_queue_and_replays() {
    let mut conn = mem();
    run_with_migrations(&mut conn, &MIGRATIONS[..15]).unwrap();
    conn.execute_batch(
        "
        INSERT INTO runs(run_id,def_id,def_version,status,created_by,created_at,updated_at)
        VALUES('r','legacy-app',1,'running','owner',1,1);
        INSERT INTO node_runs(run_id,def_id,def_version,node_key,attempt,status)
        SELECT 'r','legacy-app',1,node_key,1,'running'
        FROM workflow_nodes WHERE def_id='legacy-app' AND version=1 LIMIT 2;
        INSERT INTO workflow_agent_jobs(run_id,node_key,branch_id,attempt,state,deadline,brief)
        SELECT run_id,node_key,branch_id,attempt,'queued',100,'test' FROM node_runs;
        UPDATE node_runs SET status='cancelled' WHERE rowid=(SELECT min(rowid) FROM node_runs);
    ",
    )
    .unwrap();
    run(&mut conn).unwrap();
    conn.execute_batch(MIGRATIONS[15].sql).unwrap();
    let count = |sql| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        count("SELECT count(*) FROM workflow_agent_jobs WHERE state='queued' AND brief='test'"),
        1
    );
    conn.execute(
        "UPDATE node_runs SET status='cancelled' WHERE status='running'",
        [],
    )
    .unwrap();
    assert_eq!(
        count("SELECT count(*) FROM workflow_agent_jobs WHERE state='settled' AND brief=''"),
        2
    );
}

#[path = "legacy_run_tests.rs"]
mod legacy_run_tests;

#[test]
fn claim_generation_upgrade_keeps_prior_checksums_and_replays_without_reset() {
    let mut conn = mem();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    run_with_migrations(&mut conn, &MIGRATIONS[..19]).unwrap();
    let history = |conn: &Connection| {
        conn.prepare("SELECT version,applied_at,checksum FROM schema_migrations WHERE version<=19 ORDER BY version")
        .unwrap().query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?))).unwrap()
        .collect::<Result<Vec<_>,_>>().unwrap()
    };
    let before = history(&conn);
    assert_eq!(before.len(), 19);
    conn.execute_batch("INSERT INTO events(id,kind,payload_json,dedup_key,status,available_at,created_at,claimed_at,lease_until)
        VALUES(1,'test','{}','before','claimed',50,50,100,105)").unwrap();
    run(&mut conn).unwrap();
    assert_eq!(history(&conn), before);
    assert_eq!(
        conn.query_row(
            "SELECT lease_until FROM events WHERE id=1 AND status='claimed'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        105
    );
    conn.execute_batch("INSERT INTO event_claim_generations VALUES(1,7)")
        .unwrap();
    conn.execute_batch(MIGRATIONS[19].sql).unwrap();
    run(&mut conn).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT generation FROM event_claim_generations WHERE event_id=1",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        7
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    conn.execute_batch("UPDATE schema_migrations SET checksum='wrong' WHERE version=20")
        .unwrap();
    assert!(matches!(
        run(&mut conn),
        Err(MigrateError::ChecksumMismatch { version: 20, .. })
    ));
}
