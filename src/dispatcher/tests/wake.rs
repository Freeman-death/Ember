use super::*;
#[tokio::test]
async fn idle_dispatcher_wakes_and_drains_coalesced_inserts() {
    let (_dir, db) = test_db();
    let handler = Arc::new(RecordingHandler::new(&["wake"], HandlerOutcome::Done));
    let calls = handler.calls.clone();
    let dispatcher = dispatcher_with(
        db.clone(),
        vec![handler],
        DispatcherConfig {
            poll_interval: Duration::from_secs(60),
            claim_limit: 1,
            ..DispatcherConfig::default()
        },
    );
    let (stop, rx) = watch::channel(false);
    let run = dispatcher.run(rx);
    tokio::pin!(run);
    // Poll through the initial empty tick before producing any work.
    assert!(futures_util::poll!(&mut run).is_pending());
    let ids = ["first", "second", "third"]
        .map(|key| enqueue(&db, None, "wake", key, crate::store::now_unix()));
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            _ = &mut run => panic!("unexpected shutdown"),
            () = async {
                while calls.lock().unwrap().len() < ids.len() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        stop.send(true).unwrap();
        run.await;
    })
    .await
    .expect("must finish before the fallback poll");
    assert_eq!(*calls.lock().unwrap(), ids);
}

fn workflow_db() -> (tempfile::TempDir, Db) {
    let (dir, db) = test_db();
    db.lock().unwrap().execute_batch(r#"
        INSERT INTO workflow_defs(def_id,name,created_at) VALUES ('d','d',1);
        INSERT INTO workflow_def_versions(def_id,version,status,created_at) VALUES ('d',1,'draft',1);
        INSERT INTO workflow_nodes(def_id,version,node_key,kind,config_json)
            VALUES ('d',1,'check','command','{"command":"true"}');
        INSERT INTO runs(run_id,def_id,def_version,status,created_by,created_at,updated_at)
            VALUES ('r','d',1,'running','test',1,1);
        INSERT INTO node_runs(run_id,def_id,def_version,node_key,attempt,status)
            VALUES ('r','d',1,'check',1,'running');"#).unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    (dir, db)
}

async fn assert_publication_wakes(
    db: &Db,
    kind: &'static str,
    publish: impl std::future::Future<Output = ()>,
) {
    let handler = Arc::new(RecordingHandler::new(
        &["node.completed", "node.ready"],
        HandlerOutcome::Done,
    ));
    let calls = handler.calls.clone();
    let dispatcher = dispatcher_with(
        db.clone(),
        vec![handler],
        DispatcherConfig {
            poll_interval: Duration::from_secs(60),
            ..Default::default()
        },
    );
    let (stop, rx) = watch::channel(false);
    let run = dispatcher.run_checked(rx);
    tokio::pin!(run);
    assert!(futures_util::poll!(&mut run).is_pending());
    publish.await;
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            _ = &mut run => panic!("unexpected shutdown"),
            () = async {
                while calls.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
            } => {}
        }
        stop.send(true).unwrap();
        run.await.unwrap();
    })
    .await
    .expect("publication must wake before fallback");
    let ids = calls.lock().unwrap();
    assert_eq!(ids.len(), 1);
    let row = db.get_event(ids[0]).unwrap().unwrap();
    assert_eq!(row.kind, kind);
    assert_eq!(row.status, EVENT_STATUS_DONE);
}

#[tokio::test]
async fn deferred_command_completion_wakes_idle_dispatcher() {
    let (dir, db) = workflow_db();
    let mut db = db
        .with_command_workspace(&dir.path().join("src"), dir.path())
        .unwrap();
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    db.command_slots = Some(slots.clone());
    db.enqueue_event(&NewEvent::new(
        Some("r".into()),
        "node.ready",
        r#"{"node_key":"check","branch_id":"main","attempt":1}"#,
        "ready",
        1,
    ))
    .unwrap();
    let now = crate::store::now_unix();
    let claim = db.claim_batch(1, now, 30).unwrap()[0].claim();
    assert_publication_wakes(&db, "node.completed", async {
        assert_eq!(
            db.dispatch_workflow_ready(claim, now).await.unwrap(),
            HandlerOutcome::Deferred
        );
    })
    .await;
    // The worker acknowledges the original delivery after publishing its
    // successor. Join via its slot instead of racing that acknowledgement.
    let _settled = tokio::time::timeout(Duration::from_secs(2), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        db.get_event(claim.id).unwrap().unwrap().status,
        EVENT_STATUS_DONE
    );
}

#[tokio::test]
async fn evidence_gate_reevaluation_wakes_idle_dispatcher() {
    use crate::workflow::graph;
    let key = graph::Attempt {
        run_id: "r",
        node_key: "check",
        branch_id: "main",
        attempt: 1,
    };
    for action in ["snapshot", "review", "test"] {
        let (dir, db) = workflow_db();
        let src = dir.path().join("src");
        std::fs::write(src.join("file"), "fixture").unwrap();
        let snapshot = |generation| {
            graph::snapshot(&db, key, generation, &src, &dir.path().join("data")).unwrap()
        };
        let rev = snapshot(0);
        // No pending gate yet; publication must not leave a stale permit.
        assert!(futures_util::poll!(Box::pin(db.event_ready.notified())).is_pending());
        db.lock().unwrap().execute_batch(r#"INSERT INTO events(run_id,kind,payload_json,dedup_key,status,available_at,created_at,done_at)
        VALUES('r','node.gate_requested','{"node_key":"check","branch_id":"main","attempt":1}','gate:fixture','done',1,1,1)"#).unwrap();
        assert_publication_wakes(&db, "node.ready", async {
            match action {
                "snapshot" => {
                    snapshot(rev.generation);
                }
                "review" => {
                    graph::record_review(&db, key, &rev, "reviewer", true, "ok").unwrap();
                }
                _ => {
                    graph::record_test(
                        &db,
                        key,
                        &rev,
                        &graph::TestResult {
                            command: "true",
                            exit_code: 0,
                            log_path: "test.log",
                            log_hash: &"0".repeat(64),
                        },
                    )
                    .unwrap();
                }
            }
            assert_eq!(
                db.list_events(Some("r"), 10).unwrap().last().unwrap().kind,
                "node.ready"
            );
        })
        .await;
    }
}
#[tokio::test]
async fn independent_writer_is_discovered_by_fallback_poll() {
    let (dir, db) = test_db();
    let writer = Db::open(&dir.path().join("t.db")).unwrap();
    let dispatcher = dispatcher_with(
        db.clone(),
        vec![],
        DispatcherConfig {
            poll_interval: Duration::from_millis(10),
            ..DispatcherConfig::default()
        },
    );
    let report = dispatcher.tick(crate::store::now_unix()).await.unwrap();
    assert_eq!(report.claimed, 0);
    let id = enqueue(
        &writer,
        None,
        "unknown",
        "external",
        crate::store::now_unix(),
    );
    let hint = db.event_ready.notified();
    tokio::pin!(hint);
    assert!(futures_util::poll!(&mut hint).is_pending());

    tokio::time::timeout(Duration::from_secs(2), dispatcher.wait_for_work(&report))
        .await
        .expect("fallback timer");
    dispatcher.tick(crate::store::now_unix()).await.unwrap();
    assert_eq!(
        db.get_event(id).unwrap().unwrap().status,
        EVENT_STATUS_FAILED
    );
}

#[tokio::test]
async fn shutdown_beats_simultaneous_wake() {
    for close in [true, false] {
        let (_dir, db) = test_db();
        let dispatcher = dispatcher_with(db.clone(), vec![], DispatcherConfig::default());
        let (stop, rx) = watch::channel(false);
        let run = dispatcher.run_checked(rx);
        tokio::pin!(run);
        assert!(futures_util::poll!(&mut run).is_pending());
        let id = enqueue(&db, None, "unknown", "stop", 1);
        if close {
            drop(stop);
        } else {
            stop.send(true).unwrap();
        }
        run.await.unwrap();
        assert_eq!(
            db.get_event(id).unwrap().unwrap().status,
            EVENT_STATUS_PENDING
        );
    }
}

#[tokio::test]
async fn full_failed_batch_backs_off_despite_wake_and_false_watch_update() {
    let (_dir, db) = test_db();
    db.lock().unwrap().execute_batch("CREATE TRIGGER reject_failed BEFORE UPDATE OF status ON events WHEN NEW.status='failed' BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    let dispatcher = dispatcher_with(
        db.clone(),
        vec![],
        DispatcherConfig {
            claim_limit: 1,
            poll_interval: Duration::from_millis(5),
            ..Default::default()
        },
    );
    let id = enqueue(&db, None, "unknown", "first", 1);
    let (stop, rx) = watch::channel(false);
    let run = dispatcher.run_checked(rx);
    tokio::pin!(run);
    assert!(futures_util::poll!(&mut run).is_pending());
    let next = enqueue(&db, None, "unknown", "second", 1);
    stop.send(false).unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut run)
        .await
        .is_err());
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_millis(250), run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(db.get_event(id).unwrap().unwrap().status, "claimed");
    assert_eq!(
        db.get_event(next).unwrap().unwrap().status,
        EVENT_STATUS_PENDING
    );
}

#[tokio::test]
async fn future_and_expiring_rows_use_timer_without_new_hints() {
    let (_dir, db) = test_db();
    let dispatcher = dispatcher_with(
        db.clone(),
        vec![],
        DispatcherConfig {
            poll_interval: Duration::from_millis(10),
            ..Default::default()
        },
    );
    enqueue(&db, None, "unknown", "lease", 10);
    let lease = db.claim_batch(1, 10, 5).unwrap()[0].claim();
    enqueue(&db, None, "unknown", "future", 15);
    db.event_ready.notified().await;
    let idle = dispatcher.tick(14).await.unwrap();
    assert_eq!(idle.claimed, 0);
    let wait = dispatcher.wait_for_work(&idle);
    tokio::pin!(wait);
    assert!(futures_util::poll!(&mut wait).is_pending());
    tokio::time::timeout(Duration::from_secs(2), wait)
        .await
        .unwrap();
    let due = dispatcher.tick(15).await.unwrap();
    assert_eq!((due.reclaimed, due.failed), (1, 2));
    assert!(!db.complete_event(lease, 16).unwrap());
}

#[tokio::test]
async fn paused_full_prefix_stays_idle_until_resume() {
    let (_dir, db) = test_db();
    db.set_run_paused("paused", true).unwrap();
    enqueue(&db, Some("paused"), "unknown", "pause", 10);
    assert_eq!(enqueue(&db, Some("paused"), "unknown", "pause", 10), 0);
    db.event_ready.notified().await;
    let dispatcher = dispatcher_with(
        db.clone(),
        vec![],
        DispatcherConfig {
            claim_limit: 1,
            poll_interval: Duration::from_secs(60),
            ..Default::default()
        },
    );
    let idle = dispatcher.tick(10).await.unwrap();
    assert_eq!((idle.claimed, idle.skipped_paused), (1, 1));
    let wait = dispatcher.wait_for_work(&idle);
    tokio::pin!(wait);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut wait)
        .await
        .is_err());
    db.set_run_paused("paused", false).unwrap();
    tokio::time::timeout(Duration::from_secs(2), wait)
        .await
        .unwrap();
    assert_eq!(dispatcher.tick(10).await.unwrap().failed, 1);
}

#[tokio::test]
async fn rolled_back_and_duplicate_events_do_not_wake() {
    let (_dir, db) = test_db();
    let ev = NewEvent::new(None, "test", "{}", "dedup", 1);
    db.lock().unwrap().execute_batch("CREATE TRIGGER rollback_event AFTER INSERT ON events BEGIN SELECT RAISE(ABORT,'synthetic fault'); END;").unwrap();
    assert!(db.enqueue_event(&ev).is_err());
    let hint = db.event_ready.notified();
    tokio::pin!(hint);
    assert!(futures_util::poll!(&mut hint).is_pending());
    db.lock()
        .unwrap()
        .execute_batch("DROP TRIGGER rollback_event")
        .unwrap();
    assert!(matches!(
        db.enqueue_event(&ev).unwrap(),
        EnqueueResult::Inserted(_)
    ));
    assert!(futures_util::poll!(&mut hint).is_ready());
    assert_eq!(db.enqueue_event(&ev).unwrap(), EnqueueResult::Duplicate);
    assert!(futures_util::poll!(Box::pin(db.event_ready.notified())).is_pending());
}
