use super::{Effect, Overlay};
use crate::store::AgentProfile;
use crate::tui::profile_action::{validate_action, ProfileAction, ProfileResult};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Debug, Default)]
pub struct Editor {
    pub fields: [String; 4],
    pub field: usize,
    pub cursor: usize,
    pub editing: bool,
    pub revision: [u8; 32],
    pub pending: bool,
    pub error: String,
}

impl Editor {
    pub fn insert(&mut self, text: &str) {
        if self.pending {
            return;
        }
        let value = &mut self.fields[self.field];
        if text.len() + value.len() > 65536 {
            self.error = "Field exceeds 64 KiB. Shorten the text.".into();
            return;
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if text
            .chars()
            .any(|c| c.is_control() && !(self.field >= 2 && matches!(c, '\n' | '\t')))
        {
            self.error = "Invalid control character or multiline name/ID.".into();
            return;
        }
        self.error.clear();
        value.insert_str(self.cursor, &text);
        self.cursor += text.len();
    }

    fn save(&mut self) -> Vec<Effect> {
        let [profile_id, name, system_prompt, worker_preamble] = self.fields.clone();
        let profile = AgentProfile {
            profile_id,
            name,
            system_prompt,
            worker_preamble,
        };
        let action = if self.editing {
            ProfileAction::Edit(profile, self.revision)
        } else {
            ProfileAction::Create(profile)
        };
        if let Err(message) = validate_action(&action) {
            self.error = message;
            return vec![];
        }
        self.pending = true;
        self.error.clear();
        vec![Effect::ProfileAction(action)]
    }

    fn key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let text = &mut self.fields[self.field];
        let prev = text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        let next = self.cursor + text[self.cursor..].chars().next().map_or(0, char::len_utf8);
        match key.code {
            KeyCode::Char('s') if ctrl => return self.save(),
            KeyCode::Char('u') if ctrl => {
                text.clear();
                self.cursor = 0;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                let first = usize::from(self.editing);
                self.field = if key.code == KeyCode::BackTab {
                    if self.field == first {
                        3
                    } else {
                        self.field - 1
                    }
                } else if self.field == 3 {
                    first
                } else {
                    self.field + 1
                };
                self.cursor = self.fields[self.field].len();
            }
            KeyCode::Left => self.cursor = prev,
            KeyCode::Right => self.cursor = next,
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = text.len(),
            KeyCode::Backspace => {
                text.drain(prev..self.cursor);
                self.cursor = prev;
            }
            KeyCode::Delete => {
                text.drain(self.cursor..next);
            }
            KeyCode::Enter if self.field >= 2 => self.insert("\n"),
            KeyCode::Char(c) if !ctrl => self.insert(&c.to_string()),
            _ => {}
        }
        vec![]
    }
}

pub(super) fn editor_key(editor: &mut Option<Box<Editor>>, key: KeyEvent) -> Vec<Effect> {
    if let Some(form) = editor {
        if !form.pending {
            if key.code == KeyCode::Esc
                || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
            {
                *editor = None;
            } else {
                return form.key(key);
            }
        }
    }
    vec![]
}

impl super::App {
    pub(super) fn profile_result(&mut self, result: ProfileResult) {
        let Some(Overlay::Profiles {
            ids,
            selected,
            editor,
            ..
        }) = &mut self.overlay
        else {
            return;
        };
        let Some(form) = editor else { return };
        if !form.pending {
            return;
        }
        match result {
            ProfileResult::Loaded(p) => {
                form.revision = p.revision();
                form.fields = [p.profile_id, p.name, p.system_prompt, p.worker_preamble];
                form.field = 1;
                form.cursor = form.fields[1].len();
                form.pending = false;
            }
            ProfileResult::Error(error) => {
                if form.editing && form.fields[0].is_empty() {
                    *editor = None;
                    self.overlay = None;
                    self.push_notice(error);
                } else {
                    form.pending = false;
                    form.error = error;
                }
            }
            ProfileResult::Saved(id) => {
                *selected = ids.binary_search(&id).unwrap_or_else(|index| {
                    ids.insert(index, id);
                    index
                });
                *editor = None;
            }
        }
    }
}
