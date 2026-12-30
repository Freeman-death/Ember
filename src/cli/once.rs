use ember::agent::{Session, SessionError, TurnStats};

fn resume_diagnostic(error: &SessionError) -> String {
    // Never forward arbitrary upstream or provider text to the CLI.
    match error {
        SessionError::Store(ember::store::SqliteStoreError::Database { .. }) => error.to_string(),
        SessionError::UncertainJob => error.to_string(),
        _ => "could not resume the session".into(),
    }
}

fn resume_failure(error: &SessionError) -> i32 {
    eprintln!("resume failed: {}", resume_diagnostic(error));
    1
}

pub(crate) fn print_stats(label: &str, stats: &TurnStats) {
    eprintln!(
        "[{label}] rounds={} usage(input={}, output={}, total={})",
        stats.rounds, stats.input_tokens, stats.output_tokens, stats.total_tokens
    );
}

pub(crate) async fn run_once(session: &mut Session, prompt: &str) -> i32 {
    // Resume first (continuation output precedes the new prompt's reply).
    match session.resume_pending_jobs().await {
        Ok(Some(stats)) => print_stats("resumed", &stats),
        Ok(None) => {}
        Err(error) => return resume_failure(&error),
    }
    match session.send_and_drive(prompt).await {
        Ok(stats) => {
            print_stats("turn", &stats);
            0
        }
        Err(e) => {
            eprintln!("turn failed: {e}");
            1
        }
    }
}

pub(crate) async fn run_resume(session: &mut Session) -> i32 {
    match session.resume_pending_jobs().await {
        Ok(Some(stats)) => {
            print_stats("resumed", &stats);
            0
        }
        Ok(None) => {
            println!(
                "Nothing to resume: no pending jobs for thread {}.",
                session.thread_id()
            );
            0
        }
        Err(error) => resume_failure(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_resume_errors_do_not_imply_an_uncertain_job() {
        for error in [
            SessionError::Upstream("private provider response".into()),
            SessionError::from("private continuation failure"),
        ] {
            assert_eq!(resume_diagnostic(&error), "could not resume the session");
        }
    }
}
