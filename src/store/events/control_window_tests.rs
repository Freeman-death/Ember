use super::*;
use crate::store::now_unix;

#[test]
fn escaped_payload_is_rejected_before_event_materialization_budget() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("events.db")).unwrap();
    let payload = serde_json::to_string(&"\"".repeat(5 * 1024 * 1024)).unwrap();
    assert!(serde_json::to_vec(&payload).unwrap().len() > 16 * 1024 * 1024);
    let event = NewEvent::new(None, "oversized", payload, "large", now_unix());
    db.enqueue_event(&event).unwrap();

    assert!(matches!(
        db.control_event_window(None, None, 200, 16 * 1024 * 1024),
        Err(SqliteStoreError::ResponseTooLarge)
    ));
}

#[test]
fn bounded_event_window_preserves_run_filter_and_follow_cursor_order() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("event-window.db")).unwrap();
    let now = now_unix();
    let mut ids = Vec::new();
    for (run_id, key) in [
        (Some("run-a"), "a1"),
        (Some("run-b"), "b1"),
        (Some("run-a"), "a2"),
    ] {
        if let EnqueueResult::Inserted(id) = db
            .enqueue_event(&NewEvent::new(
                run_id.map(str::to_owned),
                "fixture",
                "{}",
                key,
                now,
            ))
            .unwrap()
        {
            ids.push(id);
        }
    }
    assert_eq!(ids.len(), 3);

    let recent = db.control_event_window(None, None, 200, 16 * 1024).unwrap();
    assert_eq!(recent.iter().map(|event| event.id).collect::<Vec<_>>(), ids);

    let followed = db
        .control_event_window(Some("run-a"), Some(ids[0]), 200, 16 * 1024)
        .unwrap();
    assert_eq!(
        followed.iter().map(|event| event.id).collect::<Vec<_>>(),
        [ids[2]]
    );
}
