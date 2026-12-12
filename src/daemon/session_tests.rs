//! Unit tests for the daemon session actor (extracted to keep
//! `session.rs` within the production file-size limit).

use super::*;

#[test]
fn start_turn_without_live_session_rejects_instead_of_acking() {
    let hub = Arc::new(SessionHub::new());
    let mut session_opt = None;
    let mut turn = None;
    let result = start_turn(&mut session_opt, &mut turn, &hub, "cannot run".to_string());
    assert_eq!(result, Err(AttachError::Unavailable));
    assert!(turn.is_none(), "no zombie turn task was spawned");
}

#[test]
fn abandoning_queued_prompts_returns_explicit_failures() {
    let (prompt_one, reply_one) = oneshot::channel();
    let (prompt_two, reply_two) = oneshot::channel();
    let mut queued = VecDeque::from([
        Queued::Prompt {
            prompt: "first".to_string(),
            reply: prompt_one,
        },
        Queued::Effect(Effect::Quit),
        Queued::Prompt {
            prompt: "second".to_string(),
            reply: prompt_two,
        },
    ]);
    fail_queued(&mut queued, AttachError::Unavailable);
    assert!(queued.is_empty());
    assert_eq!(
        reply_one.blocking_recv().expect("first reply"),
        Err(AttachError::Unavailable)
    );
    assert_eq!(
        reply_two.blocking_recv().expect("second reply"),
        Err(AttachError::Unavailable)
    );
}
