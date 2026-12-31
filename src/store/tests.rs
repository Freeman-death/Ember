use super::*;
// Imports previously satisfied via the parent module's glob
// (moved verbatim in the T00 Q5 split; wiring only).
use infinity_agent_core::message::InfinityMessage;
use infinity_agent_core::traits::{ConversationStore as _, SpawnContext, StateStore as _};
use infinity_agent_core::ThreadId;
use rusqlite::params;

#[tokio::test]
async fn sqlite_store_roundtrip_and_ledger() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Db::open(&dir.path().join("t.db")).expect("open");
    let conv = SqliteConversationStore::new(db.clone());
    let state = SqliteStateStore(db.clone());
    let tid = ThreadId::from("thread-1".to_string());
    conv.ensure_root_thread(&tid).await.expect("ensure");
    assert!(conv.thread_exists(&tid).await.expect("exists"));
    let m1 = InfinityMessage::from_message(infinity_provider_protocol::Message::user("hello"));
    conv.append_messages(&tid, vec![(m1, "d1".into())])
        .await
        .expect("append");
    let hist = conv
        .load_history_up_to(&tid, None, None)
        .await
        .expect("load");
    assert_eq!(hist.len(), 1);
    let sliced = conv
        .load_history_up_to(&tid, Some(0), Some(0))
        .await
        .expect("slice");
    assert!(sliced.is_empty());
    state
        .add_processed_message_ids(&tid, vec!["d1".into()])
        .await
        .expect("processed");
    let ids = state.get_processed_ids(&tid).await.expect("get ids");
    assert!(ids.contains("d1"));

    let job = JobRecord {
        thread_id: "thread-1".into(),
        tool_call_id: "call-1".into(),
        provider_call_id: None,
        name: "run_delayed_job".into(),
        args_json: "{}".into(),
        status: "dispatched".into(),
        result_text: None,
        error_text: None,
        created_at: now_unix(),
        updated_at: now_unix(),
        delivered_at: None,
        worker_pid: None,
        executions: 0,
        label: "proof".into(),
        seconds: 1,
    };
    assert!(db.insert_job(&job).expect("insert"));
    assert!(!db.insert_job(&job).expect("insert dup"));
    assert!(db
        .mark_job_running("thread-1", "call-1", 4242)
        .expect("running"));
    assert!(!db
        .mark_job_running("thread-1", "call-1", 4242)
        .expect("running again"));
    db.complete_job("thread-1", "call-1", "done")
        .expect("complete");
    let pending = db.pending_jobs_for_thread("thread-1").expect("pending");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].executions, 1);
    db.mark_job_delivered("thread-1", "call-1")
        .expect("delivered");
    assert!(db
        .pending_jobs_for_thread("thread-1")
        .expect("pending2")
        .is_empty());
}

fn open_test_db() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Db::open(&dir.path().join("t.db")).expect("open");
    (dir, db)
}

#[test]
fn db_open_enforces_workflow_edge_destination_fk() {
    let (_dir, db) = open_test_db();
    let conn = db.lock().expect("store connection");
    conn.execute_batch(
        "INSERT INTO workflow_defs (def_id, name, created_at) VALUES ('pilot', 'Pilot', 10);
         INSERT INTO workflow_def_versions (def_id, version, status, created_at)
             VALUES ('pilot', 1, 'draft', 11);
         INSERT INTO workflow_nodes (def_id, version, node_key, kind)
             VALUES ('pilot', 1, 'start', 'start');",
    )
    .expect("valid source node and version");
    let err = conn
        .execute(
            "INSERT INTO workflow_edges (def_id, version, edge_id, from_node, to_node)
                 VALUES ('pilot', 1, 'go', 'start', 'missing')",
            [],
        )
        .expect_err("missing destination");
    assert_eq!(
        err.sqlite_error()
            .expect("SQLite constraint error")
            .extended_code,
        rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
    );
}

async fn spawn_child(
    conv: &SqliteConversationStore,
    parent: &str,
    call_id: &str,
) -> Result<ThreadId, SqliteStoreError> {
    let parent_id = ThreadId::from(parent.to_string());
    let tool_call_id = rap_protocol::ToolCallId::from(call_id.to_string());
    conv.spawn_thread(&parent_id, &tool_call_id, false, SpawnContext::Fresh)
        .await
}

async fn ensure_root(conv: &SqliteConversationStore, root: &str) {
    let root_id = ThreadId::from(root.to_string());
    conv.ensure_root_thread(&root_id)
        .await
        .expect("ensure root");
}

#[tokio::test]
async fn depth_guard_rejects_grandchild_at_max_depth_1() {
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::with_limits(db.clone(), 1, 4);
    ensure_root(&conv, "root-depth").await;
    let child = spawn_child(&conv, "root-depth", "call-child")
        .await
        .expect("child at depth 1");
    assert_eq!(
        conv.get_ancestor_chain(&child).await.expect("chain").len(),
        1
    );
    let scope = db
        .thread_scope(child.as_str())
        .expect("scope")
        .expect("scope row");
    assert_eq!(scope.depth, 1);
    let err = spawn_child(&conv, child.as_str(), "call-grandchild")
        .await
        .expect_err("grandchild rejected");
    assert!(err.to_string().contains("depth limit"), "{err}");
    assert!(err.to_string().contains("max_depth=1"), "{err}");
}

#[tokio::test]
async fn concurrency_guard_blocks_second_child_until_first_closed() {
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::with_limits(db.clone(), 1, 1);
    ensure_root(&conv, "root-conc").await;
    let first = spawn_child(&conv, "root-conc", "call-first")
        .await
        .expect("first child");
    let err = spawn_child(&conv, "root-conc", "call-second")
        .await
        .expect_err("second child rejected");
    assert!(err.to_string().contains("concurrency limit"), "{err}");
    assert!(err.to_string().contains("max_concurrent=1"), "{err}");
    assert!(db
        .close_thread_if_open(first.as_str())
        .expect("close first"));
    let second = spawn_child(&conv, "root-conc", "call-second")
        .await
        .expect("second child after first closed");
    assert_eq!(
        db.open_children_of_root("root-conc")
            .expect("open children"),
        vec![second.as_str().to_string()]
    );
}

#[tokio::test]
async fn scope_row_created_on_spawn_and_bump_tool_calls_increments() {
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::new(db.clone());
    ensure_root(&conv, "root-scope").await;
    assert_eq!(db.thread_parent("root-scope").expect("root parent"), None);
    assert!(!db.is_worker_thread("root-scope").expect("root worker"));
    assert!(!db.is_worker_thread("unknown").expect("unknown worker"));
    let child = spawn_child(&conv, "root-scope", "call-scope")
        .await
        .expect("child");
    let scope = db
        .thread_scope(child.as_str())
        .expect("scope")
        .expect("scope row after spawn");
    assert_eq!(scope.thread_id, child.as_str());
    assert_eq!(scope.parent_thread_id.as_deref(), Some("root-scope"));
    assert_eq!(scope.root_thread_id.as_deref(), Some("root-scope"));
    assert_eq!(scope.role, "worker");
    assert_eq!(scope.depth, 1);
    assert_eq!(scope.rounds, 0);
    assert_eq!(scope.total_tokens, 0);
    assert_eq!(scope.tool_calls, 0);
    assert!(scope.spawned_at > 0);
    assert_eq!(scope.stopped_reason, None);
    assert_eq!(
        db.thread_parent(child.as_str()).expect("child parent"),
        Some("root-scope".to_string())
    );
    assert!(db.is_worker_thread(child.as_str()).expect("child worker"));
    assert_eq!(db.bump_tool_calls(child.as_str()).expect("bump 1"), 1);
    assert_eq!(db.bump_tool_calls(child.as_str()).expect("bump 2"), 2);
    db.add_child_usage(child.as_str(), 2, 150).expect("usage");
    let scope = db
        .thread_scope(child.as_str())
        .expect("scope")
        .expect("scope row after bumps");
    assert_eq!(scope.tool_calls, 2);
    assert_eq!(scope.rounds, 2);
    assert_eq!(scope.total_tokens, 150);
    // bump_tool_calls creates a minimal worker scope for a pre-ledger thread.
    ensure_root(&conv, "legacy-root").await;
    assert_eq!(db.thread_scope("legacy-root").expect("legacy scope"), None);
    assert_eq!(db.bump_tool_calls("legacy-root").expect("legacy bump"), 1);
    let legacy = db
        .thread_scope("legacy-root")
        .expect("legacy scope")
        .expect("legacy scope created");
    assert_eq!(legacy.role, "worker");
    assert_eq!(legacy.depth, 0);
    assert_eq!(legacy.tool_calls, 1);
}

#[tokio::test]
async fn close_thread_if_open_flips_exactly_once() {
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::new(db.clone());
    ensure_root(&conv, "root-close").await;
    let child = spawn_child(&conv, "root-close", "call-close")
        .await
        .expect("child");
    assert!(db
        .close_thread_if_open(child.as_str())
        .expect("first close"));
    assert!(!db
        .close_thread_if_open(child.as_str())
        .expect("second close"));
    assert!(!db.close_thread_if_open("unknown").expect("unknown close"));
    assert!(conv.is_thread_closed(&child).await.expect("is closed"));
}

#[tokio::test]
async fn record_stop_is_first_wins() {
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::new(db.clone());
    ensure_root(&conv, "root-stop").await;
    let child = spawn_child(&conv, "root-stop", "call-stop")
        .await
        .expect("child");
    assert!(db
        .record_stop(child.as_str(), "budget exceeded")
        .expect("record stop"));
    assert!(!db
        .record_stop(child.as_str(), "other reason")
        .expect("record stop again"));
    let scope = db
        .thread_scope(child.as_str())
        .expect("scope")
        .expect("scope row");
    assert_eq!(scope.stopped_reason.as_deref(), Some("budget exceeded"));
}

#[tokio::test]
async fn mark_compaction_flips_scope_role() {
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::new(db.clone());
    ensure_root(&conv, "root-compact").await;
    let child = spawn_child(&conv, "root-compact", "call-compact")
        .await
        .expect("child");
    conv.mark_thread_as_compaction(&child)
        .await
        .expect("mark compaction");
    let scope = db
        .thread_scope(child.as_str())
        .expect("scope")
        .expect("scope row");
    assert_eq!(scope.role, "compaction");
}

fn usage_row(
    model: &str,
    input: u64,
    output: u64,
    cached: u64,
    reasoning: Option<u64>,
    cost: Option<f64>,
    created_at: f64,
) -> NewMessageUsage {
    NewMessageUsage {
        model: model.into(),
        input_tokens: Some(input),
        output_tokens: Some(output),
        cache_read_tokens: Some(cached),
        cache_write_tokens: None,
        reasoning_tokens: reasoning,
        cost_usd: cost,
        created_at,
    }
}

#[test]
fn usage_aggregates_per_thread_model_and_day() {
    let (_dir, db) = open_test_db();
    let day1 = 86400.0 * 20_000.0 + 3600.0;
    let day2 = day1 + 86400.0;
    db.record_usage(
        "thread-a",
        0,
        &usage_row("m/1", 100, 40, 10, Some(7), Some(0.5), day1),
    )
    .expect("row1");
    db.record_usage(
        "thread-a",
        1,
        &usage_row("m/1", 200, 60, 20, None, None, day1),
    )
    .expect("row2");
    db.record_usage(
        "thread-b",
        0,
        &usage_row("m/2", 50, 25, 0, Some(3), Some(0.25), day2),
    )
    .expect("row3");

    let total = db.usage_totals().expect("totals");
    assert_eq!(total.api_calls, 3);
    assert_eq!(total.input_tokens, 350);
    assert_eq!(total.output_tokens, 125);
    assert_eq!(total.cache_read_tokens, 30);
    assert_eq!(total.reasoning_tokens, 10);
    assert_eq!(total.cost_usd, Some(0.75));

    let a = db.usage_for_thread("thread-a").expect("thread a");
    assert_eq!(a.api_calls, 2);
    assert_eq!(a.input_tokens, 300);
    assert_eq!(a.cost_usd, Some(0.5));
    let none = db.usage_for_thread("thread-unknown").expect("unknown");
    assert_eq!(none.api_calls, 0);
    assert_eq!(none.cost_usd, None);

    let by_model = db.usage_by_model().expect("by model");
    assert_eq!(by_model.len(), 2);
    assert_eq!(by_model[0].model, "m/1");
    assert_eq!(by_model[0].api_calls, 2);
    assert_eq!(by_model[0].sessions, 1);
    assert_eq!(by_model[0].input_tokens, 300);
    assert_eq!(by_model[0].cache_read_tokens, 30);
    assert_eq!(by_model[0].reasoning_tokens, 7);
    assert_eq!(by_model[1].model, "m/2");
    assert_eq!(by_model[1].sessions, 1);
    assert_eq!(by_model[1].cost_usd, Some(0.25));

    let days = db.usage_by_day(day1).expect("by day");
    assert_eq!(days.len(), 2);
    assert_eq!(days[0].day, (day1 / 86400.0) as i64);
    assert_eq!(days[0].api_calls, 2);
    assert_eq!(days[0].input_tokens, 300);
    assert_eq!(days[0].sessions, 1);
    assert_eq!(days[1].day, (day1 / 86400.0) as i64 + 1);
    assert_eq!(days[1].input_tokens, 50);
    assert_eq!(days[1].sessions, 1);
}

#[tokio::test]
async fn prechange_db_opens_with_rows_intact_and_zero_usage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("old.db");
    {
        let conn = Connection::open(&path).expect("raw open");
        conn.execute_batch(
            "CREATE TABLE threads (
                thread_id TEXT PRIMARY KEY,
                parent_thread_id TEXT,
                root_thread_id TEXT NOT NULL,
                spawn_message_order INTEGER,
                spawn_tool_call_id TEXT,
                closed INTEGER NOT NULL DEFAULT 0,
                is_subscription INTEGER NOT NULL DEFAULT 0,
                is_compaction INTEGER NOT NULL DEFAULT 0,
                fresh_context INTEGER NOT NULL DEFAULT 0,
                deleted_at INTEGER,
                spawn_memory_seq INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE messages (
                thread_id TEXT NOT NULL,
                ord INTEGER NOT NULL,
                dedup_id TEXT NOT NULL,
                message_json TEXT NOT NULL,
                PRIMARY KEY (thread_id, ord)
            );",
        )
        .expect("old schema");
        conn.execute(
            "INSERT INTO threads (thread_id, root_thread_id) VALUES ('legacy', 'legacy')",
            [],
        )
        .expect("old thread");
        let msg = InfinityMessage::from_message(infinity_provider_protocol::Message::user(
            "legacy hello",
        ));
        let json = serde_json::to_string(&msg).expect("json");
        conn.execute(
            "INSERT INTO messages (thread_id, ord, dedup_id, message_json) VALUES ('legacy',0,'d0',?1)",
            params![json],
        )
        .expect("old message");
    }
    let db = Db::open(&path).expect("migrated open");
    let conv = SqliteConversationStore::new(db.clone());
    let tid = ThreadId::from("legacy".to_string());
    let hist = conv
        .load_history_up_to(&tid, None, None)
        .await
        .expect("load legacy");
    assert_eq!(hist.len(), 1);
    let totals = db.usage_totals().expect("totals");
    assert_eq!(totals.api_calls, 0);
    assert_eq!(totals.input_tokens, 0);
    assert!(db.usage_by_model().expect("by model").is_empty());
}

#[tokio::test]
async fn append_persists_queued_usage_with_assistant_only() {
    use infinity_provider_protocol::message::{AssistantContent, Text};
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::new(db.clone());
    let tid = ThreadId::from("thread-link".to_string());
    conv.ensure_root_thread(&tid).await.expect("ensure");
    db.queue_pending_usage(
        "thread-link",
        usage_row("m/1", 10, 5, 2, Some(1), None, now_unix() as f64),
    );
    let user = InfinityMessage::from_message(infinity_provider_protocol::Message::user("hi"));
    conv.append_messages(&tid, vec![(user, "d-user".into())])
        .await
        .expect("append user");
    assert_eq!(
        db.usage_totals().expect("totals").api_calls,
        0,
        "user rows never consume usage"
    );
    let assistant = InfinityMessage::Assistant {
        content: AssistantContent::Text(Text {
            text: "reply".into(),
        }),
    };
    conv.append_messages(&tid, vec![(assistant, "d-asst".into())])
        .await
        .expect("append assistant");
    let totals = db.usage_totals().expect("totals");
    assert_eq!(totals.api_calls, 1);
    assert_eq!(totals.input_tokens, 10);
    assert_eq!(totals.reasoning_tokens, 1);
    let conn = db.conn.lock().expect("lock");
    let ord: i64 = conn
        .query_row(
            "SELECT ord FROM message_usage WHERE thread_id='thread-link'",
            [],
            |r| r.get(0),
        )
        .expect("ord row");
    assert_eq!(ord, 1);
    drop(conn);

    assert!(db.purge_thread_scope("thread-link").expect("purge"));
    assert_eq!(db.usage_totals().expect("totals").api_calls, 0);
}

fn pending_len(db: &Db, thread_id: &str) -> usize {
    db.pending_usage
        .lock()
        .expect("pending lock")
        .get(thread_id)
        .map(|q| q.len())
        .unwrap_or(0)
}

fn assistant_reply(text: &str) -> InfinityMessage {
    use infinity_provider_protocol::message::{AssistantContent, Text};
    InfinityMessage::Assistant {
        content: AssistantContent::Text(Text { text: text.into() }),
    }
}

#[tokio::test]
async fn failed_append_preserves_pending_usage_for_retry() {
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::new(db.clone());
    let tid = ThreadId::from("thread-retry".to_string());
    conv.ensure_root_thread(&tid).await.expect("ensure");
    db.queue_pending_usage(
        "thread-retry",
        usage_row("m/1", 10, 5, 2, Some(1), None, now_unix() as f64),
    );
    // Injected failure: every messages insert aborts.
    {
        let conn = db.conn.lock().expect("lock");
        conn.execute_batch(
            "CREATE TRIGGER fail_messages BEFORE INSERT ON messages \
             BEGIN SELECT RAISE(ABORT, 'injected append failure'); END;",
        )
        .expect("trigger");
    }
    let err = conv
        .append_messages(&tid, vec![(assistant_reply("reply"), "d-asst".into())])
        .await;
    assert!(err.is_err(), "append must fail under injected trigger");
    assert_eq!(
        pending_len(&db, "thread-retry"),
        1,
        "failed append must not consume pending usage"
    );
    assert_eq!(db.usage_totals().expect("totals").api_calls, 0);
    {
        let conn = db.conn.lock().expect("lock");
        conn.execute_batch("DROP TRIGGER fail_messages;")
            .expect("drop trigger");
    }
    // Retry pairs the same queued entry with the retried message.
    conv.append_messages(&tid, vec![(assistant_reply("reply"), "d-asst".into())])
        .await
        .expect("retry append");
    assert_eq!(pending_len(&db, "thread-retry"), 0);
    let totals = db.usage_totals().expect("totals");
    assert_eq!(totals.api_calls, 1);
    assert_eq!(totals.input_tokens, 10);
}

#[tokio::test]
async fn usage_insert_failure_does_not_lose_message() {
    let (_dir, db) = open_test_db();
    let conv = SqliteConversationStore::new(db.clone());
    let tid = ThreadId::from("thread-usage-fail".to_string());
    conv.ensure_root_thread(&tid).await.expect("ensure");
    db.queue_pending_usage(
        "thread-usage-fail",
        usage_row("m/1", 10, 5, 2, Some(1), None, now_unix() as f64),
    );
    // Injected failure: every message_usage insert aborts (RAISE(ABORT)
    // errors even under INSERT OR IGNORE).
    {
        let conn = db.conn.lock().expect("lock");
        conn.execute_batch(
            "CREATE TRIGGER fail_usage BEFORE INSERT ON message_usage \
             BEGIN SELECT RAISE(ABORT, 'injected usage failure'); END;",
        )
        .expect("trigger");
    }
    conv.append_messages(&tid, vec![(assistant_reply("reply"), "d-asst".into())])
        .await
        .expect("message append must succeed despite usage failure");
    {
        let conn = db.conn.lock().expect("lock");
        let messages: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE thread_id='thread-usage-fail'",
                [],
                |r| r.get(0),
            )
            .expect("count messages");
        assert_eq!(messages, 1, "message must survive usage insert failure");
    }
    assert_eq!(db.usage_totals().expect("totals").api_calls, 0);
    assert_eq!(
        pending_len(&db, "thread-usage-fail"),
        0,
        "failed usage entry is dropped so later pairings stay aligned"
    );
}

#[test]
fn pending_usage_queue_is_bounded() {
    let (_dir, db) = open_test_db();
    for _ in 0..(MAX_PENDING_USAGE_PER_THREAD + 5) {
        db.queue_pending_usage(
            "thread-cap",
            usage_row("m/1", 1, 1, 0, None, None, now_unix() as f64),
        );
    }
    assert_eq!(pending_len(&db, "thread-cap"), MAX_PENDING_USAGE_PER_THREAD);
}

#[test]
fn record_usage_partial_fields_stay_null() {
    let (_dir, db) = open_test_db();
    let mut u = usage_row("m/1", 10, 5, 2, Some(1), None, now_unix() as f64);
    u.output_tokens = None;
    u.cache_read_tokens = None;
    u.reasoning_tokens = None;
    db.record_usage("thread-nulls", 0, &u).expect("record");
    type PartialRow = (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<f64>,
    );
    let conn = db.conn.lock().expect("lock");
    let row: PartialRow = conn
        .query_row(
            "SELECT input_tokens, output_tokens, cache_read_tokens, reasoning_tokens, cost_usd \
             FROM message_usage WHERE thread_id='thread-nulls'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .expect("row");
    assert_eq!(row.0, Some(10));
    assert_eq!(row.1, None, "unreported output must persist as NULL");
    assert_eq!(row.2, None, "unreported cache_read must persist as NULL");
    assert_eq!(row.3, None, "unreported reasoning must persist as NULL");
    assert_eq!(row.4, None);
}

// ---- T01 slice 2: durable event queue store ----

fn new_test_event(dedup_key: &str, now: i64) -> NewEvent {
    NewEvent::new(Some("run-1".into()), "node.completed", "{}", dedup_key, now)
}

fn event_count(db: &Db) -> i64 {
    let conn = db.conn.lock().expect("lock");
    conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
        .expect("count events")
}

fn enqueue_inserted(db: &Db, ev: &NewEvent) -> i64 {
    let result = db.enqueue_event(ev).expect("enqueue");
    assert!(
        matches!(result, EnqueueResult::Inserted(_)),
        "expected Inserted for {}",
        ev.dedup_key
    );
    match result {
        EnqueueResult::Inserted(id) => id,
        // Unreachable: the assert above fails the test first.
        EnqueueResult::Duplicate => 0,
    }
}

#[test]
fn event_enqueue_dedups_by_key_including_after_claim() {
    let (_dir, db) = open_test_db();
    let ev = new_test_event("dup-1", 100);
    let id = enqueue_inserted(&db, &ev);
    assert_eq!(
        db.enqueue_event(&ev).expect("dup"),
        EnqueueResult::Duplicate
    );
    assert_eq!(event_count(&db), 1);
    // Defaults on the stored row.
    let row = db.get_event(id).expect("get").expect("row");
    assert_eq!(row.status, EVENT_STATUS_PENDING);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.max_attempts, DEFAULT_EVENT_MAX_ATTEMPTS);
    assert_eq!(row.available_at, 100);
    assert_eq!(row.created_at, 100);
    assert_eq!(row.run_id.as_deref(), Some("run-1"));
    // Even after the event is claimed, the same dedup_key is a duplicate.
    let claimed = db.claim_batch(10, 100, 300).expect("claim");
    assert_eq!(claimed.len(), 1);
    assert_eq!(
        db.enqueue_event(&ev).expect("dup after claim"),
        EnqueueResult::Duplicate
    );
    assert_eq!(event_count(&db), 1);
    // Explicit available_at/max_attempts overrides land on the row.
    let mut later = new_test_event("dup-2", 100);
    later.available_at = Some(123);
    later.max_attempts = Some(2);
    let id2 = enqueue_inserted(&db, &later);
    let row2 = db.get_event(id2).expect("get2").expect("row2");
    assert_eq!(row2.available_at, 123);
    assert_eq!(row2.max_attempts, 2);
}

fn new_test_webhook_event(tenant: &str, dedup_key: &str, now: i64) -> NewEvent {
    NewEvent::new(
        None,
        WEBHOOK_CALLBACK_KIND,
        format!(r#"{{"tenant":"{tenant}","source":"callback","payload":{{}}}}"#),
        dedup_key,
        now,
    )
}

fn enqueue_webhook_inserted(db: &Db, event: &NewEvent) -> i64 {
    let id = match db.enqueue_webhook_event(event).expect("enqueue webhook") {
        WebhookEnqueueResult::Inserted(id) => Some(id),
        WebhookEnqueueResult::Duplicate | WebhookEnqueueResult::Conflict => None,
    };
    id.expect("expected a new webhook event")
}

#[test]
fn event_enqueue_uses_configured_max_attempts() {
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "store::tests::event_max_attempts_child",
            "--ignored",
        ])
        .env("EMBER_EVENT_MAX_ATTEMPTS", "3")
        .output()
        .expect("run event enqueue test in a subprocess");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{stderr}"
    );
}

#[test]
#[ignore = "run by event_enqueue_uses_configured_max_attempts with an isolated environment"]
fn event_max_attempts_child() {
    let (_dir, db) = open_test_db();

    let mut event = new_test_event("configured-event", 100);
    let id = enqueue_inserted(&db, &event);
    let mut webhook = new_test_webhook_event("staging", "configured-webhook", 100);
    let webhook_id = enqueue_webhook_inserted(&db, &webhook);
    for id in [id, webhook_id] {
        assert_eq!(
            db.get_event(id)
                .expect("get event")
                .expect("row")
                .max_attempts,
            3
        );
    }

    event.max_attempts = Some(2);
    webhook.max_attempts = Some(2);
    assert_eq!(
        db.enqueue_event(&event).expect("replay"),
        EnqueueResult::Duplicate
    );
    assert_eq!(
        db.enqueue_webhook_event(&webhook).expect("replay webhook"),
        WebhookEnqueueResult::Duplicate
    );
    for id in [id, webhook_id] {
        assert_eq!(
            db.get_event(id)
                .expect("get event")
                .expect("row")
                .max_attempts,
            3
        );
    }

    event.dedup_key = "explicit-event".into();
    webhook.dedup_key = "explicit-webhook".into();
    let explicit_id = enqueue_inserted(&db, &event);
    let explicit_webhook_id = enqueue_webhook_inserted(&db, &webhook);
    for id in [explicit_id, explicit_webhook_id] {
        assert_eq!(
            db.get_event(id)
                .expect("get event")
                .expect("row")
                .max_attempts,
            2
        );
    }
    assert_eq!(event_count(&db), 4);
}

#[tokio::test]
async fn webhook_wakes_only_for_a_new_committed_row() {
    let (_dir, db) = open_test_db();
    let ev = new_test_webhook_event("staging", "cb-1", 100);
    let hint = db.event_ready.notified();
    tokio::pin!(hint);
    assert!(futures_util::poll!(&mut hint).is_pending());
    db.clone().enqueue_webhook_event(&ev).unwrap();
    assert!(futures_util::poll!(&mut hint).is_ready());
    assert_eq!(event_count(&db), 1);

    let next = db.event_ready.notified();
    tokio::pin!(next);
    db.enqueue_webhook_event(&ev).unwrap();
    db.enqueue_webhook_event(&new_test_webhook_event("other", "cb-1", 100))
        .unwrap();
    assert!(futures_util::poll!(&mut next).is_pending());
}

#[test]
fn event_webhook_enqueue_distinguishes_duplicate_and_cross_tenant_conflict() {
    let (_dir, db) = open_test_db();
    let ev = new_test_webhook_event("staging", "cb-1", 100);
    assert!(matches!(
        db.enqueue_webhook_event(&ev).expect("insert"),
        WebhookEnqueueResult::Inserted(_)
    ));
    // Same key + same tenant: duplicate, still one row.
    assert_eq!(
        db.enqueue_webhook_event(&ev).expect("dup"),
        WebhookEnqueueResult::Duplicate
    );
    assert_eq!(event_count(&db), 1);
    // Same key under another tenant: conflict, original row kept.
    let other = new_test_webhook_event("production", "cb-1", 101);
    assert_eq!(
        db.enqueue_webhook_event(&other).expect("conflict"),
        WebhookEnqueueResult::Conflict
    );
    assert_eq!(event_count(&db), 1);
    // A payload with no tenant string is a contract error.
    let mut no_tenant = new_test_webhook_event("staging", "cb-2", 102);
    no_tenant.payload_json = "{}".to_string();
    assert!(db.enqueue_webhook_event(&no_tenant).is_err());
    assert_eq!(event_count(&db), 1);
    // Listing helpers see only webhook kinds.
    assert!(matches!(
        db.enqueue_webhook_event(&new_test_webhook_event("staging", "cb-3", 103))
            .expect("second"),
        WebhookEnqueueResult::Inserted(_)
    ));
    assert_eq!(db.count_webhook_events().expect("count"), 2);
    assert_eq!(
        db.webhook_dedup_keys(1000).expect("keys"),
        vec!["cb-1".to_string(), "cb-3".to_string()]
    );
}

#[test]
fn event_claim_only_due_pending_respects_limit_and_stamps_lease() {
    let (_dir, db) = open_test_db();
    let a = new_test_event("a", 100);
    let id_a = enqueue_inserted(&db, &a);
    let mut b = new_test_event("b", 100);
    b.available_at = Some(90);
    let id_b = enqueue_inserted(&db, &b);
    let mut c = new_test_event("c", 100);
    c.available_at = Some(200);
    let id_c = enqueue_inserted(&db, &c);
    let d = new_test_event("d", 100);
    let id_d = enqueue_inserted(&db, &d);
    // LIMIT 2 at now=150: due rows ordered by (available_at, id): b(90), a(100).
    let claimed = db.claim_batch(2, 150, 300).expect("claim");
    let ids: Vec<i64> = claimed.iter().map(|e| e.id).collect();
    assert_eq!(ids, [id_b, id_a]);
    for ev in &claimed {
        assert_eq!(ev.status, EVENT_STATUS_CLAIMED);
        assert_eq!(ev.claimed_at, Some(150));
        assert_eq!(ev.lease_until, Some(450));
        assert_eq!(ev.attempts, 0, "claim does not count an attempt");
    }
    // Second claim takes only the remaining due row, never re-returns claimed/future.
    let claimed2 = db.claim_batch(10, 150, 300).expect("claim2");
    let ids2: Vec<i64> = claimed2.iter().map(|e| e.id).collect();
    assert_eq!(ids2, [id_d]);
    assert!(db.claim_batch(0, 150, 300).expect("claim0").is_empty());
    assert!(db
        .claim_batch(10, 199, 300)
        .expect("claim future")
        .is_empty());
    // The future row becomes claimable exactly at its available_at.
    let claimed3 = db.claim_batch(10, 200, 300).expect("claim at due");
    assert_eq!(claimed3.len(), 1);
    assert_eq!(claimed3[0].id, id_c);
}

#[test]
fn event_concurrent_claims_never_return_same_event() {
    let (_dir, db) = open_test_db();
    for i in 0..20 {
        enqueue_inserted(&db, &new_test_event(&format!("conc-{i}"), 100));
    }
    let mut handles = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        handles.push(std::thread::spawn(move || {
            db.claim_batch(10, 100, 300)
                .expect("concurrent claim")
                .into_iter()
                .map(|e| e.id)
                .collect::<Vec<i64>>()
        }));
    }
    let mut all: Vec<i64> = handles
        .into_iter()
        .flat_map(|h| h.join().expect("claim thread"))
        .collect();
    all.sort_unstable();
    assert_eq!(
        all,
        (1..=20).collect::<Vec<i64>>(),
        "claims must be disjoint and complete"
    );
    assert!(db
        .claim_batch(10, 100, 300)
        .expect("third claim")
        .is_empty());
}

#[test]
fn event_lease_expiry_reclaimed_exactly_once_and_reclaimable() {
    let (_dir, db) = open_test_db();
    let id1 = enqueue_inserted(&db, &new_test_event("lease-1", 100));
    let claimed = db.claim_batch(10, 100, 10).expect("claim1"); // lease_until 110
    assert_eq!(claimed[0].id, id1);
    let id2 = enqueue_inserted(&db, &new_test_event("lease-2", 105));
    let claimed2 = db.claim_batch(10, 105, 100).expect("claim2"); // lease_until 205
    assert_eq!(claimed2[0].id, id2);
    // Unexpired leases are untouched.
    assert_eq!(db.reclaim_expired_leases(109).expect("reclaim early"), 0);
    assert_eq!(
        db.get_event(id1).expect("get1").expect("row1").status,
        EVENT_STATUS_CLAIMED
    );
    // At lease_until the first lease has expired: reclaimed exactly once.
    assert_eq!(
        db.reclaim_expired_leases(110).expect("reclaim at expiry"),
        1
    );
    let row1 = db.get_event(id1).expect("get1").expect("row1");
    assert_eq!(row1.status, EVENT_STATUS_PENDING);
    assert_eq!(row1.claimed_at, None);
    assert_eq!(row1.lease_until, None);
    assert_eq!(row1.attempts, 0, "expiry is not a handler failure");
    assert_eq!(db.reclaim_expired_leases(110).expect("reclaim again"), 0);
    let row2 = db.get_event(id2).expect("get2").expect("row2");
    assert_eq!(
        row2.status, EVENT_STATUS_CLAIMED,
        "unexpired lease untouched"
    );
    assert_eq!(row2.lease_until, Some(205));
    // Reclaimed row is claimable again; the still-leased row is not returned.
    let again = db.claim_batch(10, 110, 30).expect("reclaim claim");
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].id, id1);
    // The re-claimed row's new lease expires at 140, the second at 205.
    assert_eq!(
        db.reclaim_expired_leases(139).expect("reclaim before 140"),
        0
    );
    assert_eq!(db.reclaim_expired_leases(140).expect("reclaim at 140"), 1);
    assert_eq!(
        db.reclaim_expired_leases(204).expect("reclaim before 205"),
        0
    );
    assert_eq!(db.reclaim_expired_leases(205).expect("reclaim at 205"), 1);
    assert_eq!(
        db.reclaim_expired_leases(205)
            .expect("reclaim at 205 again"),
        0
    );
}

#[test]
fn event_retry_records_outcome_and_dead_letters_at_max_attempts() {
    let (_dir, db) = open_test_db();
    let mut ev = new_test_event("retry-1", 100);
    ev.max_attempts = Some(2);
    let id = enqueue_inserted(&db, &ev);
    let pending = db.get_event(id).unwrap().unwrap().claim();
    // Transitions out of pending are no-ops until the event is claimed.
    assert!(!db
        .retry_event(pending, "early", 500)
        .expect("retry pending"));
    assert!(!db.complete_event(pending, 500).expect("complete pending"));
    assert!(!db.fail_event(pending, "early").expect("fail pending"));
    let row = db.get_event(id).expect("get").expect("row");
    assert_eq!(row.status, EVENT_STATUS_PENDING);
    assert_eq!(row.attempts, 0);

    let first = db.claim_batch(10, 100, 300).expect("claim");
    assert!(db
        .retry_event(first[0].claim(), "boom-1", 500)
        .expect("retry1"));
    let row = db.get_event(id).expect("get").expect("row");
    assert_eq!(row.status, EVENT_STATUS_PENDING);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.last_error.as_deref(), Some("boom-1"));
    assert_eq!(row.available_at, 500);
    assert_eq!(row.claimed_at, None);
    assert_eq!(row.lease_until, None);
    assert!(db
        .claim_batch(10, 499, 300)
        .expect("claim early")
        .is_empty());
    let reclaimed = db.claim_batch(10, 500, 300).expect("claim at retry time");
    assert_eq!(reclaimed.len(), 1);

    assert!(db
        .retry_event(reclaimed[0].claim(), "boom-2", 999)
        .expect("retry2"));
    let row = db.get_event(id).expect("get").expect("row");
    assert_eq!(row.status, EVENT_STATUS_DEAD);
    assert_eq!(row.attempts, 2);
    assert_eq!(row.last_error.as_deref(), Some("boom-2"));
    assert_eq!(
        row.available_at, 500,
        "dead transition leaves available_at unchanged"
    );
    // Dead is terminal: never claimed, no further transitions.
    assert!(db
        .claim_batch(10, 10_000, 300)
        .expect("claim dead")
        .is_empty());
    assert!(!db
        .retry_event(reclaimed[0].claim(), "again", 10_000)
        .expect("retry dead"));
    assert!(!db
        .complete_event(reclaimed[0].claim(), 10_000)
        .expect("complete dead"));
    assert!(!db
        .fail_event(reclaimed[0].claim(), "again")
        .expect("fail dead"));
}

#[test]
fn event_complete_and_fail_transitions_are_claimed_only() {
    let (_dir, db) = open_test_db();
    let done_id = enqueue_inserted(&db, &new_test_event("done-1", 100));
    let fail_id = enqueue_inserted(&db, &new_test_event("fail-1", 100));
    let claimed = db.claim_batch(10, 100, 300).expect("claim");
    assert_eq!(claimed.len(), 2);

    assert!(db
        .complete_event(claimed[0].claim(), 777)
        .expect("complete"));
    let row = db.get_event(done_id).expect("get done").expect("row");
    assert_eq!(row.status, EVENT_STATUS_DONE);
    assert_eq!(row.done_at, Some(777));
    assert_eq!(row.claimed_at, None);
    assert_eq!(row.lease_until, None);
    assert!(!db
        .complete_event(claimed[0].claim(), 778)
        .expect("complete again"));

    assert!(db
        .fail_event(claimed[1].claim(), "permanent")
        .expect("fail"));
    let row = db.get_event(fail_id).expect("get fail").expect("row");
    assert_eq!(row.status, EVENT_STATUS_FAILED);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.last_error.as_deref(), Some("permanent"));
    assert_eq!(row.done_at, None);
    assert!(!db
        .fail_event(claimed[1].claim(), "again")
        .expect("fail again"));
    assert!(!db
        .retry_event(claimed[1].claim(), "again", 1000)
        .expect("retry failed"));

    assert!(db
        .claim_batch(10, 10_000, 300)
        .expect("claim terminal")
        .is_empty());
    assert_eq!(db.get_event(9999).expect("get unknown"), None);
}

#[test]
fn event_backoff_and_setting_helpers() {
    assert_eq!(event_retry_backoff_secs(-3), 5);
    assert_eq!(event_retry_backoff_secs(0), 5);
    assert_eq!(event_retry_backoff_secs(1), 10);
    assert_eq!(event_retry_backoff_secs(2), 20);
    assert_eq!(event_retry_backoff_secs(3), 40);
    assert_eq!(event_retry_backoff_secs(4), 80);
    assert_eq!(event_retry_backoff_secs(5), 160);
    assert_eq!(event_retry_backoff_secs(6), 320);
    assert_eq!(event_retry_backoff_secs(7), 600);
    assert_eq!(event_retry_backoff_secs(100), 600);
    assert_eq!(event_retry_available_at(1_000, 1), 1_010);
    assert_eq!(event_retry_available_at(1_000, 7), 1_600);

    assert_eq!(event_lease_secs_setting(None), 300);
    assert_eq!(event_lease_secs_setting(Some("42")), 42);
    assert_eq!(event_lease_secs_setting(Some(" 7 ")), 7);
    assert_eq!(event_lease_secs_setting(Some("0")), 300);
    assert_eq!(event_lease_secs_setting(Some("-1")), 300);
    assert_eq!(event_lease_secs_setting(Some("abc")), 300);
    assert_eq!(event_lease_secs_setting(Some("")), 300);

    assert_eq!(event_max_attempts_setting(None), 5);
    assert_eq!(event_max_attempts_setting(Some("2")), 2);
    assert_eq!(event_max_attempts_setting(Some("0")), 5);
    assert_eq!(event_max_attempts_setting(Some("-3")), 5);
    assert_eq!(event_max_attempts_setting(Some("nope")), 5);
}

#[test]
fn daemon_state_roundtrip_upserts() {
    let (_dir, db) = open_test_db();
    assert_eq!(db.get_daemon_state("global_paused").expect("get"), None);
    db.set_daemon_state("global_paused", "1").expect("set");
    assert_eq!(
        db.get_daemon_state("global_paused")
            .expect("get")
            .as_deref(),
        Some("1")
    );
    db.set_daemon_state("global_paused", "0")
        .expect("overwrite");
    assert_eq!(
        db.get_daemon_state("global_paused")
            .expect("get")
            .as_deref(),
        Some("0")
    );
    db.set_daemon_state("instance_pid", "4242")
        .expect("set pid");
    assert_eq!(
        db.get_daemon_state("instance_pid")
            .expect("get pid")
            .as_deref(),
        Some("4242")
    );
}

#[test]
fn event_release_claimed_returns_row_untouched_and_reclaimable() {
    let (_dir, db) = open_test_db();
    let mut ev = new_test_event("release-1", 100);
    ev.available_at = Some(90);
    let id = enqueue_inserted(&db, &ev);
    assert!(!db
        .release_claimed_event(db.get_event(id).unwrap().unwrap().claim())
        .expect("release pending"));
    let first = db.claim_batch(10, 100, 300).expect("claim");
    assert!(db
        .release_claimed_event(first[0].claim())
        .expect("release claimed"));
    let row = db.get_event(id).expect("get").expect("row");
    assert_eq!(row.status, EVENT_STATUS_PENDING);
    assert_eq!(row.attempts, 0, "release is not an attempt");
    assert_eq!(
        row.available_at, 90,
        "release leaves available_at unchanged"
    );
    assert_eq!(row.claimed_at, None);
    assert_eq!(row.lease_until, None);
    assert!(!db
        .release_claimed_event(first[0].claim())
        .expect("release again"));
    // Immediately re-claimable.
    let claimed = db.claim_batch(10, 100, 300).expect("reclaim");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, id);
}

#[test]
fn event_pause_flags_default_off_and_are_per_run() {
    let (_dir, db) = open_test_db();
    assert!(!db.is_global_paused().expect("global default"));
    assert!(!db.is_run_paused("run-9").expect("run default"));
    db.set_global_paused(true).expect("pause global");
    assert!(db.is_global_paused().expect("global paused"));
    assert_eq!(
        db.get_daemon_state("global_paused")
            .expect("raw global")
            .as_deref(),
        Some("1")
    );
    db.set_run_paused("run-9", true).expect("pause run-9");
    assert!(db.is_run_paused("run-9").expect("run-9 paused"));
    assert!(!db.is_run_paused("run-10").expect("run-10 untouched"));
    assert_eq!(
        db.get_daemon_state("run_paused:run-9")
            .expect("raw run flag")
            .as_deref(),
        Some("1")
    );
    db.set_run_paused("run-9", false).expect("resume run-9");
    assert!(!db.is_run_paused("run-9").expect("run-9 resumed"));
    db.set_global_paused(false).expect("resume global");
    assert!(!db.is_global_paused().expect("global resumed"));
}

#[test]
fn newest_event_window_is_scoped_before_limit_and_follow_pages_forward() {
    let (_dir, db) = open_test_db();
    let tail = |run, limit| {
        db.list_events(run, limit)
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect::<Vec<_>>()
    };
    assert!(tail(None, 2).is_empty());
    for i in 1..=5 {
        let mut event = new_test_event(&format!("tail{i}"), 100);
        event.run_id = Some(if i % 2 == 1 { "a" } else { "b" }.into());
        enqueue_inserted(&db, &event);
    }
    assert!(tail(None, 0).is_empty());
    assert_eq!(tail(None, 5), [1, 2, 3, 4, 5]);
    assert_eq!(tail(None, 4), [2, 3, 4, 5]);
    assert_eq!(tail(Some("a"), 2), [3, 5]);
    assert_eq!(tail(Some("b"), 2), [2, 4]);
    let mut ids = Vec::new();
    for _ in 0..3 {
        let page = db
            .list_events_after(None, ids.last().copied().unwrap_or(0), 2)
            .unwrap();
        ids.extend(page.into_iter().map(|e| e.id));
    }
    assert_eq!(ids, [1, 2, 3, 4, 5]);
}

#[test]
fn workflow_pause_uses_status_and_allows_settlement_without_starts() {
    let (_dir, db) = open_test_db();
    db.lock()
        .unwrap()
        .execute_batch(
            "INSERT INTO workflow_defs (def_id,name,created_at) VALUES ('d','d',1);
         INSERT INTO workflow_def_versions (def_id,version,status,created_at)
             VALUES ('d',1,'draft',1);
         INSERT INTO workflow_nodes (def_id,version,node_key,kind) VALUES ('d',1,'s','start');
         INSERT INTO runs (run_id,def_id,def_version,status,created_by,created_at,updated_at)
             VALUES ('r','d',1,'waiting_input','test',1,1);
         INSERT INTO node_runs (run_id,def_id,def_version,node_key,attempt,status)
             VALUES ('r','d',1,'s',1,'awaiting_continue');",
        )
        .unwrap();
    db.set_run_paused("r", true).unwrap();
    assert_eq!(db.get_daemon_state("run_paused:r").unwrap(), None);
    assert_eq!(db.paused_runs().unwrap(), ["r"]);
    assert!(db.is_run_paused("r").unwrap());
    for kind in ["node.ready", "node.completed", "user.command"] {
        db.enqueue_event(&NewEvent::new(Some("r".into()), kind, "{}", kind, 1))
            .unwrap();
    }
    let (claimed, skipped) = db.claim_eligible(3, 2, 30, |_| true).unwrap();
    assert_eq!(skipped, 1);
    assert_eq!(
        claimed.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        ["node.completed", "user.command"]
    );
    db.set_daemon_state("run_paused:r", "1").unwrap();
    db.set_run_paused("r", false).unwrap();
    assert_eq!(
        db.get_run("r").unwrap().unwrap().status,
        super::runs::RunStatus::WaitingInput
    );
    assert_eq!(
        db.get_daemon_state("run_paused:r").unwrap().as_deref(),
        Some("1")
    );
    assert!(!db.is_run_paused("r").unwrap());
    assert!(db.paused_runs().unwrap().is_empty());
}

#[test]
fn socket_resume_cannot_bypass_wall_clock_limit() {
    let (_dir, db) = open_test_db();
    db.lock().unwrap().execute_batch(
        r#"INSERT INTO workflow_defs (def_id,name,created_at) VALUES ('d','d',1);
         INSERT INTO workflow_def_versions (def_id,version,status,created_at)
             VALUES ('d',1,'draft',1);
         INSERT INTO runs (run_id,def_id,def_version,status,created_by,created_at,updated_at,settings_json)
             VALUES ('r','d',1,'paused','test',1,1,'{"max_wall_clock":1}');"#,
    ).unwrap();
    assert_eq!(db.apply_run_pause("r", false).unwrap(), Some(true));
    assert!(db.is_run_paused("r").unwrap());
    assert_eq!(db.get_daemon_state("run_paused:r").unwrap(), None);
}

#[tokio::test]
async fn workflow_pause_after_claim_preserves_ready_for_resume() {
    let (_dir, db) = open_test_db();
    db.lock()
        .unwrap()
        .execute_batch(
            "INSERT INTO workflow_defs (def_id,name,created_at) VALUES ('d','d',1);
         INSERT INTO workflow_def_versions (def_id,version,status,created_at)
             VALUES ('d',1,'draft',1);
         INSERT INTO workflow_nodes (def_id,version,node_key,kind) VALUES ('d',1,'s','start');
         INSERT INTO runs (run_id,def_id,def_version,status,created_by,created_at,updated_at)
             VALUES ('r','d',1,'running','test',1,1);
         INSERT INTO node_runs (run_id,def_id,def_version,node_key,attempt,status)
             VALUES ('r','d',1,'s',1,'ready');",
        )
        .unwrap();
    db.enqueue_event(&NewEvent::new(
        Some("r".into()),
        "node.ready",
        r#"{"node_key":"s","branch_id":"main","attempt":1}"#,
        "start",
        1,
    ))
    .unwrap();
    let first = db.claim_batch(1, 2, 30).unwrap();
    let id = first[0].id;
    db.set_run_paused("r", true).unwrap();
    db.dispatch_workflow_ready(first[0].claim(), 3)
        .await
        .unwrap();
    db.set_run_paused("r", false).unwrap();
    let claimed = db.claim_batch(1, 4, 30).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, id);
    assert_eq!(claimed[0].attempts, 0);
    assert_eq!(db.list_node_runs("r").unwrap()[0].started_at, None);
}

#[test]
fn open_sets_cache_and_temp_storage_without_changing_sync() {
    let (_dir, db) = open_test_db();
    let conn = db.lock().expect("connection");
    let pragma = |name| {
        conn.pragma_query_value(None, name, |r| r.get::<_, i64>(0))
            .expect("pragma")
    };
    assert_eq!(pragma("synchronous"), 2);
    assert_eq!(pragma("cache_size"), -16000);
    assert_eq!(pragma("temp_store"), 2);
}

#[test]
fn dispatcher_prepares_without_claiming() {
    use crate::dispatcher::{Dispatcher, DispatcherConfig, HandlerRegistry};
    use rusqlite::StatementStatus;

    let (_dir, db) = open_test_db();
    let id = enqueue_inserted(&db, &NewEvent::new(None, "test", "{}", "warm", 1));
    // A one-slot cache evicts this executed probe when another statement is cached.
    let probe_runs = || {
        let conn = db.lock().unwrap();
        let stmt = conn.prepare_cached("SELECT 1").unwrap();
        stmt.get_status(StatementStatus::Run)
    };
    {
        let conn = db.lock().unwrap();
        conn.set_prepared_statement_cache_capacity(1);
        conn.prepare_cached("SELECT 1")
            .unwrap()
            .query_row([], |_| Ok(()))
            .unwrap();
    }
    assert_eq!(probe_runs(), 1);
    let before = db.get_event(id).unwrap();
    assert_eq!(probe_runs(), 1);
    let dispatcher = Dispatcher::new(
        db.clone(),
        HandlerRegistry::new(),
        DispatcherConfig::default(),
    );
    assert!(dispatcher.claim_prewarmed);
    assert_eq!(probe_runs(), 0);
    assert_eq!(db.get_event(id).unwrap(), before);
    assert_eq!(db.claim_batch(8, 1, 60).unwrap()[0].id, id);
}

#[test]
fn dispatcher_skips_busy_connection_and_defers_claim_errors() {
    use crate::dispatcher::{Dispatcher, DispatcherConfig, HandlerRegistry};
    let (_dir, db) = open_test_db();
    let build = || {
        Dispatcher::new(
            db.clone(),
            HandlerRegistry::new(),
            DispatcherConfig::default(),
        )
    };
    let conn = db.lock().unwrap();
    assert!(!build().claim_prewarmed);
    conn.execute_batch("DROP TABLE events").unwrap();
    drop(conn);
    assert!(!build().claim_prewarmed);
    assert!(db.claim_batch(8, 1, 60).is_err());
}

mod storage_faults;
