use super::*;

fn verify(db: &Db, id: i64, status: &str, count: i64) {
    assert_eq!(db.get_event(id).unwrap().unwrap().status, status);
    let row = db.get_event(id).unwrap().unwrap();
    assert_eq!(row.attempts, 0);
    if status == EVENT_STATUS_CLAIMED {
        assert_eq!(
            (row.claimed_at, row.lease_until, row.done_at),
            (Some(100), Some(110), None)
        );
    } else {
        assert_eq!(
            (row.claimed_at, row.lease_until, row.done_at),
            (None, None, Some(102))
        );
    }
    assert_eq!(event_count(db), 1);
    let conn = db.lock().unwrap();
    let effects: i64 = conn
        .query_row("SELECT count(*) FROM effects", [], |row| row.get(0))
        .unwrap();
    assert_eq!(effects, count);
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    assert!(!conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap());
}

#[test]
fn storage_faults_preserve_claim_and_atomic_effect() {
    let (dir, db) = open_test_db();
    let path = dir.path().join("t.db");
    let event = new_test_event("durable", 100);
    let id = enqueue_inserted(&db, &event);
    let rows = db.claim_batch(1, 100, 10).unwrap();
    assert_eq!(rows[0].id, id);
    let receipt = rows[0].claim();
    {
        let conn = db.lock().unwrap();
        // Bound this connection alone. Force allocation after changing the
        // row so SQLite must roll the whole completion statement back.
        conn.execute_batch(
            "CREATE TABLE effects(payload BLOB);
            CREATE TRIGGER record_effect AFTER UPDATE OF status ON events
            WHEN NEW.status='done' BEGIN
              INSERT INTO effects VALUES(zeroblob(1048576));
            END;",
        )
        .unwrap();
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        let limit: i64 = conn
            .query_row(&format!("PRAGMA max_page_count={pages}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(limit, pages);
    }
    let err = db.complete_event(receipt, 101).unwrap_err();
    assert_eq!(
        err.to_string(),
        "sqlite store: database operation failed (disk full)"
    );
    verify(&db, id, EVENT_STATUS_CLAIMED, 0);
    drop(db);

    let conn =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let err = conn
        .execute("UPDATE events SET status='done' WHERE id=?1", [id])
        .unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(rusqlite::ErrorCode::ReadOnly));
    assert_eq!(
        SqliteStoreError::from(err).to_string(),
        "sqlite store: database operation failed (read-only database)"
    );
    let readonly = Db::open(&path).unwrap();
    *readonly.lock().unwrap() = conn;
    let err = readonly.complete_event(receipt, 101).unwrap_err();
    assert_eq!(
        err.to_string(),
        "sqlite store: database operation failed (read-only database)"
    );
    verify(&readonly, id, EVENT_STATUS_CLAIMED, 0);
    drop(readonly);

    let db = Db::open(&path).unwrap();
    verify(&db, id, EVENT_STATUS_CLAIMED, 0);
    assert!(db.complete_event(receipt, 102).unwrap());
    verify(&db, id, EVENT_STATUS_DONE, 1);
    drop(db);

    let db = Db::open(&path).unwrap();
    assert!(!db.complete_event(receipt, 103).unwrap());
    assert!(matches!(
        db.enqueue_event(&event).unwrap(),
        EnqueueResult::Duplicate
    ));
    verify(&db, id, EVENT_STATUS_DONE, 1);
}

#[test]
fn deferred_commit_failure_rolls_back_completion_and_effect_across_reopens() {
    let (dir, db) = open_test_db();
    let path = dir.path().join("t.db");
    let id = enqueue_inserted(&db, &new_test_event("commit", 100));
    let rows = db.claim_batch(1, 100, 10).unwrap();
    assert_eq!(rows[0].id, id);
    let receipt = rows[0].claim();
    {
        let mut conn = db.lock().unwrap();
        conn.execute_batch(
            "CREATE TABLE parents(id INTEGER PRIMARY KEY);
             CREATE TABLE effects(parent INTEGER REFERENCES parents(id)
                 DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER on_completion AFTER UPDATE OF status ON events
             WHEN NEW.status='done' BEGIN INSERT INTO effects VALUES(1); END;",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        assert_eq!(tx.execute(
            "UPDATE events SET status='done', done_at=102, claimed_at=NULL, lease_until=NULL WHERE id=?1",
            [id],
        ).unwrap(), 1);
        assert_eq!(
            tx.query_row("SELECT count(*) FROM effects", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        let err = tx.commit().unwrap_err();
        assert_eq!(
            err.sqlite_error().unwrap().extended_code,
            rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
        );
        assert!(conn.is_autocommit());
    }
    verify(&db, id, EVENT_STATUS_CLAIMED, 0);
    drop(db);
    let db = Db::open(&path).unwrap();
    verify(&db, id, EVENT_STATUS_CLAIMED, 0);
    db.lock()
        .unwrap()
        .execute("INSERT INTO parents VALUES(1)", [])
        .unwrap();
    assert!(db.complete_event(receipt, 102).unwrap());
    drop(db);
    for _ in 0..2 {
        let db = Db::open(&path).unwrap();
        assert!(!db.complete_event(receipt, 103).unwrap());
        verify(&db, id, EVENT_STATUS_DONE, 1);
    }
}
