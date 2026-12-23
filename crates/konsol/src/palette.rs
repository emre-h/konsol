//! State and keys of the two general dialogs: a searchable list and a form.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use konsol_core::Tone;
use konsol_ui::palette::{FormFieldView, FormView, PaletteRow, PaletteView};

use crate::app::{App, Overlay};
use crate::extras::{Action, FormKind};
use crate::text_input;

const MAX_INPUT: usize = 4_000;

#[derive(Debug, Clone)]
pub struct Item {
    pub title: String,
    pub detail: String,
    pub tone: Option<Tone>,
    pub action: Action,
}

impl Item {
    pub fn new(title: impl Into<String>, detail: impl Into<String>, action: Action) -> Self {
        Self {
            title: title.into(),
            detail: detail.into(),
            tone: None,
            action,
        }
    }

    pub fn tone(mut self, tone: Tone) -> Self {
        self.tone = Some(tone);
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct Palette {
    pub title: String,
    pub intro: String,
    pub searchable: bool,
    pub empty: String,
    pub items: Vec<Item>,
    pub loading: bool,
    /// Ties a background result to the list that asked for it.
    pub request: u64,
    query: String,
    cursor: usize,
    selected: usize,
}

impl Palette {
    pub fn new(title: &str, items: Vec<Item>) -> Self {
        Self {
            title: title.to_string(),
            empty: "Nothing found".to_string(),
            items,
            ..Default::default()
        }
    }

    pub fn searchable(mut self) -> Self {
        self.searchable = true;
        self
    }

    pub fn intro(mut self, intro: impl Into<String>) -> Self {
        self.intro = intro.into();
        self
    }

    /// Items with every typed word, those with a matching title first.
    pub fn visible(&self) -> Vec<&Item> {
        let query = self.query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut found: Vec<(usize, &Item)> = self
            .items
            .iter()
            .filter_map(|item| {
                let title = item.title.to_lowercase();
                let detail = item.detail.to_lowercase();
                let hit = |w: &&str| title.contains(*w) || detail.contains(*w);
                words.iter().all(hit).then(|| {
                    let rank = words.iter().filter(|w| !title.contains(**w)).count();
                    let starts = words.first().is_none_or(|w| title.starts_with(w));
                    (2 * rank + usize::from(!starts), item)
                })
            })
            .collect();
        found.sort_by_key(|(rank, _)| *rank);
        found.into_iter().map(|(_, item)| item).collect()
    }

    pub fn view(&self) -> PaletteView<'_> {
        PaletteView {
            title: &self.title,
            intro: &self.intro,
            query: self
                .searchable
                .then_some((self.query.as_str(), self.cursor)),
            rows: self
                .visible()
                .into_iter()
                .map(|i| PaletteRow {
                    title: &i.title,
                    detail: &i.detail,
                    tone: i.tone,
                })
                .collect(),
            selected: self.selected,
            empty: &self.empty,
            loading: self.loading,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Field {
    label: &'static str,
    pub value: String,
    cursor: usize,
    hint: String,
}

impl Field {
    pub fn new(label: &'static str, value: impl Into<String>, hint: impl Into<String>) -> Self {
        let value = value.into();
        Self {
            label,
            cursor: value.chars().count(),
            value,
            hint: hint.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Form {
    pub kind: FormKind,
    pub title: String,
    pub intro: String,
    pub fields: Vec<Field>,
    pub submit: String,
    pub active: usize,
    pub error: Option<String>,
}

impl Form {
    pub fn new(kind: FormKind, title: &str, submit: &str, fields: Vec<Field>) -> Self {
        Self {
            kind,
            title: title.to_string(),
            intro: String::new(),
            fields,
            submit: submit.to_string(),
            active: 0,
            error: None,
        }
    }

    pub fn intro(mut self, intro: impl Into<String>) -> Self {
        self.intro = intro.into();
        self
    }

    pub fn value(&self, i: usize) -> String {
        self.fields[i].value.trim().to_string()
    }

    pub fn view(&self) -> FormView<'_> {
        FormView {
            title: &self.title,
            intro: &self.intro,
            fields: self
                .fields
                .iter()
                .map(|f| FormFieldView {
                    label: f.label,
                    value: &f.value,
                    cursor: f.cursor,
                    hint: &f.hint,
                })
                .collect(),
            active: self.active,
            submit: &self.submit,
            error: self.error.as_deref(),
        }
    }
}

/// Edit a line of text. Returns true when the text changed.
fn edit(key: KeyEvent, value: &mut String, cursor: &mut usize) -> bool {
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if plain => text_input::insert_char(value, cursor, c, MAX_INPUT),
        KeyCode::Backspace => text_input::backspace(value, cursor),
        KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End | KeyCode::Delete => {
            text_input::apply_nav(key.code, value, cursor);
            return key.code == KeyCode::Delete;
        }
        _ => return false,
    }
    true
}

impl App {
    /// Handles keys of a list or form; false if another dialog is open.
    pub(crate) fn palette_key(&mut self, key: KeyEvent) -> bool {
        let mut chosen = None;
        let mut submit = false;
        match self.overlay.as_mut() {
            Some(Overlay::Palette(p)) => {
                let last = p.visible().len().saturating_sub(1);
                match key.code {
                    KeyCode::Esc if !p.query.is_empty() => {
                        p.query.clear();
                        (p.cursor, p.selected) = (0, 0);
                    }
                    KeyCode::Esc => self.overlay = None,
                    KeyCode::Up => p.selected = p.selected.min(last).saturating_sub(1),
                    KeyCode::Down => p.selected = (p.selected + 1).min(last),
                    KeyCode::PageUp => p.selected = p.selected.min(last).saturating_sub(10),
                    KeyCode::PageDown => p.selected = (p.selected + 10).min(last),
                    KeyCode::Enter => {
                        chosen = p.visible().get(p.selected).map(|i| i.action.clone());
                    }
                    _ if p.searchable => {
                        if edit(key, &mut p.query, &mut p.cursor) {
                            p.selected = 0;
                        }
                    }
                    KeyCode::Char('q') => self.overlay = None,
                    _ => {}
                }
            }
            Some(Overlay::Form(f)) => {
                let n = f.fields.len();
                match key.code {
                    KeyCode::Esc => self.overlay = None,
                    KeyCode::Tab | KeyCode::Down => f.active = (f.active + 1) % (n + 2),
                    KeyCode::BackTab | KeyCode::Up => f.active = (f.active + n + 1) % (n + 2),
                    KeyCode::Enter if f.active < n => f.active += 1,
                    KeyCode::Enter if f.active == n => submit = true,
                    KeyCode::Enter => self.overlay = None,
                    KeyCode::Left if f.active == n + 1 => f.active = n,
                    KeyCode::Right if f.active == n => f.active = n + 1,
                    _ => {
                        if let Some(field) = f.fields.get_mut(f.active)
                            && edit(key, &mut field.value, &mut field.cursor)
                        {
                            f.error = None;
                        }
                    }
                }
            }
            _ => return false,
        }
        if let Some(action) = chosen {
            self.overlay = None;
            self.run_action(action);
        }
        if submit {
            self.submit_form();
        }
        true
    }

    /// Handles clicks on a list or form; false for other tokens.
    pub(crate) fn palette_click(&mut self, token: &str) -> bool {
        if let Some(i) = token.strip_prefix("@palette:") {
            if let (Some(Overlay::Palette(p)), Ok(i)) = (&self.overlay, i.parse::<usize>())
                && let Some(action) = p.visible().get(i).map(|i| i.action.clone())
            {
                self.overlay = None;
                self.run_action(action);
            }
            return true;
        }
        let Some(target) = token.strip_prefix("@form:") else {
            return false;
        };
        match target {
            "submit" => self.submit_form(),
            "cancel" => self.overlay = None,
            field => {
                if let (Some(Overlay::Form(f)), Ok(i)) = (&mut self.overlay, field.parse()) {
                    f.active = i;
                }
            }
        }
        true
    }

    /// Whether the list `title` is open and as it was when it opened.
    pub(crate) fn palette_untouched(&self, title: &str) -> bool {
        matches!(&self.overlay, Some(Overlay::Palette(p))
            if p.title == title && p.query.is_empty() && p.selected == 0)
    }

    pub(crate) fn palette_scroll(&mut self, up: bool) -> bool {
        if !matches!(self.overlay, Some(Overlay::Palette(_))) {
            return false;
        }
        let code = if up { KeyCode::Up } else { KeyCode::Down };
        self.palette_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// `text` is a single clean line.
    pub(crate) fn palette_paste(&mut self, text: &str) -> bool {
        match self.overlay.as_mut() {
            Some(Overlay::Palette(p)) => {
                if p.searchable {
                    text_input::insert_str(&mut p.query, &mut p.cursor, text, MAX_INPUT);
                    p.selected = 0;
                }
            }
            Some(Overlay::Form(f)) => {
                if let Some(field) = f.fields.get_mut(f.active) {
                    text_input::insert_str(&mut field.value, &mut field.cursor, text, MAX_INPUT);
                    f.error = None;
                }
            }
            _ => return false,
        }
        true
    }

    /// Run `action` or keep the form open with an explanation.
    fn submit_form(&mut self) {
        let Some(Overlay::Form(mut form)) = self.overlay.take() else {
            return;
        };
        if let Err(err) = self.apply_form(&form) {
            form.error = Some(err);
            self.overlay = Some(Overlay::Form(form));
        }
    }
}
