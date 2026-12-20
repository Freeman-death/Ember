use super::{DispatchReport, FieldValue, JsonLogger, Level};

/// Drain at most two counters per poll. A zero-row update can mean a
/// superseded lease or a live command still waiting for publication.
pub(super) fn log_deferred(logger: &mut JsonLogger, db: &crate::store::Db) {
    use std::sync::atomic::Ordering;
    for (counter, level, event) in [
        (&db.deferred_errors, Level::Error, "dispatch.deferred_error"),
        (
            &db.deferred_unsettled,
            Level::Info,
            "dispatch.deferred_unsettled",
        ),
    ] {
        let count = counter.swap(0, Ordering::Relaxed);
        if count > 0 {
            logger.log(level, event, &[("count", FieldValue::Number(count as i64))]);
        }
    }
}

pub(super) fn log_report(logger: &mut JsonLogger, report: &DispatchReport) {
    if report.retry_inspection_errors > 0 {
        logger.log(
            Level::Error,
            "dispatch.retry_inspection_error",
            &[(
                "count",
                FieldValue::Number(report.retry_inspection_errors as i64),
            )],
        );
    }
    if report.transition_errors > 0 {
        logger.log(
            Level::Error,
            "dispatch.transition_error",
            &[("count", FieldValue::Number(report.transition_errors as i64))],
        );
    }
    logger.log(
        Level::Info,
        "dispatch.tick",
        &[
            ("reclaimed", FieldValue::Number(report.reclaimed as i64)),
            ("claimed", FieldValue::Number(report.claimed as i64)),
            (
                "skipped_paused",
                FieldValue::Number(report.skipped_paused as i64),
            ),
            (
                "unregistered",
                FieldValue::Number(report.unregistered as i64),
            ),
            (
                "handler_errors",
                FieldValue::Number(report.handler_errors as i64),
            ),
            (
                "retry_inspection_errors",
                FieldValue::Number(report.retry_inspection_errors as i64),
            ),
            ("completed", FieldValue::Number(report.completed as i64)),
            ("retried", FieldValue::Number(report.retried as i64)),
            ("failed", FieldValue::Number(report.failed as i64)),
            (
                "transition_errors",
                FieldValue::Number(report.transition_errors as i64),
            ),
            ("superseded", FieldValue::Number(report.superseded as i64)),
            ("deferred", FieldValue::Number(report.deferred as i64)),
            (
                "dead_lettered",
                FieldValue::Number(report.dead_lettered as i64),
            ),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::store::NewEvent;

    #[tokio::test]
    async fn dispatcher_faults_log_only_static_events_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("fixture.db")).unwrap();
        let config =
            DaemonConfig::from_lookup(dir.path().to_owned(), DispatcherConfig::default(), |_| None);
        let mut logger = JsonLogger::open(config.log.clone()).unwrap();
        let dispatcher = Dispatcher::new(
            db.clone(),
            HandlerRegistry::new(),
            config.dispatcher.clone(),
        );
        db.enqueue_event(&NewEvent::new(
            None,
            "private-kind",
            r#"{"token":"private-secret"}"#,
            "private-key",
            100,
        ))
        .unwrap();
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER abort_failure BEFORE UPDATE ON events
            WHEN NEW.status='failed' BEGIN SELECT RAISE(ABORT,'private SQL /private/path'); END;",
            )
            .unwrap();
        let report = dispatcher.tick(100).await.unwrap();
        log_report(&mut logger, &report);

        db.lock()
            .unwrap()
            .execute_batch("DROP TABLE events")
            .unwrap();
        let mut term = signal(SignalKind::terminate()).unwrap();
        let mut interrupt = signal(SignalKind::interrupt()).unwrap();
        let exit = tokio::time::timeout(
            Duration::from_secs(2),
            claim_loop(
                &db,
                &config,
                &dispatcher,
                &mut logger,
                &mut term,
                &mut interrupt,
                None,
            ),
        )
        .await
        .unwrap();
        assert!(matches!(exit, Err(DaemonError::Store(_))));

        let text = std::fs::read_to_string(logger.path()).unwrap();
        for forbidden in [
            "private",
            "fixture.db",
            "UPDATE",
            "SELECT",
            "events",
            "trigger",
        ] {
            assert!(!text.contains(forbidden));
        }
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["event"], "dispatch.transition_error");
        assert_eq!(rows[0]["count"], 1);
        assert_eq!(rows[1]["event"], "dispatch.tick");
        assert_eq!(rows[1]["unregistered"], 1);
        assert_eq!(rows[1]["transition_errors"], 1);
        assert_eq!(rows[1]["failed"], 0);
        assert_eq!(rows.last().unwrap()["event"], "dispatch.tick_error");
    }
}
