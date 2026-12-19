use super::*;
use futures_util::StreamExt;
use tokio::sync::Notify;

#[test]
fn provider_failures_never_display_raw_error_details() {
    for (class, expected) in [
        (ErrorClass::Transient, NETWORK),
        (ErrorClass::Fatal, REJECTED),
        (
            ErrorClass::Throttled,
            "Provider rate limit reached. Wait, then retry.",
        ),
    ] {
        let raw = CompletionError::provider(class, "private request details");
        let safe = provider_failure(&raw);
        assert!(!safe.to_string().contains("private request details"));
        assert_eq!(
            interactive_error(&format!("Error: {safe}")).as_deref(),
            Some(expected)
        );
    }
    assert_eq!(
        interactive_error("Error: private request details").as_deref(),
        Some("Turn failed. Check the provider and try again.")
    );
}

#[tokio::test]
async fn expired_root_deadline_prevents_provider_work_and_excludes_children() {
    let control = InteractiveControl::default();
    control.set(Some(ActiveTurn {
        root: "root".into(),
        interrupt: Arc::default(),
        deadline: Some(Instant::now()),
    }));
    assert!(control.active_for("child").is_none());
    let root = control.active_for("root").unwrap();
    let mut polled = false;
    let result = root.or_stop(async { polled = true }).await;
    assert!(!polled, "expired turn polled provider");
    assert_eq!(result, Err::<(), _>(TIMED_OUT));
    control.set(None);
    assert!(control.active_for("root").is_none());
}

struct Stall {
    started: Arc<Notify>,
    before_stream: bool,
}

#[async_trait]
impl ModelProvider for Stall {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Vec::new())
    }

    async fn invoke_model(
        &self,
        _model_id: &str,
        _request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        if self.before_stream {
            self.started.notify_one();
            std::future::pending().await
        } else {
            let started = self.started.clone();
            Ok(Box::pin(futures_util::stream::poll_fn(move |_| {
                started.notify_one();
                std::task::Poll::Pending
            })))
        }
    }
}

#[tokio::test]
async fn interrupt_drops_pending_provider_invocation_and_stream() {
    for before_stream in [true, false] {
        let started = Arc::new(Notify::new());
        let interrupt = Arc::new(AtomicBool::new(false));
        let provider = InteractiveProvider {
            inner: Arc::new(Stall {
                started: started.clone(),
                before_stream,
            }),
            turn: ActiveTurn {
                root: "fixture".into(),
                interrupt: interrupt.clone(),
                deadline: None,
            },
        };
        let request = CompletionRequest {
            preamble: None,
            chat_history: Vec::new(),
            tools: Vec::new(),
            max_tokens: None,
            additional_params: None,
        };
        let finish = async {
            let error = match provider.invoke_model("fixture", request).await {
                Ok(mut stream) => stream.next().await.unwrap().unwrap_err(),
                Err(error) => error,
            };
            assert_eq!(error.class(), ErrorClass::Fatal);
            assert_eq!(
                interactive_error(&format!("Error: {error}")).as_deref(),
                Some(CANCELLED)
            );
        };
        let cancel = async {
            started.notified().await;
            interrupt.store(true, Ordering::SeqCst);
        };

        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(finish, cancel)
        })
        .await
        .expect("cancel completes even when the provider produces no events");
    }
}
