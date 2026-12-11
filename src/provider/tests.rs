use super::scripted::{parse_own_thread_id, parse_path_after, parse_spawned_child_id};
use super::*;
use infinity_provider_protocol::message::Message;
use infinity_provider_protocol::{
    CompletionError, CompletionModel, CompletionRequest, FinalResponse, ModelEntry, ModelProvider,
    ModelStream, StreamChunk, Usage,
};
use std::sync::Arc;

#[tokio::test]
async fn scripted_echo_and_tool_routing() {
    let p = ScriptedProvider::default();
    let models = p.list_models().await.expect("models");
    assert_eq!(models[0].model_id, SCRIPTED_MODEL_ID);
    let req = CompletionRequest {
        preamble: None,
        chat_history: vec![Message::user("hello there")],
        tools: vec![],
        max_tokens: None,
        additional_params: None,
    };
    let mut stream = p.stream(req).await.expect("stream");
    use futures_util::StreamExt;
    let mut saw_text = false;
    while let Some(item) = stream.next().await {
        if matches!(item.expect("chunk"), StreamChunk::Text(_)) {
            saw_text = true;
        }
    }
    assert!(saw_text);
    let recorded = p.requests.lock().expect("requests");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].seq, 1);
    assert!(!recorded[0].saw_child_seed);
    assert!(recorded[0].own_thread_id.is_none());
}

#[test]
fn parse_own_thread_id_from_seed() {
    let seed = "You are now INSIDE a newly created thread with a FRESH context. \
                Your thread ID is child-42. You do NOT inherit any conversation history.";
    assert_eq!(parse_own_thread_id(seed).as_deref(), Some("child-42"));
}

#[test]
fn parse_spawned_child_id_from_success_text() {
    let text = "Child thread is successfully spawned and has ID: kid-7. \
                You will be notified automatically when the child has anything to report.";
    assert_eq!(parse_spawned_child_id(text).as_deref(), Some("kid-7"));
}

#[test]
fn parse_path_after_read_and_write() {
    assert_eq!(
        parse_path_after("please read file /tmp/a/b.txt now", "read file").as_deref(),
        Some("/tmp/a/b.txt")
    );
    assert_eq!(
        parse_path_after("ATTEMPT_WRITE write file /tmp/out.txt.", "write file").as_deref(),
        Some("/tmp/out.txt")
    );
    // Path riding inside seeded spawn-call JSON arguments.
    let json_args = r#"spawn_thread {"instructions":"read file /tmp/x.txt","child_of":["root"],"fresh_context":true}"#;
    assert_eq!(
        parse_path_after(json_args, "read file").as_deref(),
        Some("/tmp/x.txt")
    );
    assert_eq!(parse_path_after("no path here", "read file"), None);
}

struct UsageFakeProvider {
    usage: Option<Usage>,
    extra: Option<ProviderUsageExtra>,
    sink: Option<Arc<UsageExtraSink>>,
}

#[async_trait::async_trait]
impl ModelProvider for UsageFakeProvider {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(vec![ModelEntry {
            model_id: "model-x".into(),
            display_name: "Model X".into(),
            context_window: 1000,
            max_output_tokens: None,
            supports_image_input: false,
        }])
    }

    async fn invoke_model(
        &self,
        _model_id: &str,
        _request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        let usage = self.usage;
        let extra = self.extra.clone();
        let sink = self.sink.clone();
        let stream = async_stream::stream! {
            yield Ok(StreamChunk::Text("hello".into()));
            if usage.is_some() {
                if let (Some(sink), Some(extra)) = (&sink, &extra) {
                    sink.push("model-x", extra.clone());
                }
            }
            yield Ok(StreamChunk::Final(FinalResponse { usage }));
        };
        Ok(Box::pin(stream))
    }
}

fn counting(fake: UsageFakeProvider, db: crate::store::Db) -> usage::CountingProvider {
    let sink = fake.sink.clone();
    usage::CountingProvider {
        inner: Arc::new(fake),
        db,
        thread_id: "thread-u".into(),
        usage_sink: sink,
        is_worker: false,
    }
}

/// Simulate upstream flushing the completed turn: appends the assistant
/// message, which persists any queued usage in the same transaction.
async fn flush_assistant(db: &crate::store::Db) {
    use infinity_agent_core::message::InfinityMessage;
    use infinity_agent_core::traits::ConversationStore;
    use infinity_provider_protocol::message::{AssistantContent, Text};
    let conv = crate::store::SqliteConversationStore::new(db.clone());
    let tid = infinity_agent_core::ThreadId::from("thread-u".to_string());
    let _ = conv.ensure_root_thread(&tid).await;
    let assistant = InfinityMessage::Assistant {
        content: AssistantContent::Text(Text {
            text: "hello".into(),
        }),
    };
    conv.append_messages(&tid, vec![(assistant, "d-flush".into())])
        .await
        .expect("flush append");
}

fn empty_request() -> CompletionRequest {
    CompletionRequest {
        preamble: None,
        chat_history: vec![Message::user("hi")],
        tools: vec![],
        max_tokens: None,
        additional_params: None,
    }
}

#[tokio::test]
async fn counting_provider_persists_final_usage_exactly() {
    use futures_util::StreamExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = crate::store::Db::open(&dir.path().join("t.db")).expect("open");
    let sink = Arc::new(UsageExtraSink::new());
    let fake = UsageFakeProvider {
        usage: Some(Usage {
            input_tokens: 120,
            output_tokens: 45,
            total_tokens: 165,
            cached_input_tokens: 30,
        }),
        extra: Some(ProviderUsageExtra {
            input_tokens: Some(120),
            output_tokens: Some(45),
            total_tokens: Some(165),
            cache_read_tokens: Some(30),
            cache_write_tokens: Some(11),
            reasoning_tokens: Some(9),
            cost: Some(0.0123),
        }),
        sink: Some(sink),
    };
    let provider = counting(fake, db.clone());
    let mut stream = provider
        .invoke_model("model-x", empty_request())
        .await
        .expect("invoke");
    while stream.next().await.is_some() {}
    flush_assistant(&db).await;

    let totals = db.usage_totals().expect("totals");
    assert_eq!(totals.api_calls, 1);
    assert_eq!(totals.input_tokens, 120);
    assert_eq!(totals.output_tokens, 45);
    assert_eq!(totals.cache_read_tokens, 30);
    assert_eq!(totals.cache_write_tokens, 11);
    assert_eq!(totals.reasoning_tokens, 9);
    assert_eq!(totals.cost_usd, Some(0.0123));

    let by_model = db.usage_by_model().expect("by model");
    assert_eq!(by_model.len(), 1);
    assert_eq!(by_model[0].model, "model-x");
    assert_eq!(by_model[0].sessions, 1);
    assert_eq!(
        db.usage_for_thread("thread-u").expect("thread").api_calls,
        1
    );
}

#[tokio::test]
async fn counting_provider_without_usage_records_nothing() {
    use futures_util::StreamExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = crate::store::Db::open(&dir.path().join("t.db")).expect("open");
    let fake = UsageFakeProvider {
        usage: None,
        extra: None,
        sink: None,
    };
    let provider = counting(fake, db.clone());
    let mut stream = provider
        .invoke_model("model-x", empty_request())
        .await
        .expect("invoke");
    let mut saw_text = false;
    while let Some(item) = stream.next().await {
        if matches!(item.expect("chunk"), StreamChunk::Text(_)) {
            saw_text = true;
        }
    }
    assert!(saw_text, "message stream unaffected");
    flush_assistant(&db).await;
    let totals = db.usage_totals().expect("totals");
    assert_eq!(totals.api_calls, 0);
    assert_eq!(totals.input_tokens, 0);
    assert_eq!(totals.cost_usd, None);
}

type RawUsageRow = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<f64>,
);

/// Row-level read of the single persisted usage row for `thread_id`
/// (input, output, cache_read, cache_write, reasoning, cost), via a
/// second connection so NULL fidelity is asserted exactly as stored.
fn usage_row_raw(db: &crate::store::Db, thread_id: &str) -> RawUsageRow {
    let conn = rusqlite::Connection::open(&db.path).expect("second conn");
    conn.query_row(
        "SELECT input_tokens, output_tokens, cache_read_tokens, \
         cache_write_tokens, reasoning_tokens, cost_usd \
         FROM message_usage WHERE thread_id=?1",
        rusqlite::params![thread_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )
    .expect("usage row")
}

#[tokio::test]
async fn counting_provider_partial_usage_persists_nulls() {
    use futures_util::StreamExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = crate::store::Db::open(&dir.path().join("t.db")).expect("open");
    let sink = Arc::new(UsageExtraSink::new());
    // Upstream Usage carries junk zeros/wrong values for unreported
    // fields; the sink entry (partial: no output, no cache_read) is
    // authoritative, so those fields must persist as NULL.
    let fake = UsageFakeProvider {
        usage: Some(Usage {
            input_tokens: 999,
            output_tokens: 888,
            total_tokens: 1887,
            cached_input_tokens: 777,
        }),
        extra: Some(ProviderUsageExtra {
            input_tokens: Some(120),
            output_tokens: None,
            total_tokens: Some(165),
            cache_read_tokens: None,
            cache_write_tokens: Some(11),
            reasoning_tokens: Some(9),
            cost: Some(0.0123),
        }),
        sink: Some(sink),
    };
    let provider = counting(fake, db.clone());
    let mut stream = provider
        .invoke_model("model-x", empty_request())
        .await
        .expect("invoke");
    while stream.next().await.is_some() {}
    flush_assistant(&db).await;

    let row = usage_row_raw(&db, "thread-u");
    assert_eq!(row.0, Some(120), "input from sink entry");
    assert_eq!(row.1, None, "unreported output must be NULL, not 888/0");
    assert_eq!(row.2, None, "unreported cache_read must be NULL, not 777/0");
    assert_eq!(row.3, Some(11));
    assert_eq!(row.4, Some(9));
    assert_eq!(row.5, Some(0.0123));
}

#[tokio::test]
async fn stale_sink_entry_cannot_pair_into_later_call() {
    use futures_util::StreamExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = crate::store::Db::open(&dir.path().join("t.db")).expect("open");
    let sink = Arc::new(UsageExtraSink::new());
    // Undrained leftover from an earlier (abandoned) same-model call.
    sink.push(
        "model-x",
        ProviderUsageExtra {
            reasoning_tokens: Some(999),
            cost: Some(9.99),
            ..Default::default()
        },
    );
    // Later same-model call reports usage only via upstream Usage and
    // pushes no sink entry of its own.
    let fake = UsageFakeProvider {
        usage: Some(Usage {
            input_tokens: 120,
            output_tokens: 45,
            total_tokens: 165,
            cached_input_tokens: 30,
        }),
        extra: None,
        sink: Some(sink.clone()),
    };
    let provider = counting(fake, db.clone());
    let mut stream = provider
        .invoke_model("model-x", empty_request())
        .await
        .expect("invoke");
    while stream.next().await.is_some() {}
    flush_assistant(&db).await;

    let row = usage_row_raw(&db, "thread-u");
    assert_eq!(row.0, Some(120), "input falls back to upstream Usage");
    assert_eq!(
        row.4, None,
        "stale reasoning=999 must not pair into this call"
    );
    assert_eq!(row.5, None, "stale cost=9.99 must not pair into this call");
    assert_eq!(
        sink.take_since("model-x", 0),
        None,
        "stale entry must be purged, not left queued"
    );
}

#[test]
fn usage_extra_sink_is_bounded_and_checkpointed() {
    let sink = UsageExtraSink::new();
    for _ in 0..(MAX_USAGE_EXTRA_ENTRIES + 5) {
        sink.push("model-x", ProviderUsageExtra::default());
    }
    let len = sink.state.lock().expect("lock").queue.len();
    assert_eq!(len, MAX_USAGE_EXTRA_ENTRIES, "sink must be bounded");

    // Checkpoint taken before a fresh push pairs with that push.
    let cp = sink.checkpoint();
    sink.push(
        "model-y",
        ProviderUsageExtra {
            reasoning_tokens: Some(7),
            ..Default::default()
        },
    );
    let got = sink.take_since("model-y", cp).expect("fresh entry");
    assert_eq!(got.reasoning_tokens, Some(7));
    // A checkpoint taken after an entry was pushed makes it stale.
    sink.push(
        "model-y",
        ProviderUsageExtra {
            reasoning_tokens: Some(8),
            ..Default::default()
        },
    );
    let cp2 = sink.checkpoint();
    assert_eq!(sink.take_since("model-y", cp2), None);
}
