use super::*;
use ember::store::runs::WorkflowRunError;
use rusqlite::Connection;

#[tokio::test]
async fn command_recovers_after_intent_or_publication_rollback() {
    for kind in ["node.command_started", "node.completed"] {
        rollback_at(kind).await;
    }
}

async fn rollback_at(kind: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let receipt = root.join("src/receipts");
    let db = running(root, json!({"command":"echo dispatched >> receipts"})).await;
    let before = last(&db).id;
    let conn = Connection::open(root.join("db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER deny_write AFTER INSERT ON events WHEN NEW.kind='{kind}'
         BEGIN SELECT RAISE(ABORT,'transaction interrupted'); END;"
    ))
    .unwrap();
    let result = db
        .execute_workflow_node(KEY.run_id, "check", "main", 1, 7)
        .await;
    assert!(
        matches!(result, Err(WorkflowRunError::Store(_))),
        "{result:?}"
    );
    let expected = if kind == "node.command_started" {
        assert_eq!(last(&db).id, before);
        assert_eq!(
            fs::read(&receipt).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        "node.completed"
    } else {
        assert_eq!(last(&db).kind, "node.command_started");
        assert_eq!(fs::read(&receipt).unwrap(), b"dispatched\n");
        "node.failed"
    };
    assert!(!root.join("runs/run1/check/1.log").try_exists().unwrap());
    conn.execute_batch("DROP TRIGGER deny_write").unwrap();
    drop(conn);
    drop(db);

    for application in [
        WorkflowEventApplication::Applied,
        WorkflowEventApplication::Unchanged,
    ] {
        let db = open(root);
        assert_eq!(execute(&db, KEY).await, application);
        assert_eq!(last(&db).kind, expected);
        assert_eq!(fs::read(&receipt).unwrap(), b"dispatched\n");
        let conn = Connection::open(root.join("db")).unwrap();
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM events WHERE id>?1", [before], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rows, 2, "one intent and one result");
        let kinds: Vec<String> = conn
            .prepare("SELECT kind FROM events WHERE id>?1 ORDER BY id")
            .unwrap()
            .query_map([before], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(kinds, ["node.command_started", expected]);
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
    }
}
