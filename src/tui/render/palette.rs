use crate::theme::{BG, BRIGHT};
use ratatui::style::{Color, Modifier, Style};

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub(super) no_color: bool,
}

impl Palette {
    fn styled(self, fg: Color, bg: Color, add: Modifier) -> Style {
        if self.no_color {
            Style::default()
        } else {
            Style::default().fg(fg).bg(bg).add_modifier(add)
        }
    }
    pub(super) fn white_bold(self) -> Style {
        self.styled(BRIGHT, BG, Modifier::BOLD)
    }
    pub(super) fn white(self) -> Style {
        self.styled(BRIGHT, BG, Modifier::empty())
    }
    pub(super) fn muted(self) -> Style {
        self.styled(Color::Rgb(0xb0, 0xb0, 0xb0), BG, Modifier::empty())
    }
    pub(super) fn hairline(self) -> Style {
        self.styled(Color::Rgb(0x39, 0x39, 0x39), BG, Modifier::empty())
    }
    pub(super) fn reversed(self) -> Style {
        self.styled(Color::Rgb(0, 0, 0), BRIGHT, Modifier::empty())
    }
    pub(super) fn inverted_bar(self) -> Style {
        self.styled(BRIGHT, BG, Modifier::BOLD | Modifier::REVERSED)
    }
    pub(super) fn italic(self) -> Style {
        self.styled(Color::Rgb(0xb0, 0xb0, 0xb0), BG, Modifier::ITALIC)
    }
    pub(super) fn dialog_border(self) -> Style {
        // D1: greyscale #888888 dialog border (no hue).
        self.styled(Color::Rgb(0x88, 0x88, 0x88), BG, Modifier::empty())
    }
    pub(super) fn seg_grey(self, idx: usize) -> Style {
        let v = [0xffu8, 0xcc, 0xb0, 0x8a, 0x66, 0x4a][idx % 6];
        self.styled(Color::Rgb(v, v, v), BG, Modifier::empty())
    }
}
