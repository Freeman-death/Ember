use ember::{dispatcher::*, store::*};
use infinity_agent_core::{message::InfinityMessage, traits::ConversationStore, ThreadId};
use infinity_provider_protocol::message::{AssistantContent, Text};
use std::{
    sync::{Arc, Barrier, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

// Buffer rows until Divan has finished printing the workload tree.
static ROWS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn main() {
    divan::Divan::default().test_benches();
    let rows = ROWS.lock().unwrap();
    assert_eq!(rows.len(), 6);
    println!(
        "{:<32} {:>12} {:>12} {:>12}",
        "workload", "total_ms", "p50_us", "p99_us"
    );
    for row in rows.iter() {
        println!("{row}");
    }
}

fn report(name: &str, total: Duration, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let percentile = |p: usize| {
        if samples.is_empty() {
            "-".into()
        } else {
            format!(
                "{:.2}",
                samples[(samples.len() * p).div_ceil(100) - 1].as_secs_f64() * 1e6
            )
        }
    };
    ROWS.lock().unwrap().push(format!(
        "{name:<32} {:>12.2} {:>12} {:>12}",
        total.as_secs_f64() * 1000.,
        percentile(50),
        percentile(99)
    ));
}

fn fresh(done: i64) -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench.db");
    let db = Db::open(&path).unwrap();
    let conn = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    if done > 0 {
        assert_eq!(
            conn.execute(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
 INSERT INTO events(kind,payload_json,dedup_key,status,available_at,created_at,done_at)
 SELECT 'bench','{}','old'||i,'done',1,1,1 FROM n",
                [done]
            )
            .unwrap(),
            usize::try_from(done).unwrap()
        );
    }
    (dir, db)
}

fn enqueue(db: &Db, i: usize) {
    assert!(matches!(
        db.enqueue_event(&NewEvent::new(None, "bench", "{}", i.to_string(), 1))
            .unwrap(),
        EnqueueResult::Inserted(_)
    ));
}

fn claims(db: &Db, batches: usize) -> Vec<Duration> {
    let mut times = Vec::with_capacity(batches);
    for _ in 0..batches {
        let start = Instant::now();
        let rows = db.claim_batch(8, 1, 60).unwrap();
        times.push(start.elapsed());
        assert_eq!(rows.len(), 8);
        for row in rows {
            assert!(db.complete_event(row.id, 2).unwrap());
        }
    }
    times
}

fn events(name: &str, done: i64) {
    let (_dir, db) = fresh(done);
    let start = Instant::now();
    for i in 0..10000 {
        enqueue(&db, i);
    }
    let samples = claims(&db, 1250);
    report(name, start.elapsed(), samples);
}

#[divan::bench]
fn events_enqueue_claim_complete() {
    events("events_enqueue_claim_complete", 0)
}
#[divan::bench]
fn events_claim_with_100k_done() {
    events("events_claim_with_100k_done", 100000)
}

#[divan::bench]
fn status_read_during_claims() {
    let (_dir, db) = fresh(5000);
    for i in 0..1600 {
        enqueue(&db, i);
    }
    let start = Instant::now();
    let control = claims(&db, 100);
    report("claims_without_reads", start.elapsed(), control);
    let barrier = Barrier::new(2);
    let (elapsed, times) = std::thread::scope(|s| {
        let reader = s.spawn(|| {
            barrier.wait();
            for _ in 0..100 {
                assert_eq!(db.list_events_after(None, 0, 5000).unwrap().len(), 5000);
            }
        });
        barrier.wait();
        let start = Instant::now();
        let times = claims(&db, 100);
        let elapsed = start.elapsed();
        reader.join().unwrap();
        (elapsed, times)
    });
    report("status_read_during_claims", elapsed, times);
}

#[tokio::main(flavor = "current_thread")]
#[divan::bench]
async fn append_messages_100() {
    let (_dir, db) = fresh(0);
    let conv = SqliteConversationStore::new(db.clone());
    let tid = ThreadId::from("bench".to_string());
    conv.ensure_root_thread(&tid).await.unwrap();
    let start = Instant::now();
    for i in 0..100 {
        db.queue_pending_usage(
            "bench",
            NewMessageUsage {
                model: "bench".into(),
                input_tokens: Some(10),
                output_tokens: Some(5),
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
                created_at: 1.,
            },
        );
        let msg = InfinityMessage::Assistant {
            content: AssistantContent::Text(Text {
                text: "reply".into(),
            }),
        };
        conv.append_messages(&tid, vec![(msg, i.to_string())])
            .await
            .unwrap();
    }
    let elapsed = start.elapsed();
    assert_eq!(db.usage_totals().unwrap().api_calls, 100);
    report("append_messages_100", elapsed, vec![]);
}

struct Chain {
    clock: Mutex<(Instant, Vec<Duration>)>,
    stop: watch::Sender<bool>,
}
#[async_trait::async_trait]
impl EventHandler for Chain {
    fn kinds(&self) -> &[&'static str] {
        &["bench"]
    }
    async fn handle(
        &self,
        _: &EventRecord,
        ctx: &DaemonCtx,
    ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>> {
        let mut clock = self.clock.lock().unwrap();
        let hop = clock.0.elapsed();
        clock.1.push(hop);
        if clock.1.len() == 20 {
            self.stop.send(true)?;
        } else {
            clock.0 = Instant::now();
            enqueue(&ctx.db, clock.1.len());
        }
        Ok(HandlerOutcome::Done)
    }
}

#[tokio::main(flavor = "current_thread")]
#[divan::bench]
async fn dispatch_latency_chain() {
    let (_dir, db) = fresh(0);
    let (stop, rx) = watch::channel(false);
    let chain = Arc::new(Chain {
        clock: Mutex::new((Instant::now(), vec![])),
        stop,
    });
    let handler: Arc<dyn EventHandler> = chain.clone();
    let mut registry = HandlerRegistry::new();
    registry.register(&handler);
    let dispatcher = Dispatcher::new(db.clone(), registry, DispatcherConfig::default());
    let start = Instant::now();
    chain.clock.lock().unwrap().0 = start;
    enqueue(&db, 0);
    tokio::time::timeout(Duration::from_secs(30), dispatcher.run(rx))
        .await
        .unwrap();
    let times = chain.clock.lock().unwrap().1.clone();
    assert_eq!(times.len(), 20);
    report("dispatch_latency_chain", start.elapsed(), times);
}
