use crossterm::event::KeyEvent;

use crate::tui::events::UiEvent;

use super::ModelPicker;

/// Slash-command catalogue for the inline command menu (§5).
pub const COMMANDS: &[(&str, &str, &str)] = &[
    ("/model", "pick model", "alt+m"),
    ("/context", "context analysis", "alt+c"),
    ("/usage", "token usage report", "alt+u"),
    ("/sessions", "list threads", "alt+s"),
    ("/memory", "scoped memory rows", "alt+r"),
    ("/tools", "list tools", ""),
    ("/skills", "list skills", ""),
    ("/skill <name>", "activate skill", ""),
    ("/status", "context analysis (alias)", ""),
    ("/stop <id>", "stop child thread", ""),
    ("/purge <id>", "tombstone thread", ""),
    ("/new", "start a new thread", ""),
    ("/clear", "clear visible transcript", "ctrl+l"),
    ("/help", "commands + shortcuts", ""),
    ("/quit", "exit", "ctrl+c x2"),
    ("/profile", "switch agent profile", ""),
    ("/exit", "quit", ""),
];

/// Commands taking an argument (menu completion leaves a trailing
/// space instead of submitting).
pub const COMMANDS_WITH_ARGS: &[&str] = &["/skill", "/stop", "/purge"];

/// Side effects the host loop performs after [`App::update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Send this prompt as a user turn.
    SendPrompt(String),
    /// Persist the `/model` pick (host writes settings + live
    /// selection; applies from the next round, as before).
    PersistModel {
        provider_id: String,
        model_id: String,
        context_limit: Option<usize>,
    },
    /// Exit the TUI.
    Quit,
    /// Interrupt the streaming turn (host sets the session interrupt
    /// flag; effect is between-event, §5).
    Interrupt,
    /// Answer the pending approval dialog (`true` = allow). Esc/`n`
    /// produce `false` (fail-closed, D3).
    ApprovalDecision(bool),
    ProfileAction(crate::tui::profile_action::ProfileAction),
    ListProfiles,
    SwitchProfile(String),
    /// Select and reopen the saved thread.
    ResumeSession(String),
    /// Start a clean conversation.
    NewThread,
    /// `/stop <id>`: stop a child thread via the session.
    StopChild(String),
    /// `/purge <id>`: tombstone a thread scope via the session.
    PurgeThread(String),
    /// `/skill <name>`: activate a skill for this thread.
    ActivateSkill(String),
    /// `/memory` `p`: purge one memory row by id (host reports when
    /// no per-row tombstone API exists upstream).
    PurgeMemory(i64),
}

/// Input to the state machine.
#[derive(Clone, Debug)]
pub enum AppInput {
    Key(KeyEvent),
    Paste(String),
    Ui(UiEvent),
}

/// Full-screen overlays (max depth 1: `App::overlay` is a single slot).
#[derive(Clone, Debug)]
pub enum Overlay {
    Help {
        scroll: u16,
    },
    Model(ModelPicker),
    Context {
        scroll: u16,
    },
    Usage {
        scroll: u16,
    },
    Profiles {
        editor: Option<Box<super::profile::Editor>>,
        ids: Vec<String>,
        active: String,
        selected: usize,
    },
    Sessions {
        selected: usize,
    },
    Memory {
        selected: usize,
        expanded: bool,
    },
    Lines {
        title: String,
        lines: Vec<String>,
        scroll: u16,
    },
}

/// `/help` content (P4 §5 commands table, r3 goldens).
pub const HELP_COMMANDS: &[&str] = &[
    "/model",
    "/context",
    "/usage",
    "/sessions",
    "/memory",
    "/tools",
    "/skills",
    "/status",
    "/stop <id>",
    "/purge <id>",
    "/new",
    "/clear",
    "/profile",
    "/help",
    "/quit, /exit",
];

pub const HELP_SHORTCUTS: &[&str] = &[
    "enter send",
    "shift+enter newline",
    "up/down prompt history",
    "pgup/pgdn scroll transcript",
    "tab complete slash command",
    "ctrl+c stop/exit",
    "ctrl+g thinking",
    "ctrl+o tool detail",
    "ctrl+l clear view",
    "alt+m/c/u/s/r overlays",
    "esc close",
];
