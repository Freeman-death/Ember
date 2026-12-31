use crate::theme::BRIGHT;
use crate::tui::app::App;
use ratatui::style::{Color, Modifier, Style};

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub(super) no_color: bool,
    pub(super) unicode: bool,
    light: bool,
}

impl Palette {
    pub(super) fn new(app: &App) -> Self {
        Self {
            no_color: app.no_color,
            unicode: app.unicode,
            light: app.light_background,
        }
    }

    pub(super) fn pointer(self) -> &'static str {
        if self.unicode {
            "› "
        } else {
            "> "
        }
    }

    pub(super) fn rule(self) -> &'static str {
        if self.unicode {
            "─"
        } else {
            "-"
        }
    }

    /// Only UI labels, never prompts, model responses or approval arguments.
    pub(super) fn chrome(self, label: &str) -> String {
        if self.unicode {
            return label.to_owned();
        }
        label
            .replace('·', "|")
            .replace('≈', "~")
            .replace('—', "-")
            .replace("↑/↓", "Up/Dn")
    }

    pub(super) fn request(self) -> Style {
        let fg = if self.light {
            Color::Rgb(0, 107, 77)
        } else {
            Color::Rgb(57, 255, 182)
        };
        self.styled(fg, Modifier::BOLD)
    }

    pub(super) fn failure(self) -> Style {
        let fg = if self.light {
            Color::Rgb(180, 35, 24)
        } else {
            Color::Rgb(255, 119, 119)
        };
        self.styled(fg, Modifier::empty())
    }

    fn styled(self, fg: Color, add: Modifier) -> Style {
        if self.no_color {
            Style::default()
        } else {
            Style::default().fg(fg).add_modifier(add)
        }
    }
    pub(super) fn white_bold(self) -> Style {
        self.styled(
            if self.light { Color::Black } else { BRIGHT },
            Modifier::BOLD,
        )
    }
    pub(super) fn white(self) -> Style {
        self.styled(
            if self.light { Color::Black } else { BRIGHT },
            Modifier::empty(),
        )
    }
    pub(super) fn muted(self) -> Style {
        self.styled(
            if self.light {
                Color::Rgb(85, 85, 85)
            } else {
                Color::Rgb(0xb0, 0xb0, 0xb0)
            },
            Modifier::empty(),
        )
    }
    pub(super) fn hairline(self) -> Style {
        self.styled(Color::Rgb(0x39, 0x39, 0x39), Modifier::empty())
    }
    pub(super) fn reversed(self) -> Style {
        if self.no_color {
            Style::default()
        } else {
            Style::default().fg(Color::Rgb(0, 0, 0)).bg(BRIGHT)
        }
    }
    pub(super) fn inverted_bar(self) -> Style {
        self.styled(
            if self.light { Color::Black } else { BRIGHT },
            Modifier::BOLD | Modifier::REVERSED,
        )
    }
    pub(super) fn italic(self) -> Style {
        self.styled(
            if self.light {
                Color::Rgb(85, 85, 85)
            } else {
                Color::Rgb(0xb0, 0xb0, 0xb0)
            },
            Modifier::ITALIC,
        )
    }
    pub(super) fn dialog_border(self) -> Style {
        // D1: greyscale #888888 dialog border (no hue).
        self.styled(Color::Rgb(0x88, 0x88, 0x88), Modifier::empty())
    }
    pub(super) fn seg_grey(self, idx: usize) -> Style {
        let v = [0xffu8, 0xcc, 0xb0, 0x8a, 0x66, 0x4a][idx % 6];
        self.styled(Color::Rgb(v, v, v), Modifier::empty())
    }
}
