//! The dialog about a new release: a question, the progress and the result.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::text::{plain_line, str_width, wrap_plain};
use crate::theme::Theme;

const WIDTH: u16 = 66;
const INNER: usize = WIDTH as usize - 4;
/// Lines of text, so that the dialog keeps its size.
const TEXT: usize = 4;
const BAR: usize = INNER - 6;
/// Blue with every accent color.
const BLUE: Color = Color::Rgb(59, 130, 246);

pub struct UpdateView {
    pub heading: String,
    pub text: String,
    pub failed: bool,
    /// From 0 to 1.
    pub progress: Option<f32>,
    pub buttons: Vec<&'static str>,
    pub selected: usize,
}

impl UpdateView {
    pub(crate) fn lines(&self, theme: &Theme) -> (u16, Vec<Line<'static>>) {
        let bright = Style::new().fg(theme.bright).add_modifier(Modifier::BOLD);
        let color = if self.failed {
            theme.danger
        } else {
            theme.muted
        };
        let mut lines = vec![plain_line(self.heading.clone(), bright), Line::default()];
        let text = self.text.lines().flat_map(|l| wrap_plain(l, INNER));
        lines.extend(
            text.take(TEXT)
                .map(|l| plain_line(l, Style::new().fg(color))),
        );
        lines.resize(2 + TEXT, Line::default());
        lines.push(match self.progress {
            Some(part) => {
                let part = part.clamp(0.0, 1.0);
                let full = (part * BAR as f32).round() as usize;
                Line::from(vec![
                    Span::styled("█".repeat(full), Style::new().fg(BLUE)),
                    Span::styled("░".repeat(BAR - full), Style::new().fg(theme.dim)),
                    Span::styled(format!(" {:>3.0} %", (part * 100.0).floor()), bright),
                ])
            }
            None => Line::default(),
        });
        lines.push(Line::default());
        let mut spans = Vec::new();
        for (i, label) in self.buttons.iter().enumerate() {
            let style = if i == self.selected {
                Style::new()
                    .bg(theme.accent)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.text)
            };
            spans.push(Span::styled(format!("  {label}  "), style));
            spans.push(Span::raw("  "));
        }
        lines.push(Line::from(spans));
        (WIDTH, lines)
    }

    pub(crate) fn hits(&self, area: Rect) -> Vec<(Rect, String)> {
        let row = TEXT as u16 + 4;
        if row >= area.height {
            return Vec::new();
        }
        let mut x = area.x;
        let mut hits = Vec::new();
        for (i, label) in self.buttons.iter().enumerate() {
            let width = str_width(label) as u16 + 4;
            let rect = Rect::new(x, area.y + row, width, 1);
            hits.push((rect.intersection(area), format!("@update:{i}")));
            x += width + 2;
        }
        hits
    }
}
