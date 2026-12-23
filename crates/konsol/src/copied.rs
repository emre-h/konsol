//! The clipboard history: texts that were copied, to paste them again.
//!
//! It is only kept in memory, as copied texts are often secret.

use crate::app::App;
use crate::extras::Action;
use crate::palette::{Item, Palette};

const MAX_TEXTS: usize = 50;
/// Larger texts are copied but not remembered.
const MAX_BYTES: usize = 1024 * 1024;
const TITLE: &str = "Clipboard history";

#[derive(Debug, Clone)]
pub struct Copied {
    text: String,
    at: chrono::DateTime<chrono::Local>,
}

/// The text on one line, as much of it as a list can show or search.
fn preview(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().filter(|c| !c.is_control()).take(400));
        if out.len() > 400 {
            break;
        }
    }
    out
}

impl App {
    /// Put `text` first in the history.
    pub(crate) fn remember_copied(&mut self, text: &str) {
        if !self.cfg.features.clipboard_history || text.trim().is_empty() || text.len() > MAX_BYTES
        {
            return;
        }
        self.copied.retain(|c| c.text != text);
        self.copied.insert(
            0,
            Copied {
                text: text.to_string(),
                at: chrono::Local::now(),
            },
        );
        self.copied.truncate(MAX_TEXTS);
    }

    pub(crate) fn open_copied(&mut self) {
        if !self.cfg.features.clipboard_history {
            self.toast(
                "The clipboard history is off in Settings",
                konsol_core::Tone::Info,
            );
            return;
        }
        self.show_copied();
        // Other programs copy, too. What they copied last is asked for now.
        let look = tokio::task::spawn_blocking(|| {
            (!cfg!(test))
                .then(crate::clipboard::read_from_system_clipboard)
                .flatten()
        });
        self.in_background(look, |app, found| {
            let Ok(Some(text)) = found else { return };
            let text = text.trim_end_matches('\n');
            if app.copied.first().is_some_and(|c| c.text == text) {
                return;
            }
            app.remember_copied(text);
            if app.palette_untouched(TITLE) {
                app.show_copied();
                app.needs_draw = true;
            }
        });
    }

    fn show_copied(&mut self) {
        let mut items: Vec<Item> = self
            .copied
            .iter()
            .map(|c| {
                let lines = c.text.lines().count();
                let size = match lines {
                    1 => format!("{} chars", c.text.chars().count()),
                    _ => format!("{lines} lines"),
                };
                Item::new(
                    preview(&c.text),
                    format!("{size} · {}", c.at.format("%H:%M")),
                    Action::PasteCopied(c.text.clone()),
                )
            })
            .collect();
        if !items.is_empty() {
            items.push(Item::new(
                "Clear the history",
                "the clipboard itself stays",
                Action::ClearCopied,
            ));
        }
        let mut palette = Palette::new(TITLE, items).searchable();
        palette.empty = "Nothing copied yet".to_string();
        self.show(palette);
    }

    /// Copy `text` again and enter it where the user was writing.
    pub(crate) fn paste_copied(&mut self, text: &str) {
        self.copy_text_to_clipboard(text);
        let place = self.active_project.is_none() && self.active_orchestration.is_none();
        if place || self.embedded_input_has_focus() {
            self.paste_text(text);
        }
    }

    pub(crate) fn clear_copied(&mut self) {
        self.copied.clear();
        self.toast("Clipboard history cleared", konsol_core::Tone::Muted);
    }
}
