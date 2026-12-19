//! Colour palette for the Konsol TUI.

use konsol_core::Tone;
use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone)]
pub struct Theme {
    pub bg: Color,
    pub surface: Color,
    pub surface_alt: Color,
    pub border: Color,
    pub border_focus: Color,
    pub text: Color,
    pub bright: Color,
    pub muted: Color,
    pub dim: Color,
    pub accent: Color,
    pub accent_soft: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub info: Color,
    pub purple: Color,
    pub selection_bg: Color,
    pub selection_fg: Color,
    pub terminal_bg: Color,
    pub terminal_fg: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            bg: Color::Rgb(13, 16, 23),
            surface: Color::Rgb(19, 24, 34),
            surface_alt: Color::Rgb(28, 35, 49),
            border: Color::Rgb(48, 60, 80),
            border_focus: Color::Rgb(122, 162, 247),
            text: Color::Rgb(214, 222, 235),
            bright: Color::Rgb(240, 244, 251),
            muted: Color::Rgb(139, 152, 171),
            dim: Color::Rgb(92, 106, 128),
            accent: Color::Rgb(122, 162, 247),
            accent_soft: Color::Rgb(60, 82, 128),
            success: Color::Rgb(158, 206, 106),
            warning: Color::Rgb(224, 175, 104),
            danger: Color::Rgb(247, 118, 142),
            info: Color::Rgb(125, 207, 255),
            purple: Color::Rgb(187, 154, 247),
            selection_bg: Color::Rgb(38, 54, 84),
            selection_fg: Color::Rgb(240, 244, 251),
            terminal_bg: Color::Rgb(13, 16, 23),
            terminal_fg: Color::Rgb(214, 222, 235),
        }
    }

    pub fn tone(&self, tone: Tone) -> Color {
        match tone {
            Tone::Neutral => self.text,
            Tone::Accent => self.accent,
            Tone::Success => self.success,
            Tone::Warning => self.warning,
            Tone::Danger => self.danger,
            Tone::Info => self.info,
            Tone::Muted => self.muted,
        }
    }

    pub fn tone_style(&self, tone: Tone) -> Style {
        Style::new().fg(self.tone(tone))
    }

    pub fn bold_tone(&self, tone: Tone) -> Style {
        Style::new()
            .fg(self.tone(tone))
            .add_modifier(Modifier::BOLD)
    }
}
