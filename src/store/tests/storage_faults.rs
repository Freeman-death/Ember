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
}

#[test]
fn storage_faults_preserve_claim_and_atomic_effect() {
    let (dir, db) = open_test_db();
    let path = dir.path().join("t.db");
    let event = new_test_event("durable", 100);
    let id = enqueue_inserted(&db, &event);
    assert_eq!(db.claim_batch(1, 100, 10).unwrap()[0].id, id);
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
    let err = db.complete_event(id, 101).unwrap_err();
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
    let err = readonly.complete_event(id, 101).unwrap_err();
    assert_eq!(
        err.to_string(),
        "sqlite store: database operation failed (read-only database)"
    );
    verify(&readonly, id, EVENT_STATUS_CLAIMED, 0);
    drop(readonly);

    let db = Db::open(&path).unwrap();
    verify(&db, id, EVENT_STATUS_CLAIMED, 0);
    assert!(db.complete_event(id, 102).unwrap());
    verify(&db, id, EVENT_STATUS_DONE, 1);
    drop(db);

    let db = Db::open(&path).unwrap();
    assert!(!db.complete_event(id, 103).unwrap());
    assert!(matches!(
        db.enqueue_event(&event).unwrap(),
        EnqueueResult::Duplicate
    ));
    verify(&db, id, EVENT_STATUS_DONE, 1);
}
