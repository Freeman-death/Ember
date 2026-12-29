use ember::agent::{Session, SessionError, TurnStats};

fn resume_failure(error: &SessionError) -> i32 {
    // Never forward arbitrary upstream or provider text to the CLI.
    match error {
        SessionError::Store(ember::store::SqliteStoreError::Database { .. }) => {
            eprintln!("resume failed: {error}");
        }
        _ => eprintln!("resume failed: pending job outcome uncertain; reconcile before retrying"),
    }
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
