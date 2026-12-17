//! Profile form validation is shared by the picker and the executing host.
use crate::agent::Session;
use crate::store::{AgentProfile, Db, SqliteStoreError};
use serde::{Deserialize, Serialize};

// Reserve space for the daemon request envelope and attachment identifiers.
const ACTION_LIMIT: usize = 56 * 1024;
const TOO_LARGE: &str = "Profile exceeds the 56 KiB encoded form limit. Use ember profile edit.";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ProfileAction {
    Load(String),
    Create(AgentProfile),
    Edit(AgentProfile, [u8; 32]),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ProfileResult {
    Loaded(AgentProfile),
    Saved(String),
    Error(String),
}

pub fn validate_action(action: &ProfileAction) -> Result<(), String> {
    let id = match action {
        ProfileAction::Load(id) => id,
        ProfileAction::Create(p) | ProfileAction::Edit(p, _) => &p.profile_id,
    };
    if id.trim().is_empty() || id.len() > 4096 || id.contains(char::is_control) {
        return Err("Enter a profile ID of up to 4096 bytes without control characters.".into());
    }
    let creating = matches!(action, ProfileAction::Create(_));
    if creating && id.starts_with('-') {
        return Err("Choose an ID that does not start with a dash.".into());
    }
    if let ProfileAction::Create(p) | ProfileAction::Edit(p, _) = action {
        if !(creating && p.name.is_empty())
            && (p.name.trim().is_empty() || p.name.contains(char::is_control))
        {
            return Err("Enter a single-line profile name.".into());
        }
        if p.system_prompt.trim().is_empty() || p.system_prompt.contains('\0') {
            return Err("Enter a system prompt without NUL characters.".into());
        }
        if !(creating && p.worker_preamble.is_empty())
            && (p.worker_preamble.trim().is_empty() || p.worker_preamble.contains('\0'))
        {
            return Err("Enter worker instructions without NUL characters.".into());
        }
        if [id, &p.name, &p.system_prompt, &p.worker_preamble]
            .iter()
            .any(|s| s.len() > ACTION_LIMIT)
        {
            return Err(TOO_LARGE.into());
        }
    }
    if serde_json::to_vec(action)
        .map_err(|_| "Cannot encode profile.")?
        .len()
        > ACTION_LIMIT
    {
        return Err(TOO_LARGE.into());
    }
    Ok(())
}

pub fn profile_action(session: &Session, action: &ProfileAction) -> ProfileResult {
    execute(&session.db, action).unwrap_or_else(ProfileResult::Error)
}

fn execute(db: &Db, action: &ProfileAction) -> Result<ProfileResult, String> {
    validate_action(action)?;
    match action {
        ProfileAction::Load(id) => {
            let profile = db.editor_profile(id).map_err(|error| match error {
                SqliteStoreError::ResponseTooLarge => {
                    "Profile too large. Use ember profile edit.".into()
                }
                _ => error.to_string(),
            })?;
            Ok(ProfileResult::Loaded(profile))
        }
        ProfileAction::Create(p) => {
            let name = if p.name.is_empty() {
                &p.profile_id
            } else {
                &p.name
            };
            let worker = (!p.worker_preamble.is_empty()).then_some(p.worker_preamble.as_str());
            db.create_picker_profile(&p.profile_id, name, &p.system_prompt, worker)
                .map_err(|e| match e {
                    SqliteStoreError::ResponseTooLarge => "Profile list limit reached. Choose a shorter ID or edit an existing profile.".into(),
                    _ => e.to_string(),
                })?;
            Ok(ProfileResult::Saved(p.profile_id.clone()))
        }
        ProfileAction::Edit(p, revision) => {
            db.save_editor_profile(p, revision)
                .map_err(|e| e.to_string())?;
            Ok(ProfileResult::Saved(p.profile_id.clone()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_round_trip_keeps_selection_and_rejects_duplicate_or_blank_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("ember.db")).unwrap();
        let default = db.agent_profile("default").unwrap();
        let mut draft = AgentProfile {
            profile_id: "focused".into(),
            name: String::new(),
            system_prompt: "Focus\nRésumé".into(),
            worker_preamble: String::new(),
        };
        let create = ProfileAction::Create(draft.clone());
        assert_eq!(
            execute(&db, &create).unwrap(),
            ProfileResult::Saved("focused".into())
        );
        assert!(execute(&db, &create).is_err());
        draft.name = "focused".into();
        draft.worker_preamble = default.worker_preamble;
        let load = ProfileAction::Load("focused".into());
        assert_eq!(
            execute(&db, &load).unwrap(),
            ProfileResult::Loaded(draft.clone())
        );
        let revision = draft.revision();
        draft.worker_preamble = "Read carefully".into();
        execute(&db, &ProfileAction::Edit(draft.clone(), revision)).unwrap();
        let mut invalid = draft.clone();
        invalid.system_prompt = " ".into();
        assert!(execute(&db, &ProfileAction::Edit(invalid, draft.revision())).is_err());
        assert_eq!(execute(&db, &load).unwrap(), ProfileResult::Loaded(draft));
        assert_eq!(db.selected_agent_profile_id().unwrap(), "default");
    }

    #[test]
    fn stale_form_cannot_overwrite_a_concurrent_cli_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ember.db");
        let db = Db::open(&path).unwrap();
        let mut draft = db.editor_profile("default").unwrap();
        let revision = draft.revision();
        draft.name = "New name".into();
        let other = Db::open(&path).unwrap();
        other
            .edit_agent_profile("default", None, Some("Newer prompt"), None)
            .unwrap();
        let newer = other.agent_profile("default").unwrap();
        assert!(execute(&db, &ProfileAction::Edit(draft, revision)).is_err());
        assert_eq!(db.agent_profile("default").unwrap(), newer);
    }

    #[test]
    fn oversized_encoded_edit_preserves_original_profile() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("ember.db")).unwrap();
        let original = db.agent_profile("default").unwrap();
        let mut edited = original.clone();
        edited.system_prompt = "line\n".repeat(10000);
        assert_eq!(
            execute(&db, &ProfileAction::Edit(edited, original.revision())),
            Err(TOO_LARGE.into())
        );
        assert_eq!(db.agent_profile("default").unwrap(), original);
    }
}
