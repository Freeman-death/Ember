use super::*;
use crate::daemon::logging::{JsonLogger, LogConfig};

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
