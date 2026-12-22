//! Two general dialogs: a searchable list and a form.

use konsol_core::Tone;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::render::{input_cursor_style, input_spans};
use crate::text::{ellipsize, plain_line, str_width, wrap_plain};
use crate::theme::Theme;

const WIDTH: u16 = 100;
/// Text columns inside the dialog's border and padding.
const INNER: usize = WIDTH as usize - 4;
const MAX_ROWS: usize = 14;
const LABEL: usize = 16;

pub struct PaletteRow<'a> {
    pub title: &'a str,
    pub detail: &'a str,
    pub tone: Option<Tone>,
}

pub struct PaletteView<'a> {
    pub title: &'a str,
    /// Text above the list.
    pub intro: &'a str,
    /// Search text and cursor; `None` for a list without search.
    pub query: Option<(&'a str, usize)>,
    pub rows: Vec<PaletteRow<'a>>,
    pub selected: usize,
    /// Shown instead of an empty list.
    pub empty: &'a str,
    pub loading: bool,
}

pub struct FormFieldView<'a> {
    pub label: &'a str,
    pub value: &'a str,
    pub cursor: usize,
    pub hint: &'a str,
}

pub struct FormView<'a> {
    pub title: &'a str,
    pub intro: &'a str,
    pub fields: Vec<FormFieldView<'a>>,
    /// Index of the focused field; the buttons follow the fields.
    pub active: usize,
    pub submit: &'a str,
    pub error: Option<&'a str>,
}

fn intro_lines(intro: &str) -> Vec<String> {
    if intro.is_empty() {
        return Vec::new();
    }
    intro.lines().flat_map(|l| wrap_plain(l, INNER)).collect()
}

fn window(selected: usize, total: usize) -> std::ops::Range<usize> {
    let sel = selected.min(total.saturating_sub(1));
    let start = (sel + 1).saturating_sub(MAX_ROWS);
    start..(start + MAX_ROWS).min(total)
}

impl PaletteView<'_> {
    pub(crate) fn lines(&self, theme: &Theme) -> (u16, Vec<Line<'static>>) {
        let muted = Style::new().fg(theme.muted);
        let dim = Style::new().fg(theme.dim);
        let bright = Style::new().fg(theme.bright).add_modifier(Modifier::BOLD);
        let mut lines: Vec<Line> = intro_lines(self.intro)
            .into_iter()
            .map(|l| plain_line(l, muted))
            .collect();
        if let Some((query, cursor)) = self.query {
            let mut spans = vec![Span::styled("Search: ", muted)];
            let cursor_style = input_cursor_style(theme);
            spans.extend(input_spans(
                query,
                cursor,
                INNER - 10,
                bright,
                cursor_style,
                dim,
            ));
            lines.push(Line::from(spans));
        }
        lines.push(plain_line("─".repeat(INNER), Style::new().fg(theme.border)));
        for i in window(self.selected, self.rows.len()) {
            let row = &self.rows[i];
            let selected = i == self.selected;
            let detail = ellipsize(row.detail, INNER / 2);
            let room = INNER.saturating_sub(str_width(&detail) + 4);
            let title = ellipsize(row.title, room);
            let gap = " ".repeat(room.saturating_sub(str_width(&title)) + 2);
            let title_style = if selected {
                Style::new()
                    .bg(theme.selection_bg)
                    .fg(theme.selection_fg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(theme.text)
            };
            let detail_style = Style::new().fg(row.tone.map_or(theme.dim, |t| theme.tone(t)));
            lines.push(Line::from(vec![
                Span::styled(if selected { "▸ " } else { "  " }, bright),
                Span::styled(title, title_style),
                Span::raw(gap),
                Span::styled(detail, detail_style),
            ]));
        }
        if self.loading {
            lines.push(plain_line("  Loading…", dim));
        } else if self.rows.is_empty() {
            lines.push(plain_line(format!("  {}", self.empty), dim));
        }
        lines.push(Line::default());
        lines.push(plain_line("↑↓ choose · Enter open · Esc close", dim));
        (WIDTH, lines)
    }

    pub(crate) fn hits(&self, area: Rect) -> Vec<(Rect, String)> {
        let top = intro_lines(self.intro).len() + usize::from(self.query.is_some()) + 1;
        window(self.selected, self.rows.len())
            .enumerate()
            .filter(|(line, _)| top + line < area.height as usize)
            .map(|(line, i)| {
                let y = area.y + (top + line) as u16;
                (Rect::new(area.x, y, area.width, 1), format!("@palette:{i}"))
            })
            .collect()
    }
}

impl FormView<'_> {
    pub(crate) fn lines(&self, theme: &Theme) -> (u16, Vec<Line<'static>>) {
        let muted = Style::new().fg(theme.muted);
        let dim = Style::new().fg(theme.dim);
        let mut lines: Vec<Line> = intro_lines(self.intro)
            .into_iter()
            .map(|l| plain_line(l, muted))
            .collect();
        lines.push(Line::default());
        for (i, field) in self.fields.iter().enumerate() {
            let active = i == self.active;
            let bright = Style::new().fg(theme.bright);
            let pad = LABEL.saturating_sub(str_width(field.label));
            let mut spans = vec![
                Span::styled(if active { "▸ " } else { "  " }, bright),
                Span::styled(field.label.to_string(), if active { bright } else { muted }),
                Span::raw(" ".repeat(pad)),
            ];
            let room = INNER - LABEL - 4;
            if active {
                let cursor = input_cursor_style(theme);
                spans.extend(input_spans(
                    field.value,
                    field.cursor,
                    room,
                    bright,
                    cursor,
                    dim,
                ));
            } else {
                spans.push(Span::styled(ellipsize(field.value, room), bright));
            }
            lines.push(Line::from(spans));
            let hint = ellipsize(field.hint, room);
            lines.push(plain_line(format!("{}{hint}", " ".repeat(LABEL + 2)), dim));
        }
        lines.push(match self.error {
            Some(err) => plain_line(
                ellipsize(&format!("✗ {err}"), INNER),
                Style::new().fg(theme.danger),
            ),
            None => Line::default(),
        });
        let button = |label: String, active: bool| {
            let style = if active {
                Style::new()
                    .bg(theme.accent)
                    .fg(theme.terminal_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().bg(theme.surface_alt).fg(theme.text)
            };
            Span::styled(label, style)
        };
        let n = self.fields.len();
        lines.push(Line::from(vec![
            button(format!(" {} ", self.submit), self.active == n),
            Span::raw("  "),
            button(" Cancel ".to_string(), self.active == n + 1),
        ]));
        lines.push(plain_line("↑↓/Tab field · Enter next · Esc cancel", dim));
        (WIDTH, lines)
    }

    pub(crate) fn hits(&self, area: Rect) -> Vec<(Rect, String)> {
        let top = intro_lines(self.intro).len() + 1;
        let mut hits = Vec::new();
        let mut push = |line: usize, x: usize, width: usize, token: String| {
            if line < area.height as usize && x < area.width as usize {
                let width = width.min(area.width as usize - x) as u16;
                let rect = Rect::new(area.x + x as u16, area.y + line as u16, width, 1);
                hits.push((rect, token));
            }
        };
        for i in 0..self.fields.len() {
            push(top + 2 * i, 0, INNER, format!("@form:{i}"));
        }
        let line = top + 2 * self.fields.len() + 1;
        let submit = str_width(self.submit) + 2;
        push(line, 0, submit, "@form:submit".to_string());
        push(line, submit + 2, 8, "@form:cancel".to_string());
        hits
    }
}
