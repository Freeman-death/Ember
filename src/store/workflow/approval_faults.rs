use super::Db;
use crate::workflow::{create_run, snapshot_artifact, status_summary};
use rusqlite::Connection;

#[test]
fn preview_grant_survives_neither_failed_insert_nor_failed_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("test.db");
    let db = Db::open(&path).unwrap();
    let run = create_run(&db, "service", "pilot", "builder").unwrap();
    let source = root.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("artifact"), "sample").unwrap();
    let rev = snapshot_artifact(&db, &run, &source, &root.join("store")).unwrap();
    let epoch = db.workflow_generation(&run).unwrap();
    let before = status_summary(&db, &run).unwrap();
    let attempt =
        |db: &Db| db.approve_workflow_action(&run, "private_preview", &rev, "operator", epoch);
    let refused = |kind: &str| {
        let err = attempt(&db).unwrap_err();
        assert!(err.to_string().contains(kind), "{err}");
        assert_eq!(status_summary(&db, &run).unwrap(), before);
        assert!(db.list_workflow_approvals(&run).unwrap().is_empty());
        assert!(db.lock().unwrap().is_autocommit());
    };

    db.lock()
        .unwrap()
        .busy_timeout(std::time::Duration::ZERO)
        .unwrap();
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    refused("database busy");
    other.execute_batch("ROLLBACK").unwrap();
    drop(other);
    locked_approval_table(&db, &path, || refused("database locked"));
    db.lock()
        .unwrap()
        .execute_batch("PRAGMA query_only=ON")
        .unwrap();
    refused("read-only database");
    {
        let conn = db.lock().unwrap();
        conn.execute_batch(
            "PRAGMA query_only=OFF;
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent_marker(id INTEGER PRIMARY KEY);
             CREATE TABLE deferred_marker(id INTEGER REFERENCES parent_marker(id)
                DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_commit AFTER UPDATE ON workflow_runs
             BEGIN INSERT INTO deferred_marker VALUES(1); END;",
        )
        .unwrap();
    }
    refused("constraint violation");
    exhaust_on_update(&db);
    refused("disk full");
    drop(db);

    let db = Db::open(&path).unwrap();
    assert_eq!(status_summary(&db, &run).unwrap(), before);
    db.lock()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_full")
        .unwrap();
    attempt(&db).unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.list_workflow_approvals(&run).unwrap().len(), 1);
    let conn = db.lock().unwrap();
    assert!(!conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap());
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(result, "ok");
}

fn exhaust_on_update(db: &Db) {
    let conn = db.lock().unwrap();
    conn.execute_batch(
        "DROP TRIGGER fail_commit;
             CREATE TABLE payload(data BLOB);
             CREATE TRIGGER fail_full AFTER UPDATE ON workflow_runs
             BEGIN INSERT INTO payload VALUES(zeroblob(1048576)); END;",
    )
    .unwrap();
    let pages: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    let limit: i64 = conn
        .query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| r.get(0))
        .unwrap();
    assert_eq!(limit, pages);
}

// A table read lock in a shared cache returns SQLITE_LOCKED, distinct
// from the file-level SQLITE_BUSY on two independent writer connections.
fn locked_approval_table(db: &Db, path: &std::path::Path, check: impl FnOnce()) {
    use rusqlite::OpenFlags;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_SHARED_CACHE;
    let shared = Connection::open_with_flags(path, flags).unwrap();
    let original = std::mem::replace(&mut *db.lock().unwrap(), shared);
    let reader = Connection::open_with_flags(path, flags).unwrap();
    reader
        .execute_batch("BEGIN; SELECT * FROM workflow_approvals;")
        .unwrap();
    check();
    reader.execute_batch("ROLLBACK;").unwrap();
    *db.lock().unwrap() = original;
}
