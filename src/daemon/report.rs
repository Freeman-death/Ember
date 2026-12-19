use super::{DispatchReport, FieldValue, JsonLogger, Level};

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
