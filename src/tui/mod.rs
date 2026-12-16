//! Terminal presentation layer (P4).
//!
//! M1: [`events`] + [`plain_sink::PlainSink`] (legacy byte parity, T7).
//! M2: [`app::App`] pure state machine (no I/O, [`app::Clock`]) +
//! [`render::render`] pure `(&App, Rect) -> Buffer`: Devin frame, ASCII
//! EMBER logo only, bare `› ` prompt, model-only bottom line (+ctx
//! meter when limit known, D2), overlay framework (depth 1), `/help`
//! + `/model` overlays. Host loop in `main.rs` (TTY gate).
//!
//! Binding design contract for later slices (owner-approved r3,
//! `docs/design/p4-showcases/SHOWCASES.md`): freestyle monochrome ONLY
//! (no hue/orange anywhere; emphasis = inversion/bold/density), ASCII-art
//! EMBER logo only top-left (no title/version/workspace·model line under
//! it), bare `› ` prompt with empty-draft guidance above, no bottom-right `/help`
//! hint, no caption/annotation text inside any frame, ctx meter shows
//! `0%` from session start when the limit is known (hidden when unknown),
//! approval `esc` = deny fail-closed. These govern M2+ rendering and are
//! recorded here so M1 does not silently resurrect the P4 §1.4 palette.

pub mod app;
pub mod approver;
pub mod events;
pub mod plain_sink;
pub mod profile_action;
pub mod render;

pub use app::{
    format_context_len, App, AppConfig, AppInput, Clock, ContextSegment, ContextSnapshot, Effect,
    FakeClock, MemoryItem, ModelItem, RealClock, SessionItem,
};
pub use approver::{ApprovalSlot, TuiApprover};
pub use events::{HistoryMessage, UiEvent, UiSink, UsageExtra};
pub use render::render as render_frame;

/// Host-side selection shared by the daemon and the in-process driver.
/// Refresh context only after a successful profile or conversation change.
pub async fn selection_effect(
    session: &mut crate::agent::Session,
    effect: &Effect,
) -> (UiEvent, bool) {
    match effect {
        Effect::ProfileAction(action) => {
            let result = profile_action::profile_action(session, action);
            let refresh = matches!(result, profile_action::ProfileResult::Saved(_));
            (UiEvent::ProfileResult(result), refresh)
        }
        Effect::ListProfiles => {
            let active = session.profile_id();
            match session.db.profile_picker_ids() {
                Ok(ids) if active.len() <= 4096 => (UiEvent::Profiles { ids, active }, false),
                _ => (UiEvent::ProfilesUnavailable, false),
            }
        }
        Effect::SwitchProfile(id) => match session.switch_profile(id).await {
            Ok(()) => (
                UiEvent::Notice(format!("Active profile: {}", id.escape_debug())),
                true,
            ),
            Err(error) => (
                UiEvent::Notice(format!("Could not switch profiles. {error}")),
                false,
            ),
        },
        Effect::ResumeSession(_) | Effect::NewThread => {
            let target = match effect {
                Effect::ResumeSession(id) => Some(id.as_str()),
                _ => None,
            };
            match session.select_tui_thread(target).await {
                Ok(messages) => (UiEvent::SessionHistory(messages), true),
                Err(error) => (
                    UiEvent::Notice(format!("Could not switch sessions. {error}")),
                    false,
                ),
            }
        }
        _ => (UiEvent::Notice("Invalid selection.".into()), false),
    }
}
