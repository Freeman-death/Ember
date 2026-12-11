use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::{Effect, Overlay};

impl super::App {
    pub fn update_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        // Approval dialog is modal over the transcript (D3): `y`
        // approves; `n`, Esc, and ctrl+c deny fail-closed. Any other
        // key is inert while a decision is pending.
        if self.approval.is_some() {
            let allow = match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') if !ctrl => Some(true),
                KeyCode::Char('n') | KeyCode::Char('N') if !ctrl => Some(false),
                KeyCode::Esc => Some(false),
                KeyCode::Char('c') if ctrl => Some(false),
                _ => None,
            };
            if let Some(allow) = allow {
                self.approval = None;
                return vec![Effect::ApprovalDecision(allow)];
            }
            return Vec::new();
        }

        // Overlay keys first (depth 1; esc always returns).
        if self.overlay.is_some() {
            return self.update_overlay_key(key);
        }

        // While a turn streams: ctrl+c interrupts (§5), ctrl+g/ctrl+o
        // toggle their targets; everything else is inert.
        if self.busy {
            return match key.code {
                KeyCode::Char('c') if ctrl => vec![Effect::Interrupt],
                KeyCode::Char('g') if ctrl => {
                    self.show_thinking = !self.show_thinking;
                    Vec::new()
                }
                KeyCode::Char('o') if ctrl => {
                    self.show_tool_detail = !self.show_tool_detail;
                    Vec::new()
                }
                _ => Vec::new(),
            };
        }

        if alt {
            match key.code {
                KeyCode::Char('m') | KeyCode::Char('M') => {
                    self.open_model();
                    return Vec::new();
                }
                KeyCode::Char('c') | KeyCode::Char('C') => {
                    self.open_context();
                    return Vec::new();
                }
                KeyCode::Char('u') | KeyCode::Char('U') => {
                    self.open_usage();
                    return Vec::new();
                }
                KeyCode::Char('s') | KeyCode::Char('S') => {
                    self.open_sessions();
                    return Vec::new();
                }
                KeyCode::Char('r') | KeyCode::Char('R') => {
                    self.open_memory();
                    return Vec::new();
                }
                _ => return Vec::new(),
            }
        }

        match key.code {
            KeyCode::Char('c') if ctrl => {
                let now = self.clock.now();
                let second = self
                    .last_ctrl_c
                    .map(|t| now.duration_since(t) <= Duration::from_secs(1))
                    .unwrap_or(false);
                if second {
                    return vec![Effect::Quit];
                }
                self.last_ctrl_c = Some(now);
                self.input.clear();
                self.cursor = 0;
                Vec::new()
            }
            KeyCode::Char('d') if ctrl && self.input.is_empty() => vec![Effect::Quit],
            KeyCode::Char('l') if ctrl => {
                self.transcript.clear();
                self.scroll = 0;
                Vec::new()
            }
            KeyCode::Char('g') if ctrl => {
                self.show_thinking = !self.show_thinking;
                Vec::new()
            }
            KeyCode::Char('o') if ctrl => {
                self.show_tool_detail = !self.show_tool_detail;
                Vec::new()
            }
            KeyCode::Char('?') if self.input.is_empty() && !ctrl => {
                self.open_help();
                Vec::new()
            }
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.insert_str("\n");
                    return Vec::new();
                }
                if self.menu_active() {
                    return self.menu_confirm();
                }
                self.submit()
            }
            KeyCode::Esc => {
                self.menu_dismissed = true;
                Vec::new()
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let prev = self.input[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    self.input.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                }
                Vec::new()
            }
            KeyCode::Delete => {
                if self.cursor < self.input.len() {
                    let next = self.input[self.cursor..]
                        .char_indices()
                        .nth(1)
                        .map(|(i, _)| self.cursor + i)
                        .unwrap_or(self.input.len());
                    self.input.replace_range(self.cursor..next, "");
                }
                Vec::new()
            }
            KeyCode::Left => {
                if self.cursor > 0 {
                    self.cursor = self.input[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                }
                Vec::new()
            }
            KeyCode::Right => {
                if self.cursor < self.input.len() {
                    self.cursor += self.input[self.cursor..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(0);
                }
                Vec::new()
            }
            KeyCode::Home => {
                self.cursor = 0;
                Vec::new()
            }
            KeyCode::End => {
                self.cursor = self.input.len();
                Vec::new()
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(10);
                Vec::new()
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(10);
                Vec::new()
            }
            KeyCode::Up => {
                if self.menu_active() {
                    let n = self.menu_matches().len();
                    if self.menu_selected > 0 {
                        self.menu_selected -= 1;
                    } else {
                        self.menu_selected = n.saturating_sub(1);
                    }
                } else if self.input.is_empty() {
                    self.scroll = self.scroll.saturating_add(1);
                } else {
                    self.history_move(-1);
                }
                Vec::new()
            }
            KeyCode::Down => {
                if self.menu_active() {
                    let n = self.menu_matches().len();
                    self.menu_selected = if self.menu_selected + 1 < n {
                        self.menu_selected + 1
                    } else {
                        0
                    };
                } else if self.input.is_empty() {
                    self.scroll = self.scroll.saturating_sub(1);
                } else {
                    self.history_move(1);
                }
                Vec::new()
            }
            KeyCode::Char(c) if !ctrl => {
                self.insert_char(c);
                self.menu_dismissed = false;
                self.menu_selected = 0;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
    fn update_overlay_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.overlay {
            Some(Overlay::Help { scroll }) => match key.code {
                KeyCode::Esc => self.overlay = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                KeyCode::Char('c') if ctrl => self.overlay = None,
                _ => {}
            },
            Some(Overlay::Model(picker)) => match key.code {
                KeyCode::Esc => self.overlay = None,
                KeyCode::Enter => {
                    if let Some(item) = picker.selected_item().cloned() {
                        self.overlay = None;
                        self.model_label = item.model_id.clone();
                        self.context_limit = item.context_limit.filter(|&n| n > 0);
                        return vec![Effect::PersistModel {
                            provider_id: item.provider_id,
                            model_id: item.model_id,
                            context_limit: item.context_limit,
                        }];
                    }
                }
                KeyCode::Up | KeyCode::Char('k')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    picker.selected = picker.selected.saturating_sub(1);
                }
                KeyCode::Up => {
                    picker.selected = picker.selected.saturating_sub(1);
                }
                KeyCode::Down => {
                    if picker.selected + 1 < picker.filtered.len() {
                        picker.selected += 1;
                    }
                }
                KeyCode::Backspace => {
                    picker.query.pop();
                    picker.refilter();
                }
                KeyCode::Char(c) if !ctrl => {
                    picker.query.push(c);
                    picker.refilter();
                }
                _ => {}
            },
            Some(Overlay::Context { scroll }) | Some(Overlay::Usage { scroll }) => match key.code {
                KeyCode::Esc => self.overlay = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                KeyCode::Char('c') if ctrl => self.overlay = None,
                _ => {}
            },
            Some(Overlay::Lines { scroll, .. }) => match key.code {
                KeyCode::Esc => self.overlay = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                KeyCode::Char('c') if ctrl => self.overlay = None,
                _ => {}
            },
            Some(Overlay::Sessions { selected }) => match key.code {
                KeyCode::Esc => self.overlay = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < self.sessions.len() {
                        *selected += 1;
                    }
                }
                KeyCode::Enter => {
                    if let Some(item) = self.sessions.get(*selected).cloned() {
                        self.overlay = None;
                        return vec![Effect::ResumeSession(item.id)];
                    }
                }
                KeyCode::Char('c') if ctrl => self.overlay = None,
                _ => {}
            },
            Some(Overlay::Memory { selected, expanded }) => match key.code {
                KeyCode::Esc => self.overlay = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                    *expanded = false;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < self.memory_items.len() {
                        *selected += 1;
                    }
                    *expanded = false;
                }
                KeyCode::Enter => {
                    *expanded = !*expanded;
                }
                KeyCode::Char('p') if !ctrl => {
                    if let Some(item) = self.memory_items.get(*selected) {
                        return vec![Effect::PurgeMemory(item.id)];
                    }
                }
                KeyCode::Char('c') if ctrl => self.overlay = None,
                _ => {}
            },
            None => {}
        }
        Vec::new()
    }
}
