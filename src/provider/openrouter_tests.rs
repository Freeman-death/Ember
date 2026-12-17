use super::*;
use infinity_provider_protocol::message::{AssistantContent, ToolCall as TC, UserContent};
use infinity_provider_protocol::{StreamChunk, Usage};

#[test]
fn catalog_filters_tool_capable() {
    let v = serde_json::json!({"data": [
        {"id":"a/no-tools","name":"No Tools","context_length":8000,"supported_parameters":[]},
        {"id":"b/tools","name":"Tools","context_length":200000,"supported_parameters":["tools","tool_choice"]},
    ]});
    let cat = parse_catalog(&v);
    assert_eq!(cat.len(), 1);
    assert_eq!(cat[0].model_id, "b/tools");
    assert_eq!(cat[0].context_window, 200_000);
}

#[test]
fn body_conversion_includes_tool_result_and_calls() {
    let req = CompletionRequest {
        preamble: Some("sys".into()),
        chat_history: vec![
            Message::User {
                content: vec![UserContent::text("hi")],
            },
            Message::Assistant {
                content: vec![AssistantContent::ToolCall(TC::new(
                    "c1",
                    "read",
                    serde_json::json!({"path":"x"}),
                ))],
            },
            Message::User {
                content: vec![UserContent::ToolResult(
                    infinity_provider_protocol::message::ToolResult {
                        id: "c1".into(),
                        call_id: None,
                        content: vec![
                            infinity_provider_protocol::message::ToolResultContent::text(
                                "file body",
                            ),
                        ],
                    },
                )],
            },
        ],
        tools: vec![],
        max_tokens: None,
        additional_params: None,
    };
    let body = request_to_openai_body("some/model", &req);
    let msgs = body["messages"].as_array().expect("messages");
    assert_eq!(msgs.len(), 4); // system, user, assistant(toolcall), tool
    assert_eq!(msgs[3]["role"], "tool");
    assert!(msgs[3]["content"]
        .as_str()
        .unwrap()
        .contains("<untrusted>\nfile body\n</untrusted>"));
    assert_eq!(msgs[3]["tool_call_id"], "c1");
    assert_eq!(msgs[2]["tool_calls"][0]["function"]["name"], "read");
}

#[test]
fn parse_usage_chunk_full_fixture() {
    let v = serde_json::json!({
        "choices": [],
        "usage": {
            "prompt_tokens": 120,
            "completion_tokens": 45,
            "total_tokens": 165,
            "prompt_tokens_details": {"cached_tokens": 30, "cache_write_tokens": 11},
            "completion_tokens_details": {"reasoning_tokens": 9},
            "cost": 0.0123
        }
    });
    let p = parse_usage_chunk(&v).expect("parsed");
    assert_eq!(p.input_tokens, Some(120));
    assert_eq!(p.output_tokens, Some(45));
    assert_eq!(p.total_tokens, Some(165));
    assert_eq!(p.cache_read_tokens, Some(30));
    assert_eq!(p.cache_write_tokens, Some(11));
    assert_eq!(p.reasoning_tokens, Some(9));
    assert_eq!(p.cost, Some(0.0123));
}

#[test]
fn parse_usage_chunk_absent_and_null() {
    let no_usage = serde_json::json!({"choices": [{"delta": {"content": "x"}}]});
    assert_eq!(parse_usage_chunk(&no_usage), None);
    let null_usage = serde_json::json!({"choices": [], "usage": null});
    assert_eq!(parse_usage_chunk(&null_usage), None);
}

#[test]
fn parse_usage_chunk_partial_fields_stay_absent() {
    let v = serde_json::json!({
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    let p = parse_usage_chunk(&v).expect("parsed");
    assert_eq!(p.input_tokens, Some(10));
    assert_eq!(p.cache_read_tokens, None);
    assert_eq!(p.cache_write_tokens, None);
    assert_eq!(p.reasoning_tokens, None);
    assert_eq!(p.cost, None);
}

/// Serve `chunks` as one chunked HTTP response on a loopback port and
/// return the base URL. Each chunk is flushed separately so the client
/// `Response::chunk()` loop sees real split reads (the SSE suite below
/// splits inside JSON lines on purpose).
async fn serve_sse_once(chunks: Vec<Vec<u8>>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            // Drain the request (head + small body) until the client
            // goes quiet, then respond.
            let mut buf = [0u8; 4096];
            loop {
                match tokio::time::timeout(Duration::from_millis(150), sock.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => continue,
                }
            }
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                      transfer-encoding: chunked\r\n\r\n",
                )
                .await;
            for c in &chunks {
                let frame = format!("{:x}\r\n", c.len());
                if sock.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
                if sock.write_all(c).await.is_err() {
                    break;
                }
                if sock.write_all(b"\r\n").await.is_err() {
                    break;
                }
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = sock.write_all(b"0\r\n\r\n").await;
            let _ = sock.flush().await;
        }
    });
    format!("http://{addr}")
}

fn split_sse(payload: &str, cuts: &[usize]) -> Vec<Vec<u8>> {
    let bytes = payload.as_bytes();
    let mut out = Vec::new();
    let mut prev = 0;
    for &cut in cuts {
        assert!(cut > prev && cut < bytes.len(), "cut {cut} out of range");
        out.push(bytes[prev..cut].to_vec());
        prev = cut;
    }
    out.push(bytes[prev..].to_vec());
    out
}

fn sse_request() -> CompletionRequest {
    CompletionRequest {
        preamble: None,
        chat_history: vec![Message::user("hi")],
        tools: vec![],
        max_tokens: None,
        additional_params: None,
    }
}

const SSE_WITH_USAGE: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,",
    "\"completion_tokens\":45,\"total_tokens\":165,",
    "\"prompt_tokens_details\":{\"cached_tokens\":30,\"cache_write_tokens\":11},",
    "\"completion_tokens_details\":{\"reasoning_tokens\":9},\"cost\":0.0123}}\n\n",
    "data: [DONE]\n\n",
);

#[tokio::test]
async fn chunked_sse_with_usage_parses_final_and_sink() {
    use futures_util::StreamExt;
    let usage_at = SSE_WITH_USAGE.find("\"usage\"").expect("usage");
    // Split inside the first content line and inside the usage object.
    let chunks = split_sse(
        SSE_WITH_USAGE,
        &[17, usage_at + 23, SSE_WITH_USAGE.len() - 11],
    );
    let base = serve_sse_once(chunks).await;
    let provider = OpenRouterProvider::with_base_url(Some("test-key".into()), &base);
    let sink = provider.usage_sink();
    let cp = sink.checkpoint();
    let mut stream = provider
        .invoke_model("model-x", sse_request())
        .await
        .expect("invoke");
    let mut text = String::new();
    let mut final_usage = None;
    while let Some(item) = stream.next().await {
        match item.expect("chunk") {
            StreamChunk::Text(t) => text.push_str(&t),
            StreamChunk::Final(fin) => final_usage = fin.usage,
            _ => {}
        }
    }
    assert_eq!(text, "Hello", "split SSE lines must reassemble");
    let u = final_usage.expect("final usage");
    assert_eq!(u.input_tokens, 120);
    assert_eq!(u.output_tokens, 45);
    assert_eq!(u.total_tokens, 165);
    assert_eq!(u.cached_input_tokens, 30);
    let extra = sink.take_since("model-x", cp).expect("sink extra");
    assert_eq!(extra.input_tokens, Some(120));
    assert_eq!(extra.output_tokens, Some(45));
    assert_eq!(extra.cache_read_tokens, Some(30));
    assert_eq!(extra.cache_write_tokens, Some(11));
    assert_eq!(extra.reasoning_tokens, Some(9));
    assert_eq!(extra.cost, Some(0.0123));
}

#[tokio::test]
async fn chunked_sse_without_usage_yields_no_usage() {
    use futures_util::StreamExt;
    let payload = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"A\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"B\"}}]}\n\n",
        "data: [DONE]\n\n",
    );
    let chunks = split_sse(payload, &[13, 41]);
    let base = serve_sse_once(chunks).await;
    let provider = OpenRouterProvider::with_base_url(Some("test-key".into()), &base);
    let sink = provider.usage_sink();
    let mut stream = provider
        .invoke_model("model-x", sse_request())
        .await
        .expect("invoke");
    let mut text = String::new();
    let mut saw_final = false;
    let mut final_usage = Some(Usage {
        input_tokens: 1,
        output_tokens: 1,
        total_tokens: 2,
        cached_input_tokens: 0,
    });
    while let Some(item) = stream.next().await {
        match item.expect("chunk") {
            StreamChunk::Text(t) => text.push_str(&t),
            StreamChunk::Final(fin) => {
                saw_final = true;
                final_usage = fin.usage;
            }
            _ => {}
        }
    }
    assert_eq!(text, "AB");
    assert!(saw_final, "stream must still terminate with Final");
    assert_eq!(final_usage, None, "absent usage must stay absent");
    assert_eq!(
        sink.take_since("model-x", 0),
        None,
        "no usage object -> no sink entry"
    );
}

#[tokio::test]
async fn chunked_sse_with_usage_persists_exact_row() {
    use futures_util::StreamExt;
    use infinity_agent_core::message::InfinityMessage;
    use infinity_agent_core::traits::ConversationStore;
    use infinity_provider_protocol::message::{AssistantContent, Text};

    let usage_at = SSE_WITH_USAGE.find("\"usage\"").expect("usage");
    let chunks = split_sse(
        SSE_WITH_USAGE,
        &[17, usage_at + 23, SSE_WITH_USAGE.len() - 11],
    );
    let base = serve_sse_once(chunks).await;
    let provider = Arc::new(OpenRouterProvider::with_base_url(
        Some("test-key".into()),
        &base,
    ));
    let sink = provider.usage_sink();

    let dir = tempfile::tempdir().expect("tempdir");
    let db = crate::store::Db::open(&dir.path().join("t.db")).expect("open");
    let counting = crate::provider::CountingProvider {
        inner: provider,
        db: db.clone(),
        thread_id: "thread-sse".into(),
        usage_sink: Some(sink),
        is_worker: false,
    };
    let mut stream = counting
        .invoke_model("model-x", sse_request())
        .await
        .expect("invoke");
    let mut text = String::new();
    while let Some(item) = stream.next().await {
        if let Ok(StreamChunk::Text(t)) = item {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "Hello");

    // Simulate upstream flushing the completed turn.
    let conv = crate::store::SqliteConversationStore::new(db.clone());
    let tid = infinity_agent_core::ThreadId::from("thread-sse".to_string());
    conv.ensure_root_thread(&tid).await.expect("ensure");
    conv.append_messages(
        &tid,
        vec![(
            InfinityMessage::Assistant {
                content: AssistantContent::Text(Text {
                    text: "Hello".into(),
                }),
            },
            "d-sse".into(),
        )],
    )
    .await
    .expect("flush");

    type PersistedUsageRow = (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<f64>,
    );
    let conn = rusqlite::Connection::open(&db.path).expect("second conn");
    let row: PersistedUsageRow = conn
        .query_row(
            "SELECT input_tokens, output_tokens, cache_read_tokens, \
             cache_write_tokens, reasoning_tokens, cost_usd \
             FROM message_usage WHERE thread_id='thread-sse'",
            [],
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
        .expect("usage row");
    assert_eq!(
        row,
        (
            Some(120),
            Some(45),
            Some(30),
            Some(11),
            Some(9),
            Some(0.0123)
        )
    );
}

/// A real HTTP EOF after a complete SSE line can leave incomplete inner
/// JSON. No call from this batch may be dispatched, including earlier ones.
#[tokio::test]
async fn chunked_sse_eof_rejects_mixed_tool_batch() {
    use futures_util::StreamExt;
    let delta = serde_json::json!({
        "choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "first", "function": {"name": "list", "arguments": "{}"}},
            {"index": 1, "id": "second", "function": {
                "arguments": r#"{"path":"private-fragment"#
            }}
        ]}}],
        "usage": {"total_tokens": 12}
    });
    let payload = format!("data: {delta}\n\n");
    let boundary = payload.find("fragment").expect("cut inside argument");
    let base = serve_sse_once(split_sse(&payload, &[boundary])).await;
    let provider = OpenRouterProvider::with_base_url(Some("test-key".into()), &base);
    let sink = provider.usage_sink();
    let cp = sink.checkpoint();
    let mut stream = provider
        .invoke_model("model-x", sse_request())
        .await
        .expect("invoke");
    let error = stream
        .next()
        .await
        .expect("expected provider error at EOF")
        .expect_err("no call may precede the error");
    assert!(error.to_string().contains("malformed tool arguments"));
    assert!(!error.to_string().contains("private-fragment"));
    assert!(
        stream.next().await.is_none(),
        "no subsequent calls or Final"
    );
    assert_eq!(sink.take_since("model-x", cp), None);
}
