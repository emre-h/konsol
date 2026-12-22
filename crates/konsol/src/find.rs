//! Searching a tab's history, and links in it.

use std::sync::LazyLock;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use konsol_core::Tone;
use konsol_ui::text::str_width;
use ratatui::Frame;
use ratatui::layout::Position;
use ratatui::style::{Modifier, Style};
use regex::Regex;

use crate::app::App;
use crate::extras::Action;
use crate::palette::{Item, Palette};
use crate::text_input;

/// One screen row, and whether the text goes on in the next one.
pub(crate) type HistoryRow = (String, bool);

/// Part of a row: (row, first column, width).
type Span = (usize, u16, u16);

/// The search bar of a tab.
#[derive(Debug, Default)]
pub(crate) struct Find {
    tab: String,
    query: String,
    cursor: usize,
    /// Every match in reading order; one that is wrapped has several parts.
    matches: Vec<Vec<Span>>,
    /// Start of the chosen match; the row counts from the top of the view, as
    /// new output moves the rows below it.
    at: Option<(isize, u16)>,
    /// State in which `matches` was computed.
    stamp: Option<(String, u64, u16)>,
}

/// Rows joined to lines, with the start (row, byte) of each row.
fn lines(rows: &[HistoryRow]) -> Vec<(String, Vec<(usize, usize)>)> {
    let mut out: Vec<(String, Vec<(usize, usize)>)> = Vec::new();
    let mut open = false;
    for (i, (text, wrapped)) in rows.iter().enumerate() {
        if !open {
            out.push(Default::default());
        }
        if let Some((line, starts)) = out.last_mut() {
            starts.push((i, line.len()));
            line.push_str(text);
        }
        open = *wrapped;
    }
    out
}

/// Screen parts of the bytes `from..to` of a joined line.
fn spans(line: &str, starts: &[(usize, usize)], from: usize, to: usize) -> Vec<Span> {
    let mut out = Vec::new();
    for (i, (row, start)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(line.len(), |s| s.1);
        let (a, b) = (from.max(*start), to.min(end));
        if a < b {
            let col = str_width(&line[*start..a]) as u16;
            out.push((*row, col, str_width(&line[a..b]) as u16));
        }
    }
    out
}

/// Case only matters when the query has an uppercase letter.
fn search(rows: &[HistoryRow], query: &str) -> Vec<Vec<Span>> {
    let pattern = regex::RegexBuilder::new(&regex::escape(query))
        .case_insensitive(!query.chars().any(char::is_uppercase))
        .build();
    let Ok(pattern) = pattern else {
        return Vec::new();
    };
    if query.is_empty() {
        return Vec::new();
    }
    lines(rows)
        .iter()
        .flat_map(|(line, starts)| {
            pattern
                .find_iter(line)
                .map(|m| spans(line, starts, m.start(), m.end()))
                .collect::<Vec<_>>()
        })
        .filter(|parts| !parts.is_empty())
        .collect()
}

/// Web addresses with their place, in reading order.
fn links(rows: &[HistoryRow]) -> Vec<(String, Vec<Span>)> {
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"https?://[^\s<>"'`│┃|\\^{}\x00-\x1f]+"#).expect("valid"));
    let mut out = Vec::new();
    for (line, starts) in lines(rows) {
        for found in URL.find_iter(&line) {
            let mut url = found.as_str();
            // Punctuation around an address is not part of it.
            while let Some(last) = url.chars().last() {
                let opener = match last {
                    ')' => '(',
                    ']' => '[',
                    '.' | ',' | ';' | ':' | '!' | '?' | '*' | '…' => ' ',
                    _ => break,
                };
                if url.matches(opener).count() >= url.matches(last).count() && opener != ' ' {
                    break;
                }
                url = &url[..url.len() - last.len_utf8()];
            }
            if url.len() > "https://".len() {
                let to = found.start() + url.len();
                out.push((url.to_string(), spans(&line, &starts, found.start(), to)));
            }
        }
    }
    out
}

impl App {
    /// The whole text of the tab in front, by screen row.
    fn history(&self) -> Vec<HistoryRow> {
        let Some(tab) = self.tabs.get(self.active) else {
            return Vec::new();
        };
        if let Some(handle) = &tab.terminal.handle {
            return handle.history_rows();
        }
        let (Some(area), Some(inner)) = (self.hits.center_scroll, self.hits.center_inner) else {
            return Vec::new();
        };
        let text = tab.terminal.transcript.text_rows(inner.width);
        // The rows above the first entry are drawn by the pane.
        let total = area.max_top + usize::from(area.rect.height);
        let above = if area.max_top > 0 {
            total.saturating_sub(text.len())
        } else {
            self.hits
                .center_lines
                .iter()
                .position(|l| text.first().is_some_and(|t| t.trim_end() == l.trim_end()))
                .unwrap_or(0)
        };
        let mut rows = vec![(String::new(), false); above];
        rows.extend(text.into_iter().map(|line| (line, false)));
        rows
    }

    pub(crate) fn open_find(&mut self) {
        if self.active_orchestration.is_some() || self.active_project.is_some() {
            self.toast("Only tabs can be searched", Tone::Info);
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        self.focus = konsol_core::Focus::Center;
        self.find = Some(Find {
            tab: tab.id.clone(),
            ..Default::default()
        });
    }

    /// Bring the matches up to date with the text; called before each frame.
    pub(crate) fn update_find(&mut self) {
        let Some(find) = &self.find else { return };
        let tab = self.tabs.get(self.active);
        let elsewhere = self.active_orchestration.is_some() || self.active_project.is_some();
        let Some(tab) = tab.filter(|t| t.id == find.tab && !elsewhere) else {
            self.find = None;
            return;
        };
        let version = match &tab.terminal.handle {
            Some(handle) => handle.runtime().bytes_read,
            None => tab.terminal.transcript.iter().fold(0, |sum, e| {
                sum + 1 + e.text.len() as u64 + e.title.as_ref().map_or(0, |t| t.len() as u64)
            }),
        };
        let width = self.hits.center_inner.map_or(0, |r| r.width);
        let stamp = Some((find.query.clone(), version, width));
        if find.stamp == stamp {
            return;
        }
        let matches = search(&self.history(), &find.query);
        if let Some(find) = &mut self.find {
            find.matches = matches;
            find.stamp = stamp;
        }
    }

    fn view_top(&self) -> usize {
        let terminal = self.tabs.get(self.active).map(|t| &t.terminal);
        match terminal.and_then(|t| t.handle.as_ref()) {
            Some(handle) => handle.scrollback_len() - handle.scrollback(),
            None => self.hits.center_scroll.map_or(0, |a| a.top),
        }
    }

    fn found_index(&self) -> Option<usize> {
        let find = self.find.as_ref()?;
        let (row, col) = find.at?;
        let row = self.view_top().checked_add_signed(row)?;
        find.matches
            .iter()
            .position(|m| (m[0].0, m[0].1) == (row, col))
    }

    /// Go to the next match up or down; without one chosen, to the last one
    /// that is not below the view.
    fn find_step(&mut self, older: bool) {
        self.update_find();
        let top = self.view_top();
        let height = self
            .hits
            .center_scroll
            .map_or(1, |a| usize::from(a.rect.height));
        let Some(find) = &self.find else { return };
        let count = find.matches.len();
        if count == 0 {
            return;
        }
        let next = match (self.found_index(), older) {
            (Some(i), true) => i.checked_sub(1).unwrap_or(count - 1),
            (Some(i), false) => (i + 1) % count,
            (None, _) => find
                .matches
                .iter()
                .rposition(|m| m[0].0 < top + height)
                .unwrap_or(0),
        };
        let (row, col, _) = find.matches[next][0];
        if !(top..top + height).contains(&row) {
            let to = row.saturating_sub(height / 3);
            if let Some(area) = self.hits.center_scroll.as_mut() {
                area.top = top;
            }
            let delta = to as i64 - top as i64;
            self.scroll_center(delta.clamp(i32::MIN.into(), i32::MAX.into()) as i32);
        }
        let row = row as isize - self.view_top() as isize;
        if let Some(find) = &mut self.find {
            find.at = Some((row, col));
        }
    }

    /// Returns whether the key belonged to the search bar.
    pub(crate) fn find_key(&mut self, key: KeyEvent) -> bool {
        if self.focus != konsol_core::Focus::Center {
            return false;
        }
        let Some(find) = &mut self.find else {
            return false;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.find = None,
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => self.find_step(false),
            KeyCode::Enter | KeyCode::Up => self.find_step(true),
            KeyCode::Down => self.find_step(false),
            KeyCode::PageUp => {
                self.scroll_center(-10);
            }
            KeyCode::PageDown => {
                self.scroll_center(10);
            }
            KeyCode::Backspace => {
                text_input::backspace(&mut find.query, &mut find.cursor);
                self.find_again();
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => {
                text_input::apply_nav(key.code, &mut find.query, &mut find.cursor);
            }
            KeyCode::Char('c' | 'C') if ctrl => self.find = None,
            KeyCode::Char(c) if !ctrl => {
                text_input::insert_char(&mut find.query, &mut find.cursor, c, 200);
                self.find_again();
            }
            _ => {}
        }
        true
    }

    pub(crate) fn find_paste(&mut self, text: &str) -> bool {
        let Some(find) = &mut self.find else {
            return false;
        };
        text_input::insert_str(&mut find.query, &mut find.cursor, text, 200);
        self.find_again();
        true
    }

    fn find_again(&mut self) {
        if let Some(find) = &mut self.find {
            find.at = None;
        }
        self.find_step(true);
    }

    pub(crate) fn find_hint(&self) -> Option<String> {
        let find = self.find.as_ref()?;
        let split = text_input::byte_index(&find.query, find.cursor);
        let (before, after) = find.query.split_at(split);
        let count = match (find.query.is_empty(), self.found_index()) {
            (true, _) => String::new(),
            _ if find.matches.is_empty() => " · not found".to_string(),
            (_, Some(i)) => format!(" · {}/{}", i + 1, find.matches.len()),
            _ => format!(" · {}", find.matches.len()),
        };
        Some(format!(
            "Find: {before}▏{after}{count} · ↑ older · ↓ newer · Esc close"
        ))
    }

    /// Color the matches in the finished frame.
    pub(crate) fn paint_find(&self, frame: &mut Frame, hits: &konsol_ui::UiHits) {
        let (Some(find), Some(area)) = (&self.find, hits.center_scroll) else {
            return;
        };
        let right = hits.center_inner.map_or(0, |r| r.right());
        let current = self.found_index();
        for (i, parts) in find.matches.iter().enumerate() {
            let color = if current == Some(i) {
                self.theme.accent
            } else {
                self.theme.warning
            };
            let style = Style::new()
                .bg(color)
                .fg(self.theme.terminal_bg)
                .remove_modifier(Modifier::DIM | Modifier::REVERSED);
            for (row, col, width) in parts {
                let Some(y) = row
                    .checked_sub(area.top)
                    .filter(|y| *y < usize::from(area.rect.height))
                else {
                    continue;
                };
                let (x, y) = (area.rect.x + col, area.rect.y + y as u16);
                for x in x..(x + width).min(right) {
                    if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                        cell.set_style(style);
                    }
                }
            }
        }
    }

    /// The web address shown at a screen position of the center pane.
    pub(crate) fn link_at(&self, pos: Position) -> Option<String> {
        let inner = self.hits.center_inner.filter(|r| r.contains(pos))?;
        let handle = self
            .tabs
            .get(self.active)
            .filter(|_| self.active_orchestration.is_none() && self.active_project.is_none())
            .and_then(|t| t.terminal.handle.as_ref());
        let wrapped = handle.map(|h| h.wrapped_rows()).unwrap_or_default();
        let rows: Vec<HistoryRow> = self
            .hits
            .center_lines
            .iter()
            .enumerate()
            .map(|(i, line)| (line.clone(), wrapped.get(i) == Some(&true)))
            .collect();
        let (x, y) = (pos.x - inner.x, usize::from(pos.y - inner.y));
        links(&rows)
            .into_iter()
            .find(|(_, parts)| {
                parts
                    .iter()
                    .any(|(row, col, width)| *row == y && (*col..col + width).contains(&x))
            })
            .map(|(url, _)| url)
    }

    /// Links of this tab, the newest first.
    pub(crate) fn open_links(&mut self) {
        let mut urls: Vec<String> = Vec::new();
        for (url, _) in links(&self.history()).into_iter().rev() {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        let items = urls
            .into_iter()
            .take(500)
            .map(|url| Item::new(url.clone(), "", Action::OpenUrl(url)))
            .collect();
        let mut palette = Palette::new("Links in this tab", items).searchable();
        palette.empty = "No links in this tab".into();
        self.show(palette);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(list: &[(&str, bool)]) -> Vec<HistoryRow> {
        list.iter().map(|(t, w)| (t.to_string(), *w)).collect()
    }

    #[test]
    fn matches_cross_wrapped_rows_and_wide_characters() {
        let text = rows(&[
            ("漢字 Error: di", true),
            ("sk full", false),
            ("ERROR", false),
        ]);
        assert_eq!(search(&text, "disk"), [vec![(0, 12, 2), (1, 0, 2)]]);
        assert_eq!(search(&text, "error").len(), 2);
        assert_eq!(search(&text, "Error"), [vec![(0, 5, 5)]]);
        assert_eq!(search(&text, "full ERROR").len(), 0);
        assert!(search(&text, "").is_empty() && search(&text, ".*").is_empty());
    }

    #[test]
    fn links_end_where_the_address_ends() {
        let text = rows(&[
            ("see (https://a.io/x_(y)). or https://b.io/lo", true),
            ("ng?q=1&r=2, http://c.io/ and https://", false),
            ("│ https://d.io/a│", false),
        ]);
        let urls: Vec<String> = links(&text).into_iter().map(|l| l.0).collect();
        let want = [
            "https://a.io/x_(y)",
            "https://b.io/long?q=1&r=2",
            "http://c.io/",
            "https://d.io/a",
        ];
        assert_eq!(urls, want);
        assert_eq!(links(&text)[1].1, [(0, 29, 15), (1, 0, 10)]);
    }
}
