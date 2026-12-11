use super::{Effect, TranscriptLine, COMMANDS_WITH_ARGS};

impl super::App {
    /// Confirm the selected menu row: arg-taking commands complete
    /// the input (`/stop `); others replace input and submit.
    pub(super) fn menu_confirm(&mut self) -> Vec<Effect> {
        let matches = self.menu_matches();
        let Some(cmd) = matches.get(self.menu_selected).copied() else {
            return Vec::new();
        };
        let bare = cmd.split(' ').next().unwrap_or(cmd);
        self.menu_dismissed = true;
        if COMMANDS_WITH_ARGS.contains(&bare) {
            self.input = format!("{bare} ");
            self.cursor = self.input.len();
            Vec::new()
        } else {
            self.input = bare.to_string();
            self.cursor = self.input.len();
            self.submit()
        }
    }

    pub(super) fn submit(&mut self) -> Vec<Effect> {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return Vec::new();
        }
        self.history.push(text.clone());
        self.history_idx = None;
        self.input.clear();
        self.cursor = 0;
        self.scroll = 0;
        match text.as_str() {
            "/help" => {
                self.open_help();
                Vec::new()
            }
            "/model" => {
                self.open_model();
                Vec::new()
            }
            "/context" | "/status" => {
                self.open_context();
                Vec::new()
            }
            "/usage" => {
                self.open_usage();
                Vec::new()
            }
            "/sessions" => {
                self.open_sessions();
                Vec::new()
            }
            "/memory" => {
                self.open_memory();
                Vec::new()
            }
            "/tools" => {
                let lines = if self.tools_lines.is_empty() {
                    vec!["(no tools supplied by host)".to_string()]
                } else {
                    self.tools_lines.clone()
                };
                self.open_lines("/tools", lines);
                Vec::new()
            }
            "/skills" => {
                let lines = if self.skills_lines.is_empty() {
                    vec!["(no skills supplied by host)".to_string()]
                } else {
                    self.skills_lines.clone()
                };
                self.open_lines("/skills", lines);
                Vec::new()
            }
            "/new" => vec![Effect::NewThread],
            "/quit" | "/exit" => vec![Effect::Quit],
            "/clear" => {
                self.transcript.clear();
                self.thinking.clear();
                self.scroll = 0;
                self.transcript.push(TranscriptLine::Notice(
                    "transcript cleared (history kept — /sessions)".into(),
                ));
                Vec::new()
            }
            _ if text.starts_with("/stop ") => {
                let id = text["/stop ".len()..].trim().to_string();
                if id.is_empty() {
                    self.transcript
                        .push(TranscriptLine::Notice("usage: /stop <id>".into()));
                    Vec::new()
                } else {
                    vec![Effect::StopChild(id)]
                }
            }
            "/stop" => {
                self.transcript
                    .push(TranscriptLine::Notice("usage: /stop <id>".into()));
                Vec::new()
            }
            _ if text.starts_with("/purge ") => {
                let id = text["/purge ".len()..].trim().to_string();
                if id.is_empty() {
                    self.transcript
                        .push(TranscriptLine::Notice("usage: /purge <id>".into()));
                    Vec::new()
                } else {
                    vec![Effect::PurgeThread(id)]
                }
            }
            "/purge" => {
                self.transcript
                    .push(TranscriptLine::Notice("usage: /purge <id>".into()));
                Vec::new()
            }
            _ if text.starts_with("/skill ") => {
                let name = text["/skill ".len()..].trim().to_string();
                if name.is_empty() {
                    self.transcript
                        .push(TranscriptLine::Notice("usage: /skill <name>".into()));
                    Vec::new()
                } else {
                    vec![Effect::ActivateSkill(name)]
                }
            }
            "/skill" => {
                self.transcript
                    .push(TranscriptLine::Notice("usage: /skill <name>".into()));
                Vec::new()
            }
            _ if text.starts_with('/') => {
                self.transcript
                    .push(TranscriptLine::Notice(format!("unknown command '{text}'")));
                Vec::new()
            }
            _ => {
                self.transcript.push(TranscriptLine::User(text.clone()));
                self.busy = true;
                self.thinking.clear();
                self.turn_started_at = Some(self.clock.now());
                self.awaiting_first = true;
                self.last_tps = None;
                self.last_ttft = None;
                vec![Effect::SendPrompt(text)]
            }
        }
    }

    pub(super) fn history_move(&mut self, dir: i32) {
        if self.history.is_empty() {
            return;
        }
        let cur = self.history_idx.unwrap_or(self.history.len());
        let next = (cur as i32 + dir).clamp(0, self.history.len() as i32) as usize;
        self.history_idx = if next >= self.history.len() {
            None
        } else {
            Some(next)
        };
        self.input = self
            .history_idx
            .map(|i| self.history[i].clone())
            .unwrap_or_default();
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
