use super::{run_with_migrations, MIGRATIONS};
use crate::store::{workflow_defs::WorkflowDefinitionSnapshot, Db};
use crate::workflow::canonical::canonical_checksum;
use crate::workflow::def::{EndOutcome, NodeConfig, NodeKind, VersionStatus};
use crate::workflow::validate::{validate, RoleCatalog};
use rusqlite::Connection;
use std::path::Path;

const SEED_VERSION: i64 = 8;

struct EmptyRoles;
impl RoleCatalog for EmptyRoles {
    fn contains_role(&self, _: &str) -> bool {
        false
    }
}

#[test]
fn legacy_app_seed_matches_stage_order() {
    let temp = tempfile::tempdir().unwrap();
    let db = Db::open(&temp.path().join("ember.db")).unwrap();
    let snapshot = db.load_workflow_definition("legacy-app", 1).unwrap();
    assert_legacy_seed(&snapshot, "app");
}

#[test]
fn legacy_service_seed_matches_stage_order() {
    let temp = tempfile::tempdir().unwrap();
    let db = Db::open(&temp.path().join("ember.db")).unwrap();
    let snapshot = db.load_workflow_definition("legacy-service", 1).unwrap();
    assert_legacy_seed(&snapshot, "service");
}

#[test]
fn legacy_seeds_upgrade_a_pre_seed_database_and_replay_is_a_no_op() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("ember.db");
    let conn = pre_seed_database(&path);
    drop(conn);

    let db = Db::open(&path).unwrap();
    let app = db.load_workflow_definition("legacy-app", 1).unwrap();
    let service = db.load_workflow_definition("legacy-service", 1).unwrap();
    assert_legacy_seed(&app, "app");
    assert_legacy_seed(&service, "service");
    drop(db);

    // Exercise SQL replay directly as well as the normal migration ledger:
    // a second Db::open by itself would only prove that the ledger skips it.
    let conn = Connection::open(&path).unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    let seed = MIGRATIONS
        .iter()
        .find(|migration| migration.version == SEED_VERSION)
        .unwrap();
    conn.execute_batch(seed.sql).unwrap();
    let temporary_tables: i64 = conn
        .query_row("SELECT COUNT(*) FROM sqlite_temp_master", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(temporary_tables, 0);
    drop(conn);

    let db = Db::open(&path).unwrap();
    assert_eq!(db.load_workflow_definition("legacy-app", 1).unwrap(), app);
    assert_eq!(
        db.load_workflow_definition("legacy-service", 1).unwrap(),
        service
    );
    assert_eq!(db.list_workflow_def_versions().unwrap().len(), 2);
}

#[test]
fn legacy_seed_conflicts_preserve_existing_headers_and_graphs() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("ember.db");
    let conn = pre_seed_database(&path);
    conn.execute_batch(
        r#"INSERT INTO workflow_defs (def_id, name, description, created_at)
         VALUES ('legacy-app', 'User App', 'Keep header only', 12),
                ('legacy-service', 'User Service', 'Keep all versions', 13);
         INSERT INTO workflow_def_versions (def_id, version, status, created_at, settings_json)
         VALUES ('legacy-service', 4, 'draft', 14, '{"custom":true}');
         INSERT INTO workflow_nodes (def_id, version, node_key, kind, label)
         VALUES ('legacy-service', 4, 'mine', 'start', 'Original'),
                ('legacy-service', 4, 'their-end', 'end', 'Unchanged');
         INSERT INTO workflow_edges (def_id, version, edge_id, from_node, to_node)
         VALUES ('legacy-service', 4, 'custom-edge', 'mine', 'their-end');"#,
    )
    .unwrap();
    drop(conn);

    let db = Db::open(&path).unwrap();
    let app = db.get_workflow_def("legacy-app").unwrap().unwrap();
    assert_eq!(
        (&*app.name, &*app.description, app.created_at),
        ("User App", "Keep header only", 12)
    );
    assert!(db
        .get_workflow_def_version("legacy-app", 1)
        .unwrap()
        .is_none());
    let service = db.get_workflow_def("legacy-service").unwrap().unwrap();
    assert_eq!(
        (&*service.name, &*service.description, service.created_at),
        ("User Service", "Keep all versions", 13)
    );
    assert!(db
        .get_workflow_def_version("legacy-service", 1)
        .unwrap()
        .is_none());
    let version = db
        .get_workflow_def_version("legacy-service", 4)
        .unwrap()
        .unwrap();
    assert_eq!(version.settings_json, r#"{"custom":true}"#);
    assert_eq!(version.created_at, 14);
    let nodes = db.list_workflow_nodes("legacy-service", 4).unwrap();
    assert_eq!(
        nodes
            .iter()
            .map(|node| node.label.as_str())
            .collect::<Vec<_>>(),
        ["Original", "Unchanged"]
    );
    let edges = db.list_workflow_edges("legacy-service", 4).unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].edge_id, "custom-edge");
    assert_eq!(db.list_workflow_def_versions().unwrap().len(), 1);
}

#[test]
fn one_legacy_id_conflict_does_not_skip_the_other_seed() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("ember.db");
    let conn = pre_seed_database(&path);
    conn.execute(
        "INSERT INTO workflow_defs (def_id, name, created_at) VALUES ('legacy-service', 'User Service', 10)",
        [],
    ).unwrap();
    drop(conn);

    let db = Db::open(&path).unwrap();
    assert_legacy_seed(
        &db.load_workflow_definition("legacy-app", 1).unwrap(),
        "app",
    );
    assert_eq!(
        db.get_workflow_def("legacy-service").unwrap().unwrap().name,
        "User Service"
    );
    assert!(db
        .get_workflow_def_version("legacy-service", 1)
        .unwrap()
        .is_none());
}

fn pre_seed_database(path: &Path) -> Connection {
    let mut conn = Connection::open(path).unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    let prior = MIGRATIONS
        .iter()
        .position(|migration| migration.version >= SEED_VERSION)
        .unwrap_or(MIGRATIONS.len());
    run_with_migrations(&mut conn, &MIGRATIONS[..prior]).unwrap();
    conn
}

fn assert_legacy_seed(snapshot: &WorkflowDefinitionSnapshot, kind: &str) {
    assert_eq!(snapshot.version.version, 1);
    assert_eq!(snapshot.version.status, VersionStatus::Published);
    assert!(snapshot.version.published_at.is_some());
    let actual =
        canonical_checksum(&snapshot.definition, &snapshot.version, &snapshot.graph).unwrap();
    assert_eq!(
        snapshot.version.checksum.as_deref(),
        Some(actual.as_str()),
        "{kind} seed digest is {actual}"
    );
    validate(&snapshot.graph, &EmptyRoles).unwrap();

    assert!(matches!(kind, "app" | "service"));
    let stages = match kind {
        "app" => [
            "design",
            "build",
            "test",
            "review",
            "approve",
            "staging_deploy",
        ],
        _ => [
            "brief",
            "build",
            "test",
            "review",
            "approve",
            "private_preview",
        ],
    };
    assert_eq!(snapshot.graph.nodes.len(), stages.len() + 3);
    assert_eq!(snapshot.graph.edges.len(), 1 + 2 * stages.len());
    assert_eq!(node_kind(snapshot, "start"), NodeKind::Start);
    let mut cursor = route(snapshot, "start", "ok");
    for stage in stages {
        assert_eq!(cursor, stage);
        assert_eq!(node_kind(snapshot, cursor), NodeKind::Gate);
        assert_eq!(route(snapshot, cursor, "rejected"), "failed");
        cursor = route(snapshot, cursor, "approved");
    }
    assert_eq!(cursor, "succeeded");
    for (node_key, outcome) in [
        ("succeeded", EndOutcome::Succeeded),
        ("failed", EndOutcome::Failed),
    ] {
        let node = snapshot
            .graph
            .nodes
            .iter()
            .find(|node| node.node_key == node_key)
            .unwrap();
        assert!(matches!(&node.config, NodeConfig::End(config) if config.outcome == outcome));
    }
}

fn route<'a>(snapshot: &'a WorkflowDefinitionSnapshot, from: &str, port: &str) -> &'a str {
    let mut matches = snapshot
        .graph
        .edges
        .iter()
        .filter(|edge| edge.from_node == from && edge.from_port == port);
    let edge = matches.next().unwrap();
    assert!(matches.next().is_none());
    &edge.to_node
}

fn node_kind(snapshot: &WorkflowDefinitionSnapshot, key: &str) -> NodeKind {
    snapshot
        .graph
        .nodes
        .iter()
        .find(|node| node.node_key == key)
        .unwrap()
        .config
        .kind()
}

#[test]
fn legacy_creation_rejects_modified_seed_before_committing_projection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let db = Db::open(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE workflow_edges SET to_node='approve'
         WHERE def_id='legacy-app' AND version=1 AND from_node='build' AND from_port='approved'",
            []
        )
        .unwrap(),
        1
    );
    let id = uuid::Uuid::new_v4();
    assert!(crate::workflow::create_run_with_id(&db, id, "app", "tamper", "owner").is_err());
    assert!(db.get_workflow_run(&id.to_string()).unwrap().is_none());
    let projected: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE run_id=?1)",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!projected);
}
