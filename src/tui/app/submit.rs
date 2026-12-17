use super::{Effect, TranscriptLine, COMMANDS_WITH_ARGS};

fn lines_or_fallback(supplied: &[String], fallback: &str) -> Vec<String> {
    if supplied.is_empty() {
        vec![fallback.to_string()]
    } else {
        supplied.to_vec()
    }
}

impl super::App {
    /// Confirm the selected menu row: arg-taking commands complete
    /// the input (`/stop `); others replace input and submit.
    pub(super) fn menu_confirm(&mut self, execute: bool) -> Vec<Effect> {
        let matches = self.menu_matches();
        let Some(cmd) = matches.get(self.menu_selected).copied() else {
            return Vec::new();
        };
        let bare = cmd.split(' ').next().unwrap_or(cmd);
        if !(execute && bare == self.input || crate::tui::render::command_menu_can_display(self)) {
            return Vec::new();
        }
        self.menu_dismissed = true;
        if COMMANDS_WITH_ARGS.contains(&bare) {
            self.input = format!("{bare} ");
            self.cursor = self.input.len();
            Vec::new()
        } else {
            self.input = bare.to_string();
            self.cursor = self.input.len();
            if execute {
                self.submit()
            } else {
                Vec::new()
            }
        }
    }

    pub(super) fn submit(&mut self) -> Vec<Effect> {
        if self.input.trim().is_empty() {
            return Vec::new();
        }
        // Multiline drafts may be code, including leading // comments.
        let multiline = self.input.contains('\n');
        let text = if multiline {
            std::mem::take(&mut self.input)
        } else {
            self.input.trim().to_string()
        };
        self.history.push(text.clone());
        self.history_idx = None;
        self.history_draft.clear();
        self.input.clear();
        self.cursor = 0;
        self.scroll = 0;
        if multiline {
            self.send_prompt(text)
        } else {
            self.dispatch_submitted_text(text)
        }
    }

    fn dispatch_submitted_text(&mut self, text: String) -> Vec<Effect> {
        if let Some(effects) = self.overlay_command(&text) {
            return effects;
        }
        if let Some(effects) = self.effect_command(&text) {
            return effects;
        }
        if let Some(effects) =
            self.arg_command(&text, "/stop", "usage: /stop <id>", Effect::StopChild)
        {
            return effects;
        }
        if let Some(effects) =
            self.arg_command(&text, "/purge", "usage: /purge <id>", Effect::PurgeThread)
        {
            return effects;
        }
        if let Some(effects) = self.arg_command(
            &text,
            "/skill",
            "usage: /skill <name>",
            Effect::ActivateSkill,
        ) {
            return effects;
        }
        if text.starts_with('/') {
            self.transcript
                .push(TranscriptLine::Notice(format!("unknown command '{text}'")));
            return Vec::new();
        }
        self.send_prompt(text)
    }

    /// Commands that open a full-screen overlay (`/help`, `/model`, …).
    fn overlay_command(&mut self, text: &str) -> Option<Vec<Effect>> {
        match text {
            "/help" => {
                self.open_help();
                Some(Vec::new())
            }
            "/model" => {
                self.open_model();
                Some(Vec::new())
            }
            "/context" | "/status" => {
                self.open_context();
                Some(Vec::new())
            }
            "/usage" => {
                self.open_usage();
                Some(Vec::new())
            }
            "/sessions" => {
                self.open_sessions();
                Some(Vec::new())
            }
            "/memory" => {
                self.open_memory();
                Some(Vec::new())
            }
            "/tools" => {
                let lines = lines_or_fallback(&self.tools_lines, "(no tools supplied by host)");
                self.open_lines("/tools", lines);
                Some(Vec::new())
            }
            "/skills" => {
                let lines = lines_or_fallback(&self.skills_lines, "(no skills supplied by host)");
                self.open_lines("/skills", lines);
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// Commands answered with a host effect (or a transcript clear).
    fn effect_command(&mut self, text: &str) -> Option<Vec<Effect>> {
        match text {
            "/profile" => {
                if self.busy {
                    self.push_notice("Wait for the current turn to finish.".into());
                    return Some(Vec::new());
                }
                self.overlay = Some(super::Overlay::Profiles {
                    ids: Vec::new(),
                    active: String::new(),
                    selected: 0,
                });
                Some(vec![Effect::ListProfiles])
            }
            "/new" => Some(vec![Effect::NewThread]),
            "/quit" | "/exit" => Some(vec![Effect::Quit]),
            "/clear" => {
                self.transcript.clear();
                self.thinking.clear();
                self.scroll = 0;
                self.transcript.push(TranscriptLine::Notice(
                    "transcript cleared (history kept — /sessions)".into(),
                ));
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// `/stop <id>`, `/purge <id>`, `/skill <name>`: with an argument
    /// they produce their effect, bare (or with a blank argument) the
    /// usage notice; anything else is not this command.
    fn arg_command(
        &mut self,
        text: &str,
        prefix: &str,
        usage: &str,
        make_effect: fn(String) -> Effect,
    ) -> Option<Vec<Effect>> {
        let with_arg = format!("{prefix} ");
        if let Some(rest) = text.strip_prefix(&with_arg) {
            let arg = rest.trim().to_string();
            if arg.is_empty() {
                self.transcript.push(TranscriptLine::Notice(usage.into()));
                return Some(Vec::new());
            }
            return Some(vec![make_effect(arg)]);
        }
        if text == prefix {
            self.transcript.push(TranscriptLine::Notice(usage.into()));
            return Some(Vec::new());
        }
        None
    }

    fn send_prompt(&mut self, text: String) -> Vec<Effect> {
        self.transcript.push(TranscriptLine::User(text.clone()));
        self.busy = true;
        self.done_at = None;
        self.error_at = None;
        self.cancelling = false;
        self.submitted_prompt = Some(text.clone());
        self.thinking.clear();
        self.turn_started_at = Some(self.clock.now());
        self.awaiting_first = true;
        self.last_tps = None;
        self.last_ttft = None;
        vec![Effect::SendPrompt(text)]
    }

    pub(super) fn history_move(&mut self, dir: i32) {
        if self.history.is_empty() {
            return;
        }
        if self.history_idx.is_none() {
            if dir > 0 {
                return;
            }
            self.history_draft.clone_from(&self.input);
        }
        let current = self.history_idx.unwrap_or(self.history.len());
        let next = current
            .saturating_add_signed(dir as isize)
            .min(self.history.len());
        self.history_idx = (next < self.history.len()).then_some(next);
        if let Some(index) = self.history_idx {
            self.input.clone_from(&self.history[index]);
        } else {
            self.input = std::mem::take(&mut self.history_draft);
        }
        self.menu_dismissed = true;
        self.cursor = self.input.len();
    }

    pub(super) fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    pub(super) fn insert_str(&mut self, s: &str) {
        self.input.insert_str(self.cursor, s);
        self.cursor += s.len();
    }
}
