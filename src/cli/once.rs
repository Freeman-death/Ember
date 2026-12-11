use ember::agent::{Session, TurnStats};

pub(crate) fn print_stats(label: &str, stats: &TurnStats) {
    eprintln!(
        "[{label}] rounds={} usage(input={}, output={}, total={})",
        stats.rounds, stats.input_tokens, stats.output_tokens, stats.total_tokens
    );
}

pub(crate) async fn run_once(session: &mut Session, prompt: &str) -> i32 {
    // Resume first (continuation output precedes the new prompt's reply).
    if let Ok(Some(stats)) = session.resume_pending_jobs().await {
        print_stats("resumed", &stats);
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
        Err(e) => {
            eprintln!("resume failed: {e}");
            1
        }
    }
}
