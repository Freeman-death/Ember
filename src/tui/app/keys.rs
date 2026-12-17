use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::{Effect, ModelItem, ModelPicker, Overlay};

enum PickerKeyOutcome {
    Closed,
    Selected(ModelItem),
    Continue,
}

enum ListKeyOutcome {
    Closed,
    Enter,
    Continue,
}

enum MemoryKeyOutcome {
    Closed,
    PurgeSelected,
    Continue,
}

/// Shared scroll-overlay keys (Help/Context/Usage/Lines had identical
/// arms): Esc / ctrl+c close, arrows/`j`/`k` scroll by one, PgUp/PgDn
/// by ten. Returns true when the overlay should close.
fn scroll_overlay_key(scroll: &mut u16, key: KeyEvent, ctrl: bool) -> bool {
    match key.code {
        KeyCode::Esc => true,
        KeyCode::Up | KeyCode::Char('k') => {
            *scroll = scroll.saturating_sub(1);
            false
        }
        KeyCode::Down | KeyCode::Char('j') => {
            *scroll = scroll.saturating_add(1);
            false
        }
        KeyCode::PageUp => {
            *scroll = scroll.saturating_sub(10);
            false
        }
        KeyCode::PageDown => {
            *scroll = scroll.saturating_add(10);
            false
        }
        KeyCode::Char('c') if ctrl => true,
        _ => false,
    }
}

/// `/model` picker keys: Esc closes, Enter selects the highlighted
/// item (when one exists), arrows move, typing refilters.
fn model_picker_key(picker: &mut ModelPicker, key: KeyEvent, ctrl: bool) -> PickerKeyOutcome {
    match key.code {
        KeyCode::Esc => PickerKeyOutcome::Closed,
        KeyCode::Enter => match picker.selected_item().cloned() {
            Some(item) => PickerKeyOutcome::Selected(item),
            None => PickerKeyOutcome::Continue,
        },
        KeyCode::Up | KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            picker.selected = picker.selected.saturating_sub(1);
            PickerKeyOutcome::Continue
        }
        KeyCode::Up => {
            picker.selected = picker.selected.saturating_sub(1);
            PickerKeyOutcome::Continue
        }
        KeyCode::Down => {
            if picker.selected + 1 < picker.filtered.len() {
                picker.selected += 1;
            }
            PickerKeyOutcome::Continue
        }
        KeyCode::Backspace => {
            picker.query.pop();
            picker.refilter();
            PickerKeyOutcome::Continue
        }
        KeyCode::Char(c) if !ctrl => {
            picker.query.push(c);
            picker.refilter();
            PickerKeyOutcome::Continue
        }
        _ => PickerKeyOutcome::Continue,
    }
}

/// `/sessions` list keys: Esc/ctrl+c close, arrows move, Enter picks.
fn sessions_overlay_key(
    selected: &mut usize,
    len: usize,
    key: KeyEvent,
    ctrl: bool,
) -> ListKeyOutcome {
    match key.code {
        KeyCode::Esc => ListKeyOutcome::Closed,
        KeyCode::Up | KeyCode::Char('k') => {
            *selected = selected.saturating_sub(1);
            ListKeyOutcome::Continue
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if *selected + 1 < len {
                *selected += 1;
            }
            ListKeyOutcome::Continue
        }
        KeyCode::Enter => ListKeyOutcome::Enter,
        KeyCode::Char('c') if ctrl => ListKeyOutcome::Closed,
        _ => ListKeyOutcome::Continue,
    }
}

/// `/memory` list keys: Esc/ctrl+c close, arrows move (collapsing any
/// expansion), Enter toggles expansion, `p` purges the selected row.
fn memory_overlay_key(
    selected: &mut usize,
    expanded: &mut bool,
    len: usize,
    key: KeyEvent,
    ctrl: bool,
) -> MemoryKeyOutcome {
    match key.code {
        KeyCode::Esc => MemoryKeyOutcome::Closed,
        KeyCode::Up | KeyCode::Char('k') => {
            *selected = selected.saturating_sub(1);
            *expanded = false;
            MemoryKeyOutcome::Continue
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if *selected + 1 < len {
                *selected += 1;
            }
            *expanded = false;
            MemoryKeyOutcome::Continue
        }
        KeyCode::Enter => {
            *expanded = !*expanded;
            MemoryKeyOutcome::Continue
        }
        KeyCode::Char('p') if !ctrl => MemoryKeyOutcome::PurgeSelected,
        KeyCode::Char('c') if ctrl => MemoryKeyOutcome::Closed,
        _ => MemoryKeyOutcome::Continue,
    }
}

impl super::App {
    pub fn update_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if let Some(effects) = self.handle_approval_key(key, ctrl) {
            return effects;
        }
        // Overlay keys first (depth 1; esc always returns).
        if self.overlay.is_some() {
            return self.update_overlay_key(key);
        }
        if let Some(effects) = self.handle_busy_key(key, ctrl) {
            return effects;
        }
        if let Some(effects) = self.handle_alt_key(alt, key) {
            return effects;
        }
        self.handle_input_key(key, ctrl)
    }

    /// Approval dialog is modal over the transcript (D3): `y`
    /// approves when the request can be reviewed. Esc, n and ctrl+c deny.
    fn handle_approval_key(&mut self, key: KeyEvent, ctrl: bool) -> Option<Vec<Effect>> {
        self.approval.as_ref()?;
        let delta = match key.code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            KeyCode::PageUp => -5,
            KeyCode::PageDown => 5,
            _ => 0,
        };
        if delta != 0 {
            self.approval_scroll = self
                .approval_scroll
                .saturating_add_signed(delta)
                .min(crate::tui::render::approval_scroll_limit(self));
            return Some(Vec::new());
        }
        let allow = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y')
                if !ctrl && crate::tui::render::approval_fits(self) =>
            {
                Some(true)
            }
            KeyCode::Char('n') | KeyCode::Char('N') if !ctrl => Some(false),
            KeyCode::Esc => Some(false),
            KeyCode::Char('c') if ctrl => Some(false),
            _ => None,
        };
        let Some(allow) = allow else {
            return Some(Vec::new());
        };
        self.approval = None;
        Some(vec![Effect::ApprovalDecision(allow)])
    }

    /// While a turn streams: ctrl+c interrupts (§5), ctrl+g/ctrl+o
    /// toggle their targets; everything else is inert.
    fn handle_busy_key(&mut self, key: KeyEvent, ctrl: bool) -> Option<Vec<Effect>> {
        if !self.busy {
            return None;
        }
        Some(match key.code {
            KeyCode::Char('c') if ctrl && !self.cancelling => {
                self.cancelling = true;
                vec![Effect::Interrupt]
            }
            KeyCode::Char('g') if ctrl => {
                self.show_thinking = !self.show_thinking;
                Vec::new()
            }
            KeyCode::Char('o') if ctrl => {
                self.show_tool_detail = !self.show_tool_detail;
                Vec::new()
            }
            _ => Vec::new(),
        })
    }

    fn handle_alt_key(&mut self, alt: bool, key: KeyEvent) -> Option<Vec<Effect>> {
        if !alt {
            return None;
        }
        match key.code {
            KeyCode::Char('m') | KeyCode::Char('M') => self.open_model(),
            KeyCode::Char('c') | KeyCode::Char('C') => self.open_context(),
            KeyCode::Char('u') | KeyCode::Char('U') => self.open_usage(),
            KeyCode::Char('s') | KeyCode::Char('S') => self.open_sessions(),
            KeyCode::Char('r') | KeyCode::Char('R') => self.open_memory(),
            _ => {}
        }
        Some(Vec::new())
    }

    /// Idle (not busy, no overlay/approval) prompt keys.
    fn handle_input_key(&mut self, key: KeyEvent, ctrl: bool) -> Vec<Effect> {
        match key.code {
            KeyCode::Char('c') if ctrl => return self.ctrl_c_key(),
            KeyCode::Char('d') if ctrl && self.input.is_empty() => return vec![Effect::Quit],
            KeyCode::Char('l') if ctrl => {
                self.transcript.clear();
                self.scroll = 0;
                return Vec::new();
            }
            KeyCode::Char('g') if ctrl => {
                self.show_thinking = !self.show_thinking;
                return Vec::new();
            }
            KeyCode::Char('o') if ctrl => {
                self.show_tool_detail = !self.show_tool_detail;
                return Vec::new();
            }
            KeyCode::Char('?') if self.input.is_empty() && !ctrl => {
                self.open_help();
                return Vec::new();
            }
            _ => {}
        }
        match key.code {
            KeyCode::Enter => self.handle_enter_key(key),
            KeyCode::Tab if self.menu_active() => self.menu_confirm(false),
            KeyCode::Esc => {
                self.menu_dismissed = true;
                Vec::new()
            }
            KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End => {
                if matches!(key.code, KeyCode::Backspace | KeyCode::Delete) {
                    self.menu_selected = 0;
                    self.menu_dismissed = false;
                }
                self.handle_editing_key(key.code)
            }
            KeyCode::PageUp | KeyCode::PageDown => self.handle_scroll_key(key.code),
            KeyCode::Up | KeyCode::Down => self.handle_navigation_key(key.code),
            KeyCode::Char(c) if !ctrl => {
                self.insert_char(c);
                self.menu_dismissed = false;
                self.menu_selected = 0;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn ctrl_c_key(&mut self) -> Vec<Effect> {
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

    fn handle_enter_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            self.insert_str("\n");
            return Vec::new();
        }
        if self.menu_active() {
            return self.menu_confirm(true);
        }
        self.submit()
    }

    fn handle_editing_key(&mut self, code: KeyCode) -> Vec<Effect> {
        match code {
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
            _ => Vec::new(),
        }
    }

    fn handle_scroll_key(&mut self, code: KeyCode) -> Vec<Effect> {
        match code {
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            _ => {}
        }
        Vec::new()
    }

    /// Up/Down outside the picker: menu navigation first, then
    /// input history. PageUp/PageDown scroll the transcript.
    fn handle_navigation_key(&mut self, code: KeyCode) -> Vec<Effect> {
        match code {
            KeyCode::Up => {
                if self.menu_active() {
                    let n = self.menu_matches().len();
                    if self.menu_selected > 0 {
                        self.menu_selected -= 1;
                    } else {
                        self.menu_selected = n.saturating_sub(1);
                    }
                } else {
                    self.history_move(-1);
                }
            }
            KeyCode::Down => {
                if self.menu_active() {
                    let n = self.menu_matches().len();
                    self.menu_selected = if self.menu_selected + 1 < n {
                        self.menu_selected + 1
                    } else {
                        0
                    };
                } else {
                    self.history_move(1);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn update_overlay_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.overlay {
            Some(Overlay::Help { scroll }) => {
                if scroll_overlay_key(scroll, key, ctrl) {
                    self.overlay = None;
                } else {
                    let (width, height) = self.viewport;
                    *scroll = (*scroll).min(crate::tui::render::help_scroll_limit(width, height));
                }
            }
            Some(Overlay::Context { scroll })
            | Some(Overlay::Usage { scroll })
            | Some(Overlay::Lines { scroll, .. }) => {
                if scroll_overlay_key(scroll, key, ctrl) {
                    self.overlay = None;
                }
            }
            Some(Overlay::Model(picker)) => match model_picker_key(picker, key, ctrl) {
                PickerKeyOutcome::Closed => self.overlay = None,
                PickerKeyOutcome::Selected(item) => {
                    self.overlay = None;
                    self.model_label = item.model_id.clone();
                    self.context_limit = item.context_limit.filter(|&n| n > 0);
                    return vec![Effect::PersistModel {
                        provider_id: item.provider_id,
                        model_id: item.model_id,
                        context_limit: item.context_limit,
                    }];
                }
                PickerKeyOutcome::Continue => {}
            },
            Some(Overlay::Profiles { .. }) => return self.profile_key(key, ctrl),
            Some(Overlay::Sessions { selected }) => {
                match sessions_overlay_key(selected, self.sessions.len(), key, ctrl) {
                    ListKeyOutcome::Closed => self.overlay = None,
                    ListKeyOutcome::Enter => {
                        if let Some(item) = self.sessions.get(*selected).cloned() {
                            self.overlay = None;
                            return vec![Effect::ResumeSession(item.id)];
                        }
                    }
                    ListKeyOutcome::Continue => {}
                }
            }
            Some(Overlay::Memory { selected, expanded }) => {
                match memory_overlay_key(selected, expanded, self.memory_items.len(), key, ctrl) {
                    MemoryKeyOutcome::Closed => self.overlay = None,
                    MemoryKeyOutcome::PurgeSelected => {
                        if let Some(item) = self.memory_items.get(*selected) {
                            return vec![Effect::PurgeMemory(item.id)];
                        }
                    }
                    MemoryKeyOutcome::Continue => {}
                }
            }
            None => {}
        }
        Vec::new()
    }
}

impl super::App {
    fn profile_key(&mut self, key: KeyEvent, ctrl: bool) -> Vec<Effect> {
        let Some(Overlay::Profiles {
            ids,
            selected,
            editor,
            ..
        }) = &mut self.overlay
        else {
            return vec![];
        };

        if editor.is_some() {
            return super::profile::editor_key(editor, key);
        }
        if !ctrl && !ids.is_empty() {
            if key.code == KeyCode::Char('n') {
                *editor = Some(Box::default());
                return vec![];
            }
            if key.code == KeyCode::Char('e') {
                if let Some(id) = ids.get(*selected) {
                    *editor = Some(Box::new(super::profile::Editor {
                        editing: true,
                        pending: true,
                        ..Default::default()
                    }));
                    return vec![Effect::ProfileAction(
                        crate::tui::profile_action::ProfileAction::Load(id.clone()),
                    )];
                }
            }
        }
        match sessions_overlay_key(selected, ids.len(), key, ctrl) {
            ListKeyOutcome::Closed => self.overlay = None,
            ListKeyOutcome::Enter => {
                if let Some(id) = ids.get(*selected).cloned() {
                    self.overlay = None;
                    return vec![Effect::SwitchProfile(id)];
                }
            }
            ListKeyOutcome::Continue => {}
        }

        vec![]
    }
}
