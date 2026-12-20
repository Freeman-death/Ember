use super::*;

#[tokio::test]
async fn same_length_log_overwrite_cannot_certify_fake_output() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let log = root.join("runs/run1/check/1.log");
    let command = format!(
        "log='{}'; printf good; while [ ! -s \"$log\" ]; do :; done; printf fake > \"$log\"",
        log.display()
    );
    let db = running(
        root,
        json!({"command":command,"evidence":"test","timeout_secs":10}),
    )
    .await;
    graph::snapshot(&db, KEY, 0, &root.join("src"), &root.join("store")).unwrap();
    execute(&db, KEY).await;
    assert_eq!(fs::read(log).unwrap(), b"fake");
    assert_eq!(last(&db).kind, "node.failed");
    assert!(graph::current_evidence(&db, KEY, "test").unwrap().is_none());
}
