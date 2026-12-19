use ember::agent::Session;
use ember::approver::{Decision, FixedApprover};
use ember::config::{AppConfig, BudgetConfig};
use ember::tui::{UiEvent, UiSink};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn config(root: &Path) -> AppConfig {
    let config = AppConfig {
        data_dir: root.join("data"),
        db_path: root.join("data/ember.db"),
        workspace: root.to_path_buf(),
        user_skills_dir: root.join("skills"),
        fake_model: true,
        permission_mode: "deny".into(),
        settings: Arc::default(),
        budget: BudgetConfig::default(),
    };
    *config.settings.lock().unwrap() = config.load_settings();
    config
}

#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<UiEvent>>>);

impl Events {
    fn take(&self) -> Vec<UiEvent> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl UiSink for Events {
    fn emit(&mut self, event: UiEvent) {
        self.0.lock().unwrap().push(event);
    }
}

async fn start(path: &Path, provider: &str, events: &Events) -> Session {
    let mut session = Session::start_for_tui(
        config(path),
        Arc::new(FixedApprover(Decision::Deny)),
        Some(provider.into()),
        None,
    )
    .await
    .unwrap();
    session.set_ui_sink(Box::new(events.clone()));
    session
}

async fn prompt(session: &mut Session, text: &str) {
    tokio::time::timeout(Duration::from_secs(5), session.send_tui_turn(text))
        .await
        .expect("interactive prompt always terminates");
}

#[tokio::test(flavor = "current_thread")]
async fn active_session_switch_routes_to_selected_root_and_restores_after_restart() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let events = Events::default();
            let mut session = start(dir.path(), "scripted", &events).await;
            let a = session.thread_id();
            prompt(&mut session, "hello from A").await;
            let a_history = session.tui_history().unwrap();
            assert_eq!(a_history[0].text, "hello from A");
            assert!(a_history.iter().any(|message| !message.is_user));

            assert!(session.select_tui_thread(None).await.unwrap().is_empty());
            let b = session.thread_id();
            assert_ne!(a, b);
            prompt(&mut session, "hello from B").await;
            assert_eq!(session.tui_history().unwrap()[0].text, "hello from B");

            assert_eq!(
                session.select_tui_thread(Some(&a)).await.unwrap(),
                a_history
            );
            prompt(&mut session, "continue A").await;
            let resumed_a = session.tui_history().unwrap();
            assert!(resumed_a.iter().any(|message| message.text == "continue A"));
            assert!(!resumed_a
                .iter()
                .any(|message| message.text == "hello from B"));
            assert!(session
                .select_tui_thread(Some("unknown-thread"))
                .await
                .is_err());
            assert_eq!(session.thread_id(), a);
            session.shutdown().await;

            let reopened = start(dir.path(), "scripted", &events).await;
            assert_eq!(reopened.thread_id(), a);
            assert_eq!(reopened.tui_history().unwrap(), resumed_a);
            assert_eq!(reopened.db.list_root_threads().unwrap().len(), 2);
            reopened.shutdown().await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn failed_provider_resolution_and_cancellation_allow_a_fresh_prompt() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let events = Events::default();
            let mut session = start(dir.path(), "unavailable-fixture", &events).await;
            prompt(&mut session, "catalog failure").await;
            assert_eq!(
                events.take(),
                [UiEvent::TurnFailed(
                    "Provider catalog unavailable. Check connectivity or choose another provider."
                        .into()
                )]
            );
            session.selection.lock().unwrap().provider_id = "scripted".into();

            session.request_interrupt();
            prompt(&mut session, "cancel this turn").await;
            assert_eq!(events.take(), [UiEvent::TurnCancelled]);
            prompt(&mut session, "a fresh prompt").await;
            let events = events.take();
            assert!(events.iter().any(|e| matches!(e, UiEvent::TextDelta(_))));
            assert_eq!(events.last(), Some(&UiEvent::TurnFinished));
            let history = session.tui_history().unwrap();
            assert!(history
                .iter()
                .any(|message| message.text == "a fresh prompt"));
            assert!(!history
                .iter()
                .any(|message| message.text == "cancel this turn"));
            session.shutdown().await;
        })
        .await;
}
