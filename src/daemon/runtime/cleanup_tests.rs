use super::*;
use crate::daemon::logging::{JsonLogger, LogConfig};

#[tokio::test]
async fn connection_releases_driver_without_a_competing_actor_clear() {
    use crate::daemon::protocol::{Request, RequestEnvelope, SessionSnapshot};
    use crate::daemon::session::{
        detach_on_disconnect, handle_session_request, ConnHealth, SessionHub,
    };
    use tokio::net::UnixStream;

    for disconnect in [false, true] {
        let (tx, mut commands) = mpsc::unbounded_channel();
        let engine = EngineControl { tx };
        let hub = std::sync::Arc::new(SessionHub::new());
        let (socket, _peer) = UnixStream::pair().unwrap();
        let writer = std::sync::Arc::new(tokio::sync::Mutex::new(tokio::io::BufWriter::new(
            socket.into_split().1,
        )));
        let health = ConnHealth::default();
        let mut attached = None;
        let attach = RequestEnvelope::new(
            "a1",
            Request::SessionAttach {
                client_id: "driver".into(),
            },
        );
        let (result, ()) = tokio::join!(
            handle_session_request(
                &attach,
                &engine,
                &hub,
                writer.clone(),
                &mut attached,
                &health
            ),
            async {
                let Some(EngineCommand::SessionAttach {
                    client_id,
                    attach_id,
                    stream,
                    reply,
                }) = commands.recv().await
                else {
                    unreachable!("expected attach");
                };
                hub.set_driver(&client_id, &attach_id, stream).unwrap();
                reply.send(Ok(SessionSnapshot::default())).unwrap();
            }
        );
        result.unwrap();
        assert!(hub.driver_is("driver", Some("a1")));
        if disconnect {
            detach_on_disconnect(&engine, &hub, &attached.take().unwrap());
        } else {
            let detach = RequestEnvelope::new(
                "detach",
                Request::SessionDetach {
                    client_id: "driver".into(),
                    attach_id: None,
                },
            );
            handle_session_request(&detach, &engine, &hub, writer, &mut attached, &health)
                .await
                .unwrap();
            assert!(attached.is_none());
        }
        assert!(!hub.driver_attached());
        // The actor could win before the reply or clear a later reattach.
        assert!(
            commands.is_empty(),
            "competing driver clear queued: disconnect={disconnect}"
        );
    }
}

#[tokio::test]
async fn acknowledgement_does_not_hide_engine_failure() {
    for outcome in ["clean", "failed", "panicked"] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let join = std::thread::spawn(move || {
            let Some(EngineCommand::Shutdown { reply }) = rx.blocking_recv() else {
                unreachable!("expected shutdown");
            };
            reply.send(()).unwrap();
            match outcome {
                "clean" => Ok(()),
                "failed" => Err("private fixture".to_string()),
                _ => std::panic::resume_unwind(Box::new("private panic fixture")),
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let mut logger = JsonLogger::open(LogConfig::in_data_dir(dir.path(), 4096, 1)).unwrap();
        let engine = EngineHandle {
            control: EngineControl { tx },
            join: Some(join),
            status: EngineStatus {
                root_thread_id: None,
            },
        };
        let report = engine.shutdown_report(DEFAULT_ENGINE_STOP_TIMEOUT).await;
        assert!(report.ack.acknowledged());
        report.cleanup.log_failure(&mut logger);
        let log = std::fs::read_to_string(logger.path()).unwrap();
        assert!(!log.contains("private"));
        if outcome == "clean" {
            assert!(log.is_empty());
        } else {
            let record: serde_json::Value = serde_json::from_str(&log).unwrap();
            assert_eq!(record["event"], "daemon.engine.cleanup");
            assert_eq!(record["level"], "error");
            assert_eq!(record["outcome"], outcome);
        }
    }
}
