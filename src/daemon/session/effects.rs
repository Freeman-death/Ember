use super::SessionHub;
use crate::{agent::Session, daemon::protocol::UiEventWire, tui::Effect};
use std::sync::Arc;

/// Idle-effect handling against the daemon session. Mirrors the
/// in-process host's `handle_idle_effect` notices/semantics exactly;
/// notices travel as `UiEvent`s to the attached driver.
pub(super) async fn handle_effect(session: &Option<Session>, eff: Effect, hub: &Arc<SessionHub>) {
    let notice = |text: String| {
        hub.send_ui(UiEventWire::Notice { text });
    };
    match eff {
        Effect::PersistModel {
            provider_id,
            model_id,
            ..
        } => {
            if let Some(s) = session {
                if let Ok(mut guard) = s.selection.lock() {
                    guard.provider_id = provider_id.clone();
                    guard.model_id = Some(model_id.clone());
                }
                s.config.update_settings(|settings| {
                    settings.provider_id = Some(provider_id.clone());
                    settings.model_id = Some(model_id.clone());
                });
            }
        }
        Effect::ResumeSession(id) => {
            if let Some(s) = session {
                s.config
                    .update_settings(|st| st.thread_id = Some(id.clone()));
            }
            let short: String = id.chars().take(8).collect();
            notice(format!(
                "session {short} saved — restart Ember to resume it (in-process switch not supported)"
            ));
        }
        Effect::NewThread => {
            if let Some(s) = session {
                s.config.update_settings(|st| st.thread_id = None);
            }
            notice(
                "saved thread cleared — restart Ember for a new thread (history kept)".to_string(),
            );
        }
        Effect::StopChild(id) => {
            if let Some(s) = session {
                match s.stop_child(&id, "stopped by user via /stop").await {
                    Ok(true) => notice(format!("stopped child {id}")),
                    Ok(false) => notice(format!("child {id} was already closed")),
                    Err(e) => notice(format!("failed to stop child {id}: {e}")),
                }
            }
        }
        Effect::PurgeThread(id) => {
            if let Some(s) = session {
                match s.purge_thread_scope(&id) {
                    Ok(_) => notice(format!("purged thread {id} (tombstoned)")),
                    Err(e) => notice(format!("failed to purge thread {id}: {e}")),
                }
            }
        }
        Effect::ActivateSkill(name) => {
            if let Some(s) = session {
                match s.activate_skill_for_current_thread(&name) {
                    Ok(true) => notice(format!(
                        "skill {name} activated for this thread; applies from next resolve"
                    )),
                    Ok(false) => notice(format!("skill {name} is already active for this thread")),
                    Err(e) => notice(format!("failed to activate skill {name}: {e}")),
                }
            }
        }
        Effect::PurgeMemory(id) => {
            notice(format!(
                "memory row {id}: per-row purge unavailable (no tombstone API for single rows; /purge <thread> purges a whole scope)"
            ));
        }
        Effect::SendPrompt(_) | Effect::Quit | Effect::Interrupt | Effect::ApprovalDecision(_) => {}
    }
}
