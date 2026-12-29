use super::*;
use ember::daemon::client::SessionClientHandle;
use ember::daemon::protocol::{parse_request, to_line, Request, ResponseEnvelope, UiEventWire};
use ember::tui::UiEvent;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

async fn read_request(peer: &mut BufReader<UnixStream>) -> Request {
    let mut line = String::new();
    peer.read_line(&mut line).await.unwrap();
    parse_request(&line).unwrap().cmd
}

async fn attach() -> (SessionClient, BufReader<UnixStream>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (client, peer) = tokio::join!(SessionClient::connect_attach(&path, "fixture"), async {
        let mut peer = BufReader::new(listener.accept().await.unwrap().0);
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        let attach = parse_request(&line).unwrap();
        assert!(matches!(attach.cmd, Request::SessionAttach { .. }));
        let reply =
            ResponseEnvelope::reply(attach.id, serde_json::json!(SessionSnapshot::default()));
        peer.write_all(to_line(&reply).unwrap().as_bytes())
            .await
            .unwrap();
        peer
    });
    (client.unwrap().0, peer)
}

async fn submit(
    handle: &SessionClientHandle,
    ui: &std::sync::mpsc::Sender<UiEvent>,
    watchdog: &TurnWatchdog,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tx.send(Effect::SendPrompt("fixture".into())).unwrap();
    tx.send(Effect::Quit).unwrap();
    drive_effects(handle, &mut rx, ui, &AtomicBool::new(false), watchdog).await;
}

#[tokio::test]
async fn drive_effects_arms_from_submission_not_session_start() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (client, mut peer) = attach().await;
        let (ui, events) = std::sync::mpsc::channel();
        let watchdog = TurnWatchdog {
            epoch: Instant::now() - Duration::from_secs(1),
            ..TurnWatchdog::new()
        };
        let before = Instant::now();
        submit(&client.handle(), &ui, &watchdog).await;
        let remaining = watchdog.remaining().expect("drive_effects must arm");
        assert!(remaining + before.elapsed() >= turn_deadline());
        assert!(remaining <= turn_deadline());
        assert!(matches!(read_request(&mut peer).await, Request::SessionPrompt { prompt, .. } if prompt == "fixture"));
        assert!(events.try_recv().is_err());
    }).await.unwrap();
}

async fn check_disconnect(in_flight: bool, finished: bool) {
    let (client, mut peer) = attach().await;
    let handle = client.handle();
    let (ui, events) = std::sync::mpsc::channel();
    let watchdog = Arc::new(TurnWatchdog::new());
    if in_flight {
        submit(&handle, &ui, &watchdog).await;
        assert!(watchdog.remaining().is_some());
        assert!(matches!(
            read_request(&mut peer).await,
            Request::SessionPrompt { .. }
        ));
    }
    let bridge = spawn_event_bridge(
        client,
        build_app(&SessionSnapshot::default()),
        Arc::new(ApprovalSlot::new()),
        ui.clone(),
        handle.clone(),
        watchdog.clone(),
    );
    if finished {
        let end = ResponseEnvelope::ui("fixture", UiEventWire::TurnFinished);
        peer.write_all(to_line(&end).unwrap().as_bytes())
            .await
            .unwrap();
    }
    // EOF only on the event side: the independent command writer still accepts sends.
    peer.shutdown().await.unwrap();
    bridge.await.unwrap();
    if finished {
        assert!(matches!(events.try_recv(), Ok(UiEvent::TurnFinished)));
    } else if in_flight {
        assert!(
            matches!(events.try_recv(), Ok(UiEvent::TurnFailed(msg)) if msg == NO_TERMINAL_EVENT)
        );
    }
    assert!(events.try_recv().is_err());
    assert!(
        watchdog.remaining().is_none(),
        "EOF must consume any armed turn"
    );
    submit(&handle, &ui, &watchdog).await;
    assert!(
        matches!(events.try_recv(), Ok(UiEvent::TurnFailed(msg)) if msg == "Could not send the prompt. Daemon disconnected.")
    );
    assert!(watchdog.remaining().is_none());
    assert!(events.try_recv().is_err());
    handle.detach().unwrap();
    assert!(
        matches!(read_request(&mut peer).await, Request::SessionDetach { .. }),
        "must not enqueue a prompt after EOF"
    );
}

#[tokio::test]
async fn prompt_after_idle_bridge_exit_fails_once() {
    tokio::time::timeout(Duration::from_secs(5), check_disconnect(false, false))
        .await
        .unwrap();
}

#[tokio::test]
async fn bridge_exit_consumes_in_flight_turn_once_before_next_prompt() {
    tokio::time::timeout(Duration::from_secs(5), check_disconnect(true, false))
        .await
        .unwrap();
}

#[tokio::test]
async fn bridge_exit_does_not_duplicate_finished_turn_before_next_prompt() {
    tokio::time::timeout(Duration::from_secs(5), check_disconnect(true, true))
        .await
        .unwrap();
}
