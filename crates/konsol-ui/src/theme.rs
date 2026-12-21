//! Colour palette for the Konsol TUI.

use konsol_core::{Tone, parse_hex_rgb, resolve_accent_rgb};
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
        Self::with_accent("blue")
    }

    pub fn with_accent(accent_spec: &str) -> Self {
        Self::with_colors(accent_spec, "#131822", "#0D1017")
    }

    /// Build the palette with configurable accent, navigation/chrome background
    /// (`nav_spec`) and general/terminal background (`bg_spec`).
    pub fn with_colors(accent_spec: &str, nav_spec: &str, bg_spec: &str) -> Self {
        let (r, g, b) = resolve_accent_rgb(accent_spec);
        let accent = Color::Rgb(r, g, b);
        let accent_soft = Color::Rgb(r / 2, g / 2, b / 2);
        let (nr, ng, nb) = parse_hex_rgb(nav_spec).unwrap_or((19, 24, 34));
        let (br, bg_g, bb) = parse_hex_rgb(bg_spec).unwrap_or((13, 16, 23));
        // Subtle selection background blending ~24% accent over the nav surface.
        let blend =
            |base: u8, top: u8| -> u8 { ((base as u16 * 76 + top as u16 * 24) / 100) as u8 };
        let selection_bg = Color::Rgb(blend(nr, r), blend(ng, g), blend(nb, b));
        // Slightly lifted navigation surface for chips/buttons (matches the
        // built-in #131822 -> #1C2331 relationship at 5% white blend).
        let lift = |v: u8| -> u8 { ((v as u16 * 95 + 255 * 5) / 100) as u8 };
        Self {
            bg: Color::Rgb(br, bg_g, bb),
            surface: Color::Rgb(nr, ng, nb),
            surface_alt: Color::Rgb(lift(nr), lift(ng), lift(nb)),
            border: Color::Rgb(48, 60, 80),
            border_focus: accent,
            text: Color::Rgb(214, 222, 235),
            bright: Color::Rgb(240, 244, 251),
            muted: Color::Rgb(139, 152, 171),
            dim: Color::Rgb(92, 106, 128),
            accent,
            accent_soft,
            success: Color::Rgb(158, 206, 106),
            warning: Color::Rgb(224, 175, 104),
            danger: Color::Rgb(247, 118, 142),
            info: Color::Rgb(125, 207, 255),
            purple: Color::Rgb(187, 154, 247),
            selection_bg,
            selection_fg: Color::Rgb(240, 244, 251),
            terminal_bg: Color::Rgb(br, bg_g, bb),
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
