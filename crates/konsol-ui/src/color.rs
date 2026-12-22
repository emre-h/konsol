//! Color picker: a field of shades, a hue bar, hex input and swatches.

use konsol_core::AgentColor;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::render::{input_cursor_style, input_spans};
use crate::text::plain_line;
use crate::theme::Theme;

pub type Rgb = (u8, u8, u8);

const WIDTH: u16 = 48;
const ROWS: u16 = 10;
const FIELD_TOP: u16 = 2;
const HUE_ROW: u16 = FIELD_TOP + ROWS;
const PRESET_ROW: u16 = HUE_ROW + 4;
const CUSTOM_ROW: u16 = PRESET_ROW + 1;
const BUTTON_ROW: u16 = CUSTOM_ROW + 2;
/// Columns before the swatches.
const SWATCH_LEFT: u16 = 7;
/// How many saved colors fit next to the save button.
pub const MAX_CUSTOM: usize = 11;
const BUTTONS: [(&str, &str); 3] = [
    (" Use ", "@color:use"),
    (" Default ", "@color:default"),
    (" Cancel ", "@color:cancel"),
];

/// Hue in 0..360, saturation and value in 0..=1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hsv {
    pub h: f32,
    pub s: f32,
    pub v: f32,
}

impl Hsv {
    pub fn rgb(self) -> Rgb {
        let part = |n: f32| {
            let k = (n + self.h / 60.0) % 6.0;
            let c = self.v - self.v * self.s * k.min(4.0 - k).clamp(0.0, 1.0);
            (c * 255.0).round() as u8
        };
        (part(5.0), part(3.0), part(1.0))
    }

    /// Gray has no hue and black no saturation; `self` lends its own.
    pub fn with_rgb(self, (r, g, b): Rgb) -> Self {
        let [r, g, b] = [r, g, b].map(|c| f32::from(c) / 255.0);
        let v = r.max(g).max(b);
        let range = v - r.min(g).min(b);
        if v == 0.0 {
            return Self { v, ..self };
        }
        if range == 0.0 {
            return Self { s: 0.0, v, ..self };
        }
        let h = if v == r {
            (g - b) / range
        } else if v == g {
            (b - r) / range + 2.0
        } else {
            (r - g) / range + 4.0
        };
        Self {
            h: (h * 60.0).rem_euclid(360.0),
            s: range / v,
            v,
        }
    }

    /// The shade at a position in the field.
    pub fn at_field(self, area: Rect, x: u16, y: u16) -> Self {
        Self {
            s: share(area.x, area.width, x),
            v: 1.0 - share(area.y, area.height, y),
            ..self
        }
    }

    pub fn at_hue(self, area: Rect, x: u16) -> Self {
        let h = share(area.x, area.width, x) * 359.0;
        Self { h, ..self }
    }
}

fn share(start: u16, len: u16, at: u16) -> f32 {
    let last = f32::from(len.saturating_sub(1).max(1));
    (f32::from(at.saturating_sub(start)) / last).min(1.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorFocus {
    Field,
    Hue,
    Presets,
    Custom,
}

pub fn preset_colors() -> Vec<Rgb> {
    AgentColor::ALL.iter().filter_map(|c| c.rgb()).collect()
}

pub struct ColorView<'a> {
    pub label: &'a str,
    pub color: Hsv,
    pub before: Rgb,
    pub hex: &'a str,
    pub cursor: usize,
    pub focus: ColorFocus,
    /// Chosen swatch in the focused row.
    pub swatch: usize,
    pub custom: Vec<Rgb>,
    pub error: Option<&'a str>,
}

fn paint((r, g, b): Rgb) -> Color {
    Color::Rgb(r, g, b)
}

/// Black or white, whichever can be read on `color`.
fn on((r, g, b): Rgb) -> Color {
    let light = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
    if light > 140_000 {
        Color::Black
    } else {
        Color::White
    }
}

impl ColorView<'_> {
    fn swatches(&self, colors: &[Rgb], focused: bool) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for (i, c) in colors.iter().enumerate() {
            let mark = if focused && i == self.swatch {
                "▸◂"
            } else {
                "  "
            };
            spans.push(Span::styled(mark, Style::new().bg(paint(*c)).fg(on(*c))));
            spans.push(Span::raw(" "));
        }
        spans
    }

    pub(crate) fn lines(&self, theme: &Theme) -> (u16, Vec<Line<'static>>) {
        let muted = Style::new().fg(theme.muted);
        let dim = Style::new().fg(theme.dim);
        let bright = Style::new().fg(theme.bright).add_modifier(Modifier::BOLD);
        let now = self.color.rgb();
        let label = |text: &str, focused: bool| {
            let text = format!("{text:<width$}", width = usize::from(SWATCH_LEFT));
            Span::styled(text, if focused { bright } else { muted })
        };
        let mut lines = vec![
            Line::from(vec![
                Span::styled(format!("{:<28}", self.label), bright),
                Span::styled("now ", dim),
                Span::styled("      ", Style::new().bg(paint(now))),
                Span::styled("  was ", dim),
                Span::styled("    ", Style::new().bg(paint(self.before))),
            ]),
            Line::default(),
        ];
        let last = f32::from(WIDTH - 1);
        let mark = (
            (self.color.s * last).round() as u16,
            ((1.0 - self.color.v) * f32::from(ROWS - 1)).round() as u16,
        );
        for y in 0..ROWS {
            let shade = |x: u16, half: u16| {
                let v = 1.0 - f32::from(2 * y + half) / f32::from(2 * ROWS - 1);
                let s = f32::from(x) / last;
                Hsv { s, v, ..self.color }.rgb()
            };
            let cell = |x: u16| {
                if (x, y) == mark {
                    let text = if self.focus == ColorFocus::Field {
                        "◆"
                    } else {
                        "◇"
                    };
                    return Span::styled(text, Style::new().bg(paint(now)).fg(on(now)));
                }
                let style = Style::new().fg(paint(shade(x, 0))).bg(paint(shade(x, 1)));
                Span::styled("▀", style)
            };
            lines.push(Line::from((0..WIDTH).map(cell).collect::<Vec<_>>()));
        }
        let hue = |x: u16| {
            let (s, v) = (1.0, 1.0);
            let h = f32::from(x) / last * 359.0;
            Span::styled("█", Style::new().fg(paint(Hsv { h, s, v }.rgb())))
        };
        lines.push(Line::from((0..WIDTH).map(hue).collect::<Vec<_>>()));
        let at = (self.color.h / 359.0 * last).round().min(last) as usize;
        let hue_style = if self.focus == ColorFocus::Hue {
            bright
        } else {
            dim
        };
        lines.push(plain_line(format!("{}▲", " ".repeat(at)), hue_style));
        let mut hex = vec![label("Hex", false)];
        let cursor = input_cursor_style(theme);
        hex.extend(input_spans(self.hex, self.cursor, 12, bright, cursor, dim));
        if let Some(error) = self.error {
            hex.push(Span::styled(
                format!("  {error}"),
                Style::new().fg(theme.danger),
            ));
        }
        lines.push(Line::from(hex));
        lines.push(Line::default());
        let focused = self.focus == ColorFocus::Presets;
        let mut row = vec![label("Colors", focused)];
        row.extend(self.swatches(&preset_colors(), focused));
        lines.push(Line::from(row));
        let focused = self.focus == ColorFocus::Custom;
        let mut row = vec![label("Mine", focused)];
        row.extend(self.swatches(&self.custom, focused));
        row.push(Span::styled("[+ save]", Style::new().fg(theme.info)));
        lines.push(Line::from(row));
        lines.push(Line::default());
        let mut row = Vec::new();
        for (i, (text, _)) in BUTTONS.iter().enumerate() {
            let style = if i == 0 {
                Style::new().bg(theme.selection_bg).fg(theme.selection_fg)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.text)
            };
            row.push(Span::styled(*text, style));
            row.push(Span::raw("  "));
        }
        lines.push(Line::from(row));
        lines.push(plain_line("Tab next · arrows · S save · Del forget", dim));
        (WIDTH + 4, lines)
    }

    pub(crate) fn hits(&self, area: Rect) -> Vec<(Rect, String)> {
        let rect = |x: u16, y: u16, w: u16, h: u16| {
            Rect::new(area.x + x, area.y + y, w, h).intersection(area)
        };
        let mut hits = vec![
            (rect(0, FIELD_TOP, WIDTH, ROWS), "@color:field".to_string()),
            (rect(0, HUE_ROW, WIDTH, 2), "@color:hue".to_string()),
        ];
        let left = |i: usize| SWATCH_LEFT + 3 * i as u16;
        for i in 0..preset_colors().len() {
            hits.push((
                rect(left(i), PRESET_ROW, 2, 1),
                format!("@color:preset:{i}"),
            ));
        }
        for i in 0..self.custom.len() {
            hits.push((
                rect(left(i), CUSTOM_ROW, 2, 1),
                format!("@color:custom:{i}"),
            ));
        }
        let save = rect(left(self.custom.len()), CUSTOM_ROW, 8, 1);
        hits.push((save, "@color:save".to_string()));
        let mut x = 0;
        for (text, token) in BUTTONS {
            hits.push((rect(x, BUTTON_ROW, text.len() as u16, 1), token.to_string()));
            x += text.len() as u16 + 2;
        }
        hits.retain(|(r, _)| !r.is_empty());
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_survive_the_way_to_hsv_and_back() {
        let start = Hsv {
            h: 200.0,
            s: 0.5,
            v: 0.5,
        };
        for r in (0..=255).step_by(15) {
            for g in (0..=255).step_by(15) {
                for b in (0..=255).step_by(15) {
                    let rgb = (r as u8, g as u8, b as u8);
                    assert_eq!(start.with_rgb(rgb).rgb(), rgb);
                }
            }
        }
        assert_eq!(start.with_rgb((0, 0, 0)).h, 200.0);
        assert_eq!(start.with_rgb((9, 9, 9)).h, 200.0);
    }

    #[test]
    fn clicks_match_what_is_drawn() {
        let view = ColorView {
            label: "x",
            color: Hsv {
                h: 0.0,
                s: 1.0,
                v: 1.0,
            },
            before: (0, 0, 0),
            hex: "#FF0000",
            cursor: 0,
            focus: ColorFocus::Field,
            swatch: 0,
            custom: vec![(1, 2, 3); MAX_CUSTOM],
            error: None,
        };
        let (width, lines) = view.lines(&Theme::default());
        let text: Vec<Vec<char>> = lines
            .iter()
            .map(|l| l.to_string().chars().collect())
            .collect();
        let hits = view.hits(Rect::new(0, 0, WIDTH, lines.len() as u16));
        for (token, want) in [
            ("@color:use", " Use "),
            ("@color:cancel", " Cancel "),
            ("@color:save", "[+ save]"),
        ] {
            let rect = hits.iter().find(|h| h.1 == token).unwrap().0;
            let row = &text[usize::from(rect.y)];
            let shown: String = row[usize::from(rect.x)..usize::from(rect.right())]
                .iter()
                .collect();
            assert_eq!(shown, want);
        }
        assert!(lines.iter().all(|l| l.width() <= usize::from(width)));
        assert_eq!(text[usize::from(FIELD_TOP)][47], '◆');
        assert_eq!(text[usize::from(HUE_ROW)][0], '█');
    }
}
