use super::{run, run_with_migrations, MIGRATIONS};
use crate::store::{
    runs::{NodeRunStatus, RunMode, RunStatus},
    Db,
};
use rusqlite::{params, Connection};

fn fixture(path: &std::path::Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    conn
}

#[test]
fn workflow_runs_upgrade_and_replay_preserve_existing_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let mut conn = fixture(&path);
    let previous = MIGRATIONS.partition_point(|migration| migration.version < 9);
    assert_eq!(MIGRATIONS[previous - 1].version, 8);
    run_with_migrations(&mut conn, &MIGRATIONS[..previous]).unwrap();
    conn.execute(
        "INSERT INTO threads(thread_id, root_thread_id) VALUES ('previous', 'previous')",
        [],
    )
    .unwrap();

    run(&mut conn).unwrap();
    add_run(&conn, "r", "legacy-app", 1).unwrap();
    let changes = conn.total_changes();
    conn.execute_batch(MIGRATIONS[previous].sql).unwrap();
    run(&mut conn).unwrap();
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(
        conn.query_row(
            "SELECT root_thread_id FROM threads WHERE thread_id = 'previous'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "previous"
    );
    drop(conn);

    let db = Db::open(&path).unwrap();
    assert_eq!(db.get_run("r").unwrap().unwrap().def_version, 1);
    assert_eq!(db.get_run("r").unwrap().unwrap().def_id, "legacy-app");
    assert!(db.get_run("unrelated").unwrap().is_none());
}

#[test]
fn workflow_run_keys_isolate_branches_attempts_and_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let db = Db::open(&path).unwrap();
    let conn = fixture(&path);
    for run_id in ["r", "other"] {
        add_run(&conn, run_id, "legacy-app", 1).unwrap();
    }
    for (run, branch, attempt) in [
        ("r", "left", 1),
        ("r", "left", 2),
        ("r", "right", 1),
        ("other", "left", 1),
    ] {
        add_node(&conn, run, "legacy-app", 1, "design", branch, attempt).unwrap();
    }
    assert!(add_node(&conn, "r", "legacy-app", 1, "design", "left", 1).is_err());
    for (run, branch, count) in [("r", "left", 1), ("r", "right", 2), ("other", "left", 3)] {
        add_traversal(
            &conn,
            run,
            "legacy-app",
            1,
            first_edge(&conn, "legacy-app").as_str(),
            branch,
            count,
        )
        .unwrap();
    }
    assert!(add_traversal(
        &conn,
        "r",
        "legacy-app",
        1,
        first_edge(&conn, "legacy-app").as_str(),
        "left",
        9
    )
    .is_err());
    let attempts = db.list_node_runs("r").unwrap();
    let attempts = attempts
        .iter()
        .map(|a| (a.branch_id.as_str(), a.attempt))
        .collect::<Vec<_>>();
    assert_eq!(attempts, vec![("left", 1), ("left", 2), ("right", 1)]);
    let counts = db.list_edge_traversals("r").unwrap();
    let counts = counts
        .iter()
        .map(|t| (t.branch_id.as_str(), t.count))
        .collect::<Vec<_>>();
    assert_eq!(counts, vec![("left", 1), ("right", 2)]);
}

#[test]
fn workflow_run_graph_references_cannot_escape_the_pinned_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let _db = Db::open(&path).unwrap();
    let conn = fixture(&path);
    conn.execute_batch("INSERT INTO workflow_def_versions(def_id, version, status, created_at) VALUES ('legacy-app', 2, 'published', 0);
        INSERT INTO workflow_nodes(def_id, version, node_key, kind) VALUES ('legacy-app', 2, 'v2-only', 'start');
        INSERT INTO workflow_edges(def_id, version, edge_id, from_node, to_node) VALUES ('legacy-app', 2, 'v2-edge', 'v2-only', 'v2-only');").unwrap();

    assert!(add_run(&conn, "missing", "legacy-app", 99).is_err());
    add_run(&conn, "r", "legacy-app", 1).unwrap();
    assert!(conn
        .execute("UPDATE runs SET def_version = 2 WHERE run_id = 'r'", [])
        .is_err());
    assert!(add_node(&conn, "r", "legacy-app", 2, "v2-only", "main", 1).is_err());
    assert!(add_node(&conn, "r", "legacy-app", 1, "v2-only", "main", 1).is_err());
    assert!(add_node(&conn, "r", "legacy-service", 1, "brief", "main", 1).is_err());
    assert!(add_traversal(&conn, "r", "legacy-app", 2, "v2-edge", "main", 1).is_err());
    assert!(add_traversal(&conn, "r", "legacy-app", 1, "v2-edge", "main", 1).is_err());
    add_run(&conn, "r2", "legacy-app", 2).unwrap();
    add_node(&conn, "r2", "legacy-app", 2, "v2-only", "main", 1).unwrap();
    add_traversal(&conn, "r2", "legacy-app", 2, "v2-edge", "main", 1).unwrap();
}

#[test]
fn workflow_run_state_rejects_invalid_modes_statuses_and_counters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let db = Db::open(&path).unwrap();
    let conn = fixture(&path);
    add_run(&conn, "r", "legacy-app", 1).unwrap();
    for assignment in [
        "mode = 'invalid'",
        "status = 'invalid'",
        "tokens = -1",
        "tokens = 1.5",
        "cost_usd = -1",
    ] {
        assert!(
            conn.execute(
                &format!("UPDATE runs SET {assignment} WHERE run_id = 'r'"),
                []
            )
            .is_err(),
            "{assignment}"
        );
    }
    assert!(add_node(&conn, "r", "legacy-app", 1, "design", "main", 0).is_err());
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 1).unwrap();
    assert!(conn
        .execute(
            "UPDATE node_runs SET status = 'invalid' WHERE run_id = 'r'",
            []
        )
        .is_err());
    assert!(add_traversal(
        &conn,
        "r",
        "legacy-app",
        1,
        first_edge(&conn, "legacy-app").as_str(),
        "main",
        -1
    )
    .is_err());
    let run = db.get_run("r").unwrap().unwrap();
    assert_eq!(run.cost_usd, None);
}

#[test]
fn workflow_run_reads_decode_persisted_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let db = Db::open(&path).unwrap();
    let conn = fixture(&path);
    add_run(&conn, "r", "legacy-app", 1).unwrap();
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 1).unwrap();
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 2).unwrap();

    conn.execute(
        "UPDATE runs SET mode = 'step', status = 'waiting_input', cost_usd = 0 WHERE run_id = 'r'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE node_runs SET status = 'awaiting_continue', prompt_override = 'revision', role_version = 2
         WHERE run_id = 'r' AND attempt = 2",
        [],
    )
    .unwrap();

    let run = db.get_run("r").unwrap().unwrap();
    assert_eq!(run.mode, RunMode::Step);
    assert_eq!(run.status, RunStatus::WaitingInput);
    assert_eq!(run.cost_usd, Some(0.0));

    let attempts = db.list_node_runs("r").unwrap();
    assert_eq!(attempts[0].status, NodeRunStatus::Ready);
    assert_eq!(attempts[0].prompt_override, None);
    assert_eq!(attempts[0].role_version, None);
    assert_eq!(attempts[1].status, NodeRunStatus::AwaitingContinue);
    assert_eq!(attempts[1].prompt_override.as_deref(), Some("revision"));
    assert_eq!(attempts[1].role_version, Some(2));
}

fn add_run(conn: &Connection, run: &str, def_id: &str, version: i64) -> rusqlite::Result<usize> {
    conn.execute("INSERT INTO runs(run_id, def_id, def_version, status, created_by, created_at, updated_at) VALUES (?1, ?2, ?3, 'pending', 'fixture', 1, 1)", params![run, def_id, version])
}

fn add_node(
    conn: &Connection,
    run: &str,
    def_id: &str,
    version: i64,
    node: &str,
    branch: &str,
    attempt: i64,
) -> rusqlite::Result<usize> {
    conn.execute("INSERT INTO node_runs(run_id, def_id, def_version, node_key, branch_id, attempt, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'ready')", params![run, def_id, version, node, branch, attempt])
}

fn add_traversal(
    conn: &Connection,
    run: &str,
    def_id: &str,
    version: i64,
    edge: &str,
    branch: &str,
    count: i64,
) -> rusqlite::Result<usize> {
    conn.execute("INSERT INTO edge_traversals(run_id, def_id, def_version, edge_id, branch_id, count) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![run, def_id, version, edge, branch, count])
}

fn first_edge(conn: &Connection, def_id: &str) -> String {
    conn.query_row("SELECT edge_id FROM workflow_edges WHERE def_id = ?1 AND version = 1 ORDER BY edge_id LIMIT 1", [def_id], |row| row.get(0)).unwrap()
}

const ADD_GROUP: &str = "INSERT INTO branch_groups
    (run_id, def_id, def_version, source_node, parent_branch_id, source_attempt,
     join_node, max_concurrency)
    VALUES ('r', 'legacy-app', 1, 'design', 'main', ?1, 'review', 2)";

const ADD_TOKEN: &str = "INSERT INTO branch_tokens
    (group_id, run_id, branch_id, ordinal, edge_id, target_node, input_json, status)
    VALUES (?1, ?2, ?3, ?4, 'design-approved', 'build', '42', 'pending')";

#[test]
fn workflow_branch_tokens_upgrade_and_replay_preserve_pending_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let mut conn = fixture(&path);
    let previous = MIGRATIONS.partition_point(|migration| migration.version < 10);
    assert_eq!(MIGRATIONS[previous - 1].version, 9);
    run_with_migrations(&mut conn, &MIGRATIONS[..previous]).unwrap();
    add_run(&conn, "r", "legacy-app", 1).unwrap();
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 1).unwrap();

    run(&mut conn).unwrap();
    conn.execute(ADD_GROUP, [1]).unwrap();
    let group = conn.last_insert_rowid();
    conn.execute(ADD_TOKEN, params![group, "r", "b0", 0])
        .unwrap();
    let changes = conn.total_changes();
    conn.execute_batch(MIGRATIONS[previous].sql).unwrap();
    run(&mut conn).unwrap();
    assert_eq!(conn.total_changes(), changes);
    drop(conn);

    let mut reopened = fixture(&path);
    run(&mut reopened).unwrap();
    let pending = reopened
        .query_row(
            "SELECT COUNT(*) FROM branch_tokens JOIN branch_groups USING (group_id,run_id)
             WHERE status = 'pending' AND branch_id = 'b0' AND input_json = '42'
             AND edge_id = 'design-approved' AND target_node = 'build'
             AND result IS NULL AND max_concurrency = 2",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(pending, 1);
    assert!(!reopened
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap());
}

#[test]
fn workflow_branch_groups_bind_each_traversal_to_its_run_and_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = fixture(&dir.path().join("ember.db"));
    run(&mut conn).unwrap();
    for id in ["r", "other"] {
        add_run(&conn, id, "legacy-app", 1).unwrap();
    }
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 1).unwrap();
    conn.execute(ADD_GROUP, [1]).unwrap();
    let first = conn.last_insert_rowid();
    assert!(conn.execute(ADD_GROUP, [1]).is_err());
    assert!(conn.execute(ADD_GROUP, [2]).is_err());
    for assignment in [
        "join_node = 'missing'",
        "parent_branch_id = 'missing'",
        "def_id = 'legacy-service'",
        "max_concurrency = 0",
        "max_concurrency = 1.5",
        "result = 'pending'",
    ] {
        assert!(
            conn.execute(&format!("UPDATE branch_groups SET {assignment}"), [])
                .is_err(),
            "{assignment}"
        );
    }
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 2).unwrap();
    conn.execute(ADD_GROUP, [2]).unwrap();
    let second = conn.last_insert_rowid();
    let add = |group: i64, run: &str, branch: &str, ordinal: i64| {
        conn.execute(ADD_TOKEN, params![group, run, branch, ordinal])
    };
    add(first, "r", "b0", 0).unwrap();
    assert!(add(first, "other", "different", 1).is_err());
    assert!(add(first, "r", "different", 0).is_err());
    assert!(add(second, "r", "b0", 0).is_err());
    assert!(add(second, "r", "b1", -1).is_err());
    add(second, "r", "b1", 0).unwrap();
    assert!(conn
        .execute("UPDATE branch_tokens SET target_node = NULL", [])
        .is_err());
    assert!(conn
        .execute("UPDATE branch_tokens SET status = 'unknown'", [])
        .is_err());
}

#[test]
fn workflow_controls_upgrade_and_replay_preserve_receipts_and_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let mut conn = fixture(&path);
    let previous = MIGRATIONS.partition_point(|migration| migration.version < 11);
    assert_eq!(MIGRATIONS[previous - 1].version, 10);
    run_with_migrations(&mut conn, &MIGRATIONS[..previous]).unwrap();
    add_run(&conn, "r", "legacy-app", 1).unwrap();
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 1).unwrap();
    run(&mut conn).unwrap();
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 2).unwrap();
    conn.execute_batch(
        "INSERT INTO workflow_commands(event_id,run_id,applied_at) VALUES (41,'r',8);
         INSERT INTO workflow_reruns(run_id,node_key,branch_id,attempt,predecessor_attempt)
         VALUES ('r','design','main',2,1);
         INSERT INTO workflow_holds(run_id,node_key,branch_id,attempt,reason)
         VALUES ('r','design','main',2,'rerun');",
    )
    .unwrap();
    let changes = conn.total_changes();
    conn.execute_batch(MIGRATIONS[previous].sql).unwrap();
    run(&mut conn).unwrap();
    assert_eq!(conn.total_changes(), changes);
    drop(conn);

    let mut conn = fixture(&path);
    run(&mut conn).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_commands
         JOIN workflow_reruns USING(run_id)
         JOIN workflow_holds USING(run_id,node_key,branch_id,attempt)
         WHERE event_id=41 AND applied_at=8 AND attempt=2
         AND predecessor_attempt=1 AND reason='rerun'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert!(!conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap());
}

#[test]
fn workflow_controls_bind_receipts_and_hold_reasons_to_exact_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = fixture(&dir.path().join("ember.db"));
    run(&mut conn).unwrap();
    for run_id in ["r", "other"] {
        add_run(&conn, run_id, "legacy-app", 1).unwrap();
    }
    for (branch, attempt) in [("left", 1), ("left", 2), ("right", 2)] {
        add_node(&conn, "r", "legacy-app", 1, "design", branch, attempt).unwrap();
    }
    conn.execute_batch(
        "INSERT INTO workflow_commands(event_id,run_id,applied_at) VALUES (7,'r',10);
         INSERT INTO workflow_holds(run_id,node_key,branch_id,attempt,reason)
         VALUES ('r','design','left',1,'step'), ('r','design','right',2,'breakpoint');
         INSERT INTO workflow_reruns(run_id,node_key,branch_id,attempt,predecessor_attempt)
         VALUES ('r','design','left',2,1);",
    )
    .unwrap();
    for invalid in [
        "INSERT INTO workflow_commands(event_id,run_id,applied_at) VALUES (7,'other',11)",
        "UPDATE workflow_commands SET run_id='missing'",
        "UPDATE workflow_holds SET attempt=3",
        "UPDATE workflow_holds SET reason='unknown'",
        "UPDATE workflow_holds SET run_id='other'",
        "UPDATE workflow_reruns SET attempt=3",
        "UPDATE workflow_reruns SET join_group_id=99",
        "UPDATE workflow_reruns SET branch_id='right'",
        "UPDATE workflow_reruns SET predecessor_attempt=2",
    ] {
        assert!(conn.execute(invalid, []).is_err(), "{invalid}");
    }
}

#[test]
fn role_upgrade_preserves_scopes_and_attempt_references_on_replay() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    run_with_migrations(&mut conn, &MIGRATIONS[..11]).unwrap();
    conn.execute_batch(
        "INSERT INTO thread_scopes(thread_id,root_thread_id,role,rounds,total_tokens)
         VALUES ('t','t','root',4,37);
         INSERT INTO runs(run_id,def_id,def_version,status,created_by,created_at,updated_at)
         VALUES ('r','legacy-app',1,'running','owner',1,2);
         INSERT INTO node_runs(run_id,def_id,def_version,node_key,attempt,status,role_version)
         VALUES ('r','legacy-app',1,'design',1,'succeeded',2),
                ('r','legacy-app',1,'design',2,'awaiting_continue',NULL);
         INSERT INTO branch_groups(group_id,run_id,def_id,def_version,source_node,
             parent_branch_id,source_attempt,join_node,max_concurrency)
         VALUES (7,'r','legacy-app',1,'design','main',1,'approve',2);
         INSERT INTO branch_tokens(group_id,run_id,branch_id,ordinal,edge_id,target_node,
             input_json,status)
         VALUES (7,'r','side',0,'design-approved','build','{}','pending');
         INSERT INTO workflow_reruns VALUES ('r','design','main',2,1,7);
         INSERT INTO workflow_holds VALUES ('r','design','main',2,'rerun');",
    )
    .unwrap();
    run(&mut conn).unwrap();
    let changes = conn.total_changes();
    run(&mut conn).unwrap();
    assert_eq!(conn.total_changes(), changes);
    for sql in [
        "SELECT count(*) FROM thread_scopes WHERE thread_id='t' AND role='root'
         AND rounds=4 AND total_tokens=37 AND agent_role IS NULL",
        "SELECT count(*) FROM node_runs WHERE role_version=2 AND role IS NULL
         AND model_override IS NULL AND attempt=1",
        "SELECT count(*) FROM workflow_holds h JOIN workflow_reruns r
         USING(run_id,node_key,branch_id,attempt)
         JOIN branch_groups g ON g.group_id=r.join_group_id
         JOIN branch_tokens t ON t.group_id=g.group_id
         WHERE h.reason='rerun' AND r.predecessor_attempt=1 AND t.branch_id='side'",
    ] {
        assert_eq!(conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }
    assert!(conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query([])
        .unwrap()
        .next()
        .unwrap()
        .is_none());
    assert!(conn
        .execute("UPDATE node_runs SET role='missing' WHERE attempt=1", [])
        .is_err());
}

#[test]
fn role_sql_replay_keeps_the_selected_model_and_pinned_version() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    run_with_migrations(&mut conn, &MIGRATIONS[..12]).unwrap();
    add_run(&conn, "r", "legacy-app", 1).unwrap();
    add_node(&conn, "r", "legacy-app", 1, "design", "main", 1).unwrap();
    conn.execute_batch(
        "INSERT INTO agent_roles(role,version,status,system_prompt,model,tools_json,
             permissions_json,budgets_json,created_at)
         VALUES ('writer',1,'archived','original','old','[]','{}','{}',1),
                ('writer',2,'active','new','new','[]','{}','{}',2);
         UPDATE node_runs SET role='writer',role_version=1,model_override='chosen';
         INSERT INTO thread_scopes(thread_id,role,agent_role,agent_role_version,
             run_id,node_key,branch_id,attempt)
         VALUES ('t','root','writer',1,'r','design','main',1);",
    )
    .unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute_batch(MIGRATIONS[11].sql).unwrap();
    tx.commit().unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM thread_scopes s JOIN node_runs n
             USING(run_id,node_key,branch_id,attempt)
             JOIN agent_roles a ON a.role=n.role AND a.version=n.role_version
             WHERE s.thread_id='t' AND s.agent_role=a.role AND s.agent_role_version=a.version
             AND n.model_override='chosen' AND a.version=1 AND a.status='archived'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}
