use super::*;

fn fixture() -> (EngineHandle, mpsc::UnboundedReceiver<EngineCommand>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let engine = EngineHandle {
        control: EngineControl { tx },
        join: None,
        status: EngineStatus {
            root_thread_id: None,
        },
    };
    (engine, rx)
}

#[tokio::test]
async fn dropped_reply_does_not_acknowledge() {
    let (mut engine, mut rx) = fixture();
    engine.join = Some(std::thread::spawn(move || {
        let Some(EngineCommand::Shutdown { reply }) = rx.blocking_recv() else {
            unreachable!("missing shutdown");
        };
        drop(reply);
        Ok(())
    }));
    assert!(!engine.shutdown(Duration::from_secs(5)).await);
}

#[tokio::test]
async fn delivered_reply_acknowledges_and_joins() {
    let (mut engine, mut rx) = fixture();
    let (finished, done) = std::sync::mpsc::channel();
    engine.join = Some(std::thread::spawn(move || {
        let Some(EngineCommand::Shutdown { reply }) = rx.blocking_recv() else {
            unreachable!("missing shutdown");
        };
        reply.send(()).unwrap();
        finished.send(()).unwrap();
        Ok(())
    }));
    let report = engine.shutdown_report(Duration::from_secs(5)).await;
    assert_eq!(report.ack, ShutdownAck::Delivered);
    assert!(report.ack.acknowledged());
    assert_eq!(done.try_recv(), Ok(()));
}

#[tokio::test]
async fn closed_command_channel_reports_send_failure() {
    let (engine, rx) = fixture();
    drop(rx);
    let report = engine.shutdown_report(Duration::from_secs(5)).await;
    assert_eq!(report.ack, ShutdownAck::SendFailed);
    assert!(!report.ack.acknowledged());
}

#[tokio::test]
async fn unanswered_command_reports_timeout() {
    let (engine, rx) = fixture();
    let report = engine.shutdown_report(Duration::ZERO).await;
    assert_eq!(report.ack, ShutdownAck::TimedOut);
    assert!(!report.ack.acknowledged());
    drop(rx);
}

#[tokio::test]
async fn dropped_reply_reports_distinct_reason() {
    let (engine, mut rx) = fixture();
    let (report, ()) = tokio::join!(engine.shutdown_report(Duration::from_secs(5)), async {
        let Some(EngineCommand::Shutdown { reply }) = rx.recv().await else {
            unreachable!("missing shutdown");
        };
        drop(reply);
    });
    assert_eq!(report.ack, ShutdownAck::ReplyDropped);
    assert_eq!(report.ack.as_str(), "reply_dropped");
}
