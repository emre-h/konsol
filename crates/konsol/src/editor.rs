//! Open files of the editor: reading, saving, keys and mouse.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use konsol_core::{Focus, Tone, display_path};
use konsol_edit::{Document, Pos, byte_at};
use konsol_ui::editor::{EditorField, EditorFind, EditorTab, EditorView};
use ratatui::layout::Position;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app::App;
use crate::extras::{Action, FormKind};
use crate::palette::{Field, Form, Item, Palette};
use crate::text_input;

const MAX_SIZE: u64 = 20 * 1024 * 1024;
const MAX_MATCHES: usize = 20_000;
const MAX_FOUND_FILES: usize = 10_000;
const CHECK_EVERY: Duration = Duration::from_secs(1);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// What opens again at the next start.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedEditor {
    pub files: Vec<SavedFile>,
    pub at: usize,
    pub front: bool,
    /// Projects whose files are listed, and unfolded folders.
    pub trees: Vec<String>,
    pub folders: Vec<String>,
    pub hidden: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedFile {
    path: String,
    #[serde(default)]
    line: usize,
}

/// Unsaved text, kept outside of the file until it is saved.
#[derive(Serialize, Deserialize)]
struct Backup {
    path: String,
    text: String,
    /// The file that the text was made from.
    disk: Option<u64>,
}

#[derive(Debug)]
pub(crate) struct OpenFile {
    pub path: PathBuf,
    name: String,
    pub doc: Document,
    crlf: bool,
    bom: bool,
    /// Time and size of the file, and a hash of its content.
    stamp: Option<(SystemTime, u64)>,
    disk: Option<u64>,
    /// Changed on disk and here.
    conflict: bool,
    preview: bool,
    /// Revision that the backup has.
    backup: Option<u64>,
}

#[derive(Debug, Default)]
struct Find {
    query: String,
    cursor: usize,
    replace: Option<String>,
    replace_cursor: usize,
    in_replace: bool,
    /// The keys go to the bar, not to the text.
    active: bool,
    case: bool,
    regex: bool,
    matches: Vec<(Pos, Pos)>,
    error: bool,
    stamp: Option<(PathBuf, u64)>,
}

#[derive(Debug, Clone, Copy)]
enum Drag {
    /// Selecting whole units, starting with this one.
    Text {
        clicks: u8,
        from: Pos,
        to: Pos,
    },
    Lines {
        line: usize,
    },
    Bar,
}

#[derive(Debug, Default)]
pub(crate) struct Editor {
    pub files: Vec<OpenFile>,
    pub at: usize,
    /// Chosen instead of a terminal.
    pub front: bool,
    find: Option<Find>,
    /// Last copied text, and whether it is whole lines.
    clip: (String, bool),
    drag: Option<Drag>,
    drag_at: Option<Position>,
    click: Option<(Instant, Pos, u8)>,
    checked: Option<Instant>,
    /// Scroll to the cursor with the next frame.
    reveal: bool,
}

#[derive(Debug, Clone)]
pub enum EditorAction {
    Open(PathBuf),
    OpenOutside(PathBuf),
    QuickOpen,
    GoTo,
    Save,
    Overwrite(PathBuf),
    Reload(PathBuf),
    SaveAndClose(PathBuf),
    CloseAnyway(PathBuf),
    Edit(char),
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    AskDelete(PathBuf),
    Delete(PathBuf),
}

fn hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn file_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The text of a file, or why it cannot be edited.
fn read_text(path: &Path) -> Result<(String, u64), String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("it is not a regular file".to_string());
    }
    if meta.len() > MAX_SIZE {
        return Err(format!("it is larger than {} MB", MAX_SIZE >> 20));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let hash = hash(&bytes);
    if bytes.contains(&0) {
        return Err("it is not a text file".to_string());
    }
    let text = String::from_utf8(bytes).map_err(|_| "its text is not UTF-8".to_string())?;
    Ok((text, hash))
}

/// Lines as the editor has them; carriage returns are only removed if every
/// line has one, so that saving never changes other lines.
fn normalize(text: &str) -> (String, bool, bool) {
    let bom = text.starts_with('\u{feff}');
    let text = text.trim_start_matches('\u{feff}');
    let breaks = text.matches('\n').count();
    let crlf = breaks > 0 && text.matches("\r\n").count() == breaks;
    let text = if crlf {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    };
    (text, crlf, bom)
}

impl OpenFile {
    fn read(path: &Path) -> Result<Self, String> {
        let seen = stamp(path);
        let (text, disk) = read_text(path)?;
        let mut file = Self::new(path, &text);
        (file.stamp, file.disk) = (seen, Some(disk));
        Ok(file)
    }

    fn new(path: &Path, text: &str) -> Self {
        let (text, crlf, bom) = normalize(text);
        let name = file_name(path);
        Self {
            doc: Document::new(&name, &text),
            path: path.to_path_buf(),
            name,
            crlf,
            bom,
            stamp: None,
            disk: None,
            conflict: false,
            preview: false,
            backup: None,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut text = self.doc.text();
        if self.crlf {
            text = text.replace('\n', "\r\n");
        }
        if self.bom {
            text.insert(0, '\u{feff}');
        }
        text.into_bytes()
    }

    fn take_over(&mut self, text: &str, disk: u64) {
        let (text, crlf, bom) = normalize(text);
        (self.crlf, self.bom, self.disk) = (crlf, bom, Some(disk));
        self.conflict = false;
        self.doc.replace_text(&text);
        self.doc.mark_saved();
    }

    /// Look whether another program changed the file. True if something is
    /// different now.
    fn check(&mut self) -> bool {
        let now = stamp(&self.path);
        if now == self.stamp {
            return false;
        }
        self.stamp = now;
        if now.is_none() {
            // Deleted or moved: the text is all that is left of it.
            self.disk = None;
            self.doc.mark_unsaved();
            return true;
        }
        match read_text(&self.path) {
            Ok((_, disk)) if self.disk == Some(disk) => false,
            Ok((_, _)) if self.doc.is_dirty() => !std::mem::replace(&mut self.conflict, true),
            Ok((text, disk)) => {
                self.take_over(&text, disk);
                true
            }
            Err(_) => !std::mem::replace(&mut self.conflict, true),
        }
    }
}

impl Editor {
    pub fn current(&mut self) -> Option<&mut OpenFile> {
        self.files.get_mut(self.at)
    }

    fn index(&self, path: &Path) -> Option<usize> {
        self.files.iter().position(|f| f.path == path)
    }

    pub fn unsaved(&self) -> usize {
        self.files.iter().filter(|f| f.doc.is_dirty()).count()
    }
}

impl Find {
    fn pattern(&self) -> Option<Result<Regex, regex::Error>> {
        (!self.query.is_empty()).then(|| {
            let text = if self.regex {
                self.query.clone()
            } else {
                regex::escape(&self.query)
            };
            RegexBuilder::new(&text)
                .case_insensitive(!self.case)
                .build()
        })
    }

    fn update(&mut self, file: &OpenFile) {
        let stamp = (file.path.clone(), file.doc.revision());
        if self.stamp.as_ref() == Some(&stamp) {
            return;
        }
        self.stamp = Some(stamp);
        self.matches.clear();
        self.error = false;
        let pattern = match self.pattern() {
            Some(Ok(pattern)) => pattern,
            other => {
                self.error = other.is_some();
                return;
            }
        };
        for (n, line) in file.doc.lines().iter().enumerate() {
            for m in pattern.find_iter(line).filter(|m| !m.is_empty()) {
                self.matches
                    .push((Pos::new(n, m.start()), Pos::new(n, m.end())));
            }
            if self.matches.len() > MAX_MATCHES {
                break;
            }
        }
    }

    fn chosen(&self, doc: &Document) -> Option<usize> {
        let selected = doc.selection()?;
        self.matches.binary_search(&selected).ok()
    }
}

impl App {
    /// Whether the center shows the editor.
    pub(crate) fn editor_in_front(&self) -> bool {
        self.editor.front
            && !self.editor.files.is_empty()
            && self.active_project.is_none()
            && self.active_orchestration.is_none()
    }

    /// Whether the center shows the active tab.
    pub(crate) fn tab_in_front(&self) -> bool {
        self.active_orchestration.is_none()
            && self.active_project.is_none()
            && !self.editor_in_front()
    }

    pub(crate) fn show_editor(&mut self) {
        if self.editor.files.is_empty() {
            self.run_editor(EditorAction::QuickOpen);
            return;
        }
        self.active_project = None;
        self.active_orchestration = None;
        self.editor.front = true;
        self.editor.reveal = true;
        self.focus = Focus::Center;
        self.state_dirty = true;
    }

    pub(crate) fn open_file(&mut self, path: &Path, preview: bool) {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(i) = self.editor.index(&path) {
            self.editor.at = i;
            self.editor.files[i].preview &= preview;
            self.show_editor();
            return;
        }
        let mut file = match OpenFile::read(&path) {
            Ok(file) => file,
            Err(why) => {
                let shown = display_path(&path);
                let outside = Action::Editor(EditorAction::OpenOutside(path));
                let items = vec![
                    Item::new("Open with its own program", "", outside),
                    Item::new("Copy the path", "", Action::CopyText(shown.clone())),
                    Item::new("Cancel", "", Action::Nothing),
                ];
                let intro = format!("{shown} cannot be edited here: {why}.");
                self.show(Palette::new("Open file", items).intro(intro));
                return;
            }
        };
        file.preview = preview;
        let old = self
            .editor
            .files
            .iter()
            .position(|f| f.preview && !f.doc.is_dirty());
        match old {
            Some(i) => {
                self.editor.files[i] = file;
                self.editor.at = i;
            }
            None => {
                let i = (self.editor.at + 1).min(self.editor.files.len());
                self.editor.files.insert(i, file);
                self.editor.at = i;
            }
        }
        self.show_editor();
    }

    // ---- Saving and closing ----------------------------------------------

    /// False if the file was not saved.
    fn save_file(&mut self, i: usize, overwrite: bool) -> bool {
        let Some(file) = self.editor.files.get_mut(i) else {
            return false;
        };
        let now = std::fs::read(&file.path).ok().map(|b| hash(&b));
        if !overwrite && now.is_some() && now != file.disk {
            file.conflict = true;
            let of = |make: fn(PathBuf) -> EditorAction| Action::Editor(make(file.path.clone()));
            let items = vec![
                Item::new("Cancel", "keep editing", Action::Nothing),
                Item::new(
                    "Overwrite",
                    "the other change is lost",
                    of(EditorAction::Overwrite),
                )
                .tone(Tone::Danger),
                Item::new("Reload", "your changes are lost", of(EditorAction::Reload))
                    .tone(Tone::Danger),
            ];
            let intro = format!("Not saved: another program changed {}.", file.name);
            self.show(Palette::new("Save file", items).intro(intro));
            return false;
        }
        let bytes = file.bytes();
        if let Err(err) = std::fs::write(&file.path, &bytes) {
            let text = format!("Not saved: {}: {err}", file.name);
            self.toast(text, Tone::Danger);
            return false;
        }
        file.stamp = stamp(&file.path);
        file.disk = Some(hash(&bytes));
        file.conflict = false;
        file.preview = false;
        file.doc.mark_saved();
        let text = format!("Saved {}", file.name);
        self.toast(text, Tone::Success);
        self.back_up();
        true
    }

    fn close_file(&mut self, i: usize) {
        let Some(file) = self.editor.files.get(i) else {
            return;
        };
        if file.doc.is_dirty() {
            let of = |make: fn(PathBuf) -> EditorAction| Action::Editor(make(file.path.clone()));
            let items = vec![
                Item::new("Save", "", of(EditorAction::SaveAndClose)).tone(Tone::Success),
                Item::new(
                    "Do not save",
                    "changes are lost",
                    of(EditorAction::CloseAnyway),
                )
                .tone(Tone::Danger),
                Item::new("Cancel", "", Action::Nothing),
            ];
            let intro = format!("{} has changes that are not saved.", file.name);
            self.show(Palette::new("Close file", items).intro(intro));
            return;
        }
        self.drop_file(i);
    }

    fn drop_file(&mut self, i: usize) {
        let file = self.editor.files.remove(i);
        if file.backup.is_some() {
            self.remove_backup(&file.path);
        }
        if i < self.editor.at || self.editor.at == self.editor.files.len() {
            self.editor.at = self.editor.at.saturating_sub(1);
        }
        self.editor.reveal = true;
        self.editor.drag = None;
        self.state_dirty = true;
        if self.editor.files.is_empty() {
            self.editor.front = false;
            self.editor.find = None;
        }
    }

    fn reload_file(&mut self, i: usize) {
        let Some(file) = self.editor.files.get_mut(i) else {
            return;
        };
        file.stamp = stamp(&file.path);
        match read_text(&file.path) {
            Ok((text, disk)) => file.take_over(&text, disk),
            Err(err) => {
                let text = format!("Not loaded: {}: {err}", file.name);
                self.toast(text, Tone::Danger);
            }
        }
        self.back_up();
    }

    fn unsaved_dir(&self) -> Option<PathBuf> {
        let state = self.store.as_ref()?.snapshot_path().parent()?;
        Some(state.join("unsaved"))
    }

    fn backup_file(&self, path: &Path) -> Option<PathBuf> {
        let name = format!("{:016x}.json", hash(path.as_os_str().as_encoded_bytes()));
        Some(self.unsaved_dir()?.join(name))
    }

    fn remove_backup(&self, path: &Path) {
        if let Some(backup) = self.backup_file(path) {
            let _ = std::fs::remove_file(backup);
        }
    }

    /// Keep unsaved text where the next start finds it.
    pub(crate) fn back_up(&mut self) {
        for i in 0..self.editor.files.len() {
            let file = &self.editor.files[i];
            let wanted = file.doc.is_dirty().then(|| file.doc.revision());
            if wanted == file.backup {
                continue;
            }
            let Some(to) = self.backup_file(&file.path) else {
                return;
            };
            if wanted.is_none() {
                self.remove_backup(&file.path);
            } else {
                let backup = Backup {
                    path: file.path.to_string_lossy().into_owned(),
                    text: String::from_utf8_lossy(&file.bytes()).into_owned(),
                    disk: file.disk,
                };
                let new = to.with_extension("new");
                let dir = to.parent().map_or(Ok(()), std::fs::create_dir_all);
                let text = serde_json::to_string(&backup).unwrap_or_default();
                let saved = dir
                    .and_then(|()| crate::agent_link::write_private(&new, &text))
                    .and_then(|()| std::fs::rename(&new, &to));
                if let Err(err) = saved {
                    tracing::warn!("cannot keep unsaved text of {}: {err}", backup.path);
                }
            }
            self.editor.files[i].backup = wanted;
        }
    }

    pub(crate) fn saved_editor(&self) -> SavedEditor {
        if let Some(saved) = &self.unopened_editor {
            return saved.clone();
        }
        let editor = &self.editor;
        let mut saved = SavedEditor {
            files: editor
                .files
                .iter()
                .map(|f| SavedFile {
                    path: f.path.to_string_lossy().into_owned(),
                    line: f.doc.cursor().line,
                })
                .collect(),
            at: editor.at,
            front: editor.front,
            ..Default::default()
        };
        self.tree.save(&mut saved);
        saved
    }

    /// Open the files of the last session again, with their unsaved text.
    pub(crate) fn restore_editor(&mut self) {
        let Some(saved) = self.unopened_editor.take() else {
            return;
        };
        self.tree.restore(&saved);
        let mut backups: Vec<(PathBuf, Backup)> = self
            .unsaved_dir()
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|e| e == "json"))
            .filter_map(|path| {
                let text = std::fs::read_to_string(&path).ok()?;
                Some((path, serde_json::from_str(&text).ok()?))
            })
            .collect();
        let mut wanted = saved.files.clone();
        for (_, b) in &backups {
            if !wanted.iter().any(|f| f.path == b.path) {
                let path = b.path.clone();
                wanted.push(SavedFile { path, line: 0 });
            }
        }
        let current = wanted.get(saved.at).map(|f| f.path.clone());
        for SavedFile { path, line } in wanted {
            let at = backups.iter().position(|(_, b)| b.path == path);
            let backup = at.map(|i| backups.swap_remove(i).1);
            let target = PathBuf::from(&path);
            let file = OpenFile::read(&target);
            let mut file = match (file, &backup) {
                (Ok(file), _) => file,
                (Err(_), Some(_)) => {
                    let mut file = OpenFile::new(&target, "");
                    file.doc.mark_unsaved();
                    file
                }
                (Err(_), None) => continue,
            };
            if let Some(backup) = backup {
                file.conflict = file.disk != backup.disk && file.disk.is_some();
                let (text, crlf, bom) = normalize(&backup.text);
                (file.crlf, file.bom) = (crlf, bom);
                file.doc.replace_text(&text);
                // The backup exists, though of an unknown revision.
                file.backup = Some(u64::MAX);
            }
            file.doc.move_to(Pos::new(line, 0), false);
            self.editor.files.push(file);
        }
        let at = self
            .editor
            .files
            .iter()
            .position(|f| Some(f.path.to_string_lossy().as_ref()) == current.as_deref());
        self.editor.at = at.unwrap_or(0);
        self.editor.front = saved.front && !self.editor.files.is_empty();
        self.editor.reveal = true;
        self.back_up();
        self.state_dirty = true;
    }

    /// Follow changes on disk. True if something visible changed.
    pub(crate) fn tick_editor(&mut self) -> bool {
        let due = self
            .editor
            .checked
            .is_none_or(|t| t.elapsed() >= CHECK_EVERY);
        if !due {
            return false;
        }
        self.editor.checked = Some(Instant::now());
        let mut changed = false;
        let mut notes = Vec::new();
        for file in &mut self.editor.files {
            if file.check() {
                changed = true;
                if file.conflict {
                    notes.push(format!("{} was changed by another program", file.name));
                }
            }
        }
        for note in notes {
            self.toast(note, Tone::Warning);
        }
        self.back_up();
        changed | self.refresh_tree()
    }

    // ---- Drawing ---------------------------------------------------------

    /// Bring the scroll position and colors up to date before a frame.
    pub(crate) fn prepare_editor(&mut self) {
        if !self.editor_in_front() {
            return;
        }
        let (rows, cols) = self.last_center_size;
        let (height, width) = self
            .hits
            .editor_text
            .map_or((rows.saturating_sub(1), cols.saturating_sub(6)), |r| {
                (r.height, r.width)
            });
        let reveal = std::mem::take(&mut self.editor.reveal);
        let Editor {
            files, at, find, ..
        } = &mut self.editor;
        let Some(file) = files.get_mut(*at) else {
            return;
        };
        if reveal {
            file.doc.reveal(height.into(), width.into());
        }
        file.doc.top = file.doc.top.min(file.doc.lines().len() - 1);
        // The screen may have grown since the last frame.
        file.doc
            .prepare(file.doc.top + usize::from(height.max(rows)) + 1);
        if let Some(find) = find {
            find.update(file);
        }
    }

    /// After a frame: the text got another size.
    pub(crate) fn editor_resized(&mut self) {
        self.editor.reveal = true;
        self.needs_draw = true;
    }

    pub(crate) fn editor_view(&self) -> Option<(String, EditorView<'_>)> {
        if !self.editor_in_front() {
            return None;
        }
        let editor = &self.editor;
        let file = editor.files.get(editor.at)?;
        let at = file.doc.cursor();
        let column = konsol_edit::column_of(&file.doc.lines()[at.line], at.col);
        let mut status = format!("Ln {}, Col {}", at.line + 1, column + 1);
        if let Some((from, to)) = file.doc.selection() {
            let lines = to.line - from.line + 1;
            status.push_str(&format!(
                " ({lines} line{} selected)",
                if lines == 1 { "" } else { "s" }
            ));
        }
        for part in [
            file.doc.indent_label(),
            if file.crlf { "CRLF" } else { "LF" }.to_string(),
            file.doc.language().to_string(),
        ] {
            status.push_str(" · ");
            status.push_str(&part);
        }
        let none: &[(Pos, Pos)] = &[];
        let chosen = editor.find.as_ref().and_then(|f| f.chosen(&file.doc));
        let view = EditorView {
            tabs: editor
                .files
                .iter()
                .enumerate()
                .map(|(i, f)| EditorTab {
                    name: &f.name,
                    dirty: f.doc.is_dirty(),
                    active: i == editor.at,
                    preview: f.preview,
                })
                .collect(),
            doc: &file.doc,
            find: editor.find.as_ref().map(|f| EditorFind {
                query: EditorField {
                    text: &f.query,
                    cursor: f.cursor,
                    active: f.active && !f.in_replace,
                },
                replace: f.replace.as_ref().map(|text| EditorField {
                    text,
                    cursor: f.replace_cursor,
                    active: f.active && f.in_replace,
                }),
                case: f.case,
                regex: f.regex,
                failed: f.error || (f.matches.is_empty() && !f.query.is_empty()),
                status: match (f.matches.len(), chosen) {
                    _ if f.query.is_empty() => String::new(),
                    _ if f.error => "Invalid pattern".to_string(),
                    (0, _) => "No results".to_string(),
                    (n, Some(i)) => format!("{} of {n}", i + 1),
                    (n, None) => format!("{n} found"),
                },
            }),
            matches: editor.find.as_ref().map_or(none, |f| &f.matches),
            chosen,
            notice: file
                .conflict
                .then_some("Another program changed this file."),
        };
        Some((status, view))
    }

    pub(crate) fn editor_title(&self) -> String {
        let file = self.editor.files.get(self.editor.at);
        file.map_or(String::new(), |f| display_path(&f.path))
    }

    pub(crate) fn editor_hint(&self) -> Option<&'static str> {
        if !self.editor_in_front() || self.focus != Focus::Center {
            return None;
        }
        Some(match &self.editor.find {
            Some(f) if f.active && f.replace.is_some() => {
                "Enter next / replace · Tab other field · Alt+Enter replace all · Alt+C case · Alt+R regex · Esc close"
            }
            Some(f) if f.active => {
                "Enter next · Shift+Enter previous · Alt+C case · Alt+R regex · Ctrl+R replace · Esc close"
            }
            _ => {
                "Ctrl+S save · Ctrl+F find · Ctrl+P open · Ctrl+G line · Ctrl+Z undo · Ctrl+W close · Ctrl+B ? help"
            }
        })
    }

    // ---- Clipboard -------------------------------------------------------

    pub(crate) fn editor_copy(&mut self, cut: bool) {
        let Some(file) = self.editor.current() else {
            return;
        };
        // Without a selection the whole line is meant.
        let line = file.doc.cursor().line;
        let (text, whole) = match file.doc.selected_text() {
            Some(text) => (text, false),
            None => (format!("{}\n", file.doc.lines()[line]), true),
        };
        if cut {
            file.preview = false;
            if whole {
                file.doc.delete_lines();
            } else {
                file.doc.delete_selection();
            }
            self.editor.reveal = true;
        }
        #[cfg(not(test))]
        {
            crate::clipboard::copy_to_system_clipboard(&text);
            crate::clipboard::write_osc52_to_host_terminal(&text);
        }
        self.remember_copied(text.trim_end_matches('\n'));
        self.editor.clip = (text, whole);
    }

    pub(crate) fn editor_paste_clipboard(&mut self) {
        let system = (!cfg!(test))
            .then(crate::clipboard::read_from_system_clipboard)
            .flatten();
        let text = system.unwrap_or_else(|| self.editor.clip.0.clone());
        self.editor_paste(&text);
    }

    pub(crate) fn editor_paste(&mut self, text: &str) {
        if let Some(find) = self.editor.find.as_mut().filter(|f| f.active) {
            let line = text.lines().next().unwrap_or("");
            let (value, cursor) = find.field();
            text_input::insert_str(value, cursor, line, 1_000);
            self.find_typed();
            return;
        }
        // Terminals send line breaks of a paste as carriage returns.
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let whole = self.editor.clip.1 && self.editor.clip.0 == text;
        let Some(file) = self.editor.current() else {
            return;
        };
        file.preview = false;
        if whole && file.doc.selection().is_none() {
            file.doc.insert_lines(&text);
        } else {
            file.doc.insert(&text);
        }
        self.editor.reveal = true;
    }

    // ---- Finding ---------------------------------------------------------

    fn open_find_bar(&mut self, replace: bool) {
        let selected = self.editor.current().and_then(|f| f.doc.selected_text());
        let find = self.editor.find.get_or_insert_default();
        find.active = true;
        if let Some(text) = selected.filter(|t| !t.contains('\n')) {
            find.cursor = text.chars().count();
            find.query = text;
            find.regex = false;
            find.stamp = None;
        }
        if replace {
            find.replace.get_or_insert_default();
            find.in_replace = !find.query.is_empty();
        } else {
            find.in_replace = false;
        }
    }

    /// The query changed: go to the first match from the cursor on.
    fn find_typed(&mut self) {
        let Some(find) = &mut self.editor.find else {
            return;
        };
        if find.in_replace {
            return;
        }
        find.stamp = None;
        self.find_go(true, true);
    }

    fn find_go(&mut self, forward: bool, stay: bool) {
        let Editor {
            files, at, find, ..
        } = &mut self.editor;
        let (Some(find), Some(file)) = (find, files.get_mut(*at)) else {
            return;
        };
        find.update(file);
        if find.matches.is_empty() {
            file.doc.select_none();
            return;
        }
        let cursor = file.doc.cursor();
        let (from, to) = file.doc.selection().unwrap_or((cursor, cursor));
        let n = find.matches.len();
        let i = if forward {
            let start = if stay { from } else { to };
            find.matches.partition_point(|m| m.0 < start) % n
        } else {
            (find.matches.partition_point(|m| m.0 < from) + n - 1) % n
        };
        let (from, to) = find.matches[i];
        file.doc.select(from, to);
        self.editor.reveal = true;
    }

    fn replace(&mut self, all: bool) {
        let Editor {
            files, at, find, ..
        } = &mut self.editor;
        let (Some(find), Some(file)) = (find, files.get_mut(*at)) else {
            return;
        };
        find.update(file);
        let Some(Ok(pattern)) = find.pattern() else {
            return;
        };
        let with = find.replace.clone().unwrap_or_default();
        let new = |line: &str, at: Pos| {
            // `$1` stands for a group only in patterns.
            let found = pattern.captures_at(line, at.col).filter(|_| find.regex);
            found.map_or_else(
                || with.clone(),
                |captures| {
                    let mut out = String::new();
                    captures.expand(&with, &mut out);
                    out
                },
            )
        };
        let chosen = find.chosen(&file.doc);
        let parts: Vec<(Pos, Pos, String)> = find
            .matches
            .iter()
            .enumerate()
            .filter(|(i, _)| all || chosen == Some(*i))
            .map(|(_, (from, to))| (*from, *to, new(&file.doc.lines()[from.line], *from)))
            .collect();
        if let Some((from, _, text)) = parts.first() {
            file.preview = false;
            let after = Pos::new(from.line, from.col + text.len());
            file.doc.replace_all(&parts);
            if !all {
                file.doc.move_to(after, false);
            }
        }
        if all {
            let text = format!("Replaced {}", parts.len());
            self.toast(text, Tone::Info);
        } else {
            self.find_go(true, true);
        }
    }

    /// Handles keys of the search bar; false for those of the text.
    fn find_bar_key(&mut self, key: KeyEvent) -> bool {
        let Some(find) = self.editor.find.as_mut().filter(|f| f.active) else {
            return false;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc => self.editor.find = None,
            KeyCode::Enter if alt => self.replace(true),
            KeyCode::Enter if find.in_replace => self.replace(false),
            KeyCode::Enter | KeyCode::F(3) => self.find_go(!shift, false),
            KeyCode::Down => self.find_go(true, false),
            KeyCode::Up => self.find_go(false, false),
            KeyCode::Tab | KeyCode::BackTab => {
                find.in_replace = !find.in_replace && find.replace.is_some();
            }
            KeyCode::Char('c' | 'C') if alt => {
                find.case = !find.case;
                find.stamp = None;
            }
            KeyCode::Char('r' | 'R') if alt => {
                find.regex = !find.regex;
                find.stamp = None;
            }
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'f' => self.open_find_bar(false),
                'r' => self.open_find_bar(true),
                'g' => self.find_go(!shift, false),
                // Others mean the text.
                _ => return false,
            },
            KeyCode::Char(c) if !alt => {
                let (value, cursor) = find.field();
                text_input::insert_char(value, cursor, c, 1_000);
                self.find_typed();
            }
            KeyCode::Backspace => {
                let (value, cursor) = find.field();
                text_input::backspace(value, cursor);
                self.find_typed();
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End | KeyCode::Delete => {
                let (value, cursor) = find.field();
                text_input::apply_nav(key.code, value, cursor);
                if key.code == KeyCode::Delete {
                    self.find_typed();
                }
            }
            _ => {}
        }
        true
    }

    // ---- Keys ------------------------------------------------------------

    pub(crate) fn editor_key(&mut self, key: KeyEvent) {
        if self.find_bar_key(key) {
            return;
        }
        let ctrl = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let height = self.hits.editor_text.map_or(20, |r| r.height.max(2)) as isize;
        // Those that are about more than the text.
        match key.code {
            KeyCode::Char(c) if ctrl && !alt => match c.to_ascii_lowercase() {
                's' => return self.run_editor(EditorAction::Save),
                'w' => return self.close_file(self.editor.at),
                'p' => return self.run_editor(EditorAction::QuickOpen),
                'g' => return self.run_editor(EditorAction::GoTo),
                'f' => return self.open_find_bar(false),
                'r' => return self.open_find_bar(true),
                'c' => return self.editor_copy(false),
                'x' => return self.editor_copy(true),
                'v' => return self.editor_paste_clipboard(),
                'n' => {
                    let dir = self.active_workspace_dir();
                    return self.run_editor(EditorAction::NewFile(dir));
                }
                _ => {}
            },
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Tab | KeyCode::BackTab if ctrl => {
                let n = self.editor.files.len();
                let next = matches!(key.code, KeyCode::PageDown | KeyCode::Tab);
                self.editor.at = (self.editor.at + if next { 1 } else { n - 1 }) % n;
                return self.show_editor();
            }
            KeyCode::F(3) if self.editor.find.is_some() => return self.find_go(!shift, false),
            KeyCode::F(3) => return self.open_find_bar(false),
            KeyCode::Esc if self.editor.find.is_some() => {
                self.editor.find = None;
                return;
            }
            _ => {}
        }
        let mut comment_failed = false;
        let Some(file) = self.editor.current() else {
            return;
        };
        let doc = &mut file.doc;
        let revision = doc.revision();
        // Scrolling must not jump back to the cursor.
        let mut reveal = true;
        match key.code {
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'z' if shift => drop(doc.redo()),
                'z' => drop(doc.undo()),
                'y' => drop(doc.redo()),
                'a' => doc.select_all(),
                'l' => {
                    let from = doc.selection().map_or(doc.cursor(), |s| s.0);
                    let to = doc.line_at(doc.cursor().line).1;
                    doc.select(Pos::new(from.line, 0), to);
                }
                'd' => {
                    if doc.selection().is_none() {
                        let (from, to) = doc.word_at(doc.cursor());
                        doc.select(from, to);
                    } else {
                        // The next place with the same text.
                        self.open_find_bar(false);
                        self.find_go(true, false);
                        if let Some(find) = &mut self.editor.find {
                            find.active = false;
                        }
                        return;
                    }
                }
                'k' if shift => doc.delete_lines(),
                // What terminals send for Ctrl+Backspace, and for Ctrl+/.
                'h' => doc.backspace(true),
                '/' | '_' | '7' => comment_failed = !doc.toggle_comment(),
                _ => return,
            },
            KeyCode::Char(c) if !alt => doc.type_char(c),
            KeyCode::Up | KeyCode::Down if alt => {
                let up = key.code == KeyCode::Up;
                if shift {
                    doc.copy_lines(up);
                } else {
                    doc.move_lines(up);
                }
            }
            KeyCode::Up | KeyCode::Down if ctrl => {
                let up = key.code == KeyCode::Up;
                doc.top = if up {
                    doc.top.saturating_sub(1)
                } else {
                    doc.top + 1
                };
                reveal = false;
            }
            KeyCode::Up => doc.vertical(-1, shift),
            KeyCode::Down => doc.vertical(1, shift),
            KeyCode::PageUp => doc.vertical(1 - height, shift),
            KeyCode::PageDown => doc.vertical(height - 1, shift),
            KeyCode::Left => doc.left(ctrl || alt, shift),
            KeyCode::Right => doc.right(ctrl || alt, shift),
            KeyCode::Home if ctrl => doc.move_to(Pos::default(), shift),
            KeyCode::End if ctrl => doc.move_to(doc.end(), shift),
            KeyCode::Home => doc.home(shift),
            KeyCode::End => doc.line_end(shift),
            KeyCode::Enter if ctrl => doc.open_line(shift),
            KeyCode::Enter => doc.newline(),
            KeyCode::Tab if !shift => doc.tab(),
            KeyCode::Tab | KeyCode::BackTab => doc.outdent(),
            KeyCode::Backspace => doc.backspace(ctrl || alt),
            KeyCode::Delete if shift => doc.delete_lines(),
            KeyCode::Delete => doc.delete(ctrl || alt),
            KeyCode::Esc => doc.select_none(),
            _ => return,
        }
        file.preview &= doc.revision() == revision;
        self.editor.reveal |= reveal;
        if comment_failed {
            self.toast("This kind of file has no comments", Tone::Muted);
        }
    }

    // ---- Mouse -----------------------------------------------------------

    /// Place in the text that is shown at `at`, also outside of the pane.
    fn editor_pos(&self, at: Position) -> Option<Pos> {
        let rect = self.hits.editor_text?;
        let doc = &self.editor.files.get(self.editor.at)?.doc;
        let line = if at.y < rect.y {
            doc.top.saturating_sub((rect.y - at.y).into())
        } else {
            doc.top + usize::from(at.y - rect.y)
        };
        let Some(text) = doc.lines().get(line) else {
            return Some(doc.end());
        };
        let x = usize::from(at.x.saturating_sub(rect.x));
        Some(Pos::new(line, byte_at(text, doc.left + x)))
    }

    fn drag_bar(&mut self, y: u16) {
        let Some(bar) = self.hits.editor_bar else {
            return;
        };
        if let Some(file) = self.editor.current() {
            let at = usize::from(y.clamp(bar.y, bar.bottom() - 1) - bar.y);
            let last = usize::from(bar.height - 1).max(1);
            file.doc.top = at * (file.doc.lines().len() - 1) / last;
        }
    }

    fn drag_to(&mut self, at: Position) {
        let Some(pos) = self.editor_pos(at) else {
            return;
        };
        let drag = self.editor.drag;
        let Some(file) = self.editor.current() else {
            return;
        };
        let doc = &mut file.doc;
        match drag {
            Some(Drag::Text { clicks, from, to }) => {
                let (start, end) = match clicks {
                    2 => doc.word_at(pos),
                    3 => doc.line_at(pos.line),
                    _ => (pos, pos),
                };
                if start < from {
                    doc.select(to, start);
                } else {
                    doc.select(from, end.max(to));
                }
                self.editor.reveal = true;
            }
            Some(Drag::Lines { line }) => {
                let (a, b) = (line.min(pos.line), line.max(pos.line));
                let (start, end) = (doc.line_at(a).0, doc.line_at(b).1);
                if pos.line < line {
                    doc.select(end, start);
                } else {
                    doc.select(start, end);
                }
            }
            Some(Drag::Bar) => self.drag_bar(at.y),
            None => {}
        }
    }

    /// Rows to scroll while the mouse is dragged past the text.
    pub(crate) fn editor_autoscroll(&self) -> i32 {
        let (Some(Drag::Text { .. } | Drag::Lines { .. }), Some(at), Some(rect)) =
            (self.editor.drag, self.editor.drag_at, self.hits.editor_text)
        else {
            return 0;
        };
        let Some(file) = self.editor.files.get(self.editor.at) else {
            return 0;
        };
        let speed = |distance: u16| i32::from(distance.div_ceil(2).clamp(1, 5));
        let last = file.doc.top + usize::from(rect.height) >= file.doc.lines().len();
        if at.y < rect.y && file.doc.top > 0 {
            -speed(rect.y - at.y)
        } else if at.y >= rect.bottom() && !last {
            speed(at.y - rect.bottom() + 1)
        } else {
            0
        }
    }

    pub(crate) fn editor_scroll(&mut self, rows: i32) {
        if let Some(file) = self.editor.current() {
            let last = file.doc.lines().len() - 1;
            let top = file.doc.top.saturating_add_signed(rows as isize);
            file.doc.top = top.min(last);
        }
        if let Some(at) = self.editor.drag_at.filter(|_| self.editor.drag.is_some()) {
            self.drag_to(at);
        }
        self.needs_draw = true;
    }

    /// Handles the mouse over the editor; false if it is elsewhere.
    pub(crate) fn editor_mouse(&mut self, mouse: MouseEvent) -> bool {
        if !self.editor_in_front() {
            self.editor.drag = None;
            return false;
        }
        let at = Position::new(mouse.column, mouse.row);
        if self.editor.drag.is_some() {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    self.editor.drag_at = Some(at);
                    self.drag_to(at);
                    return true;
                }
                MouseEventKind::Up(_) | MouseEventKind::Moved | MouseEventKind::Down(_) => {
                    self.editor.drag = None;
                    self.editor.drag_at = None;
                    if matches!(mouse.kind, MouseEventKind::Up(_)) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        if !self.hits.center_rect.is_some_and(|r| r.contains(at)) {
            return false;
        }
        let over = |rect: Option<ratatui::layout::Rect>| rect.is_some_and(|r| r.contains(at));
        let shift = mouse.modifiers.contains(KeyModifiers::SHIFT);
        let token = self
            .hits
            .center_hits
            .iter()
            .find(|(rect, _)| rect.contains(at))
            .map(|(_, token)| token.clone());
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.focus = Focus::Center;
                self.clear_selection();
                if over(self.hits.editor_bar) {
                    self.editor.drag = Some(Drag::Bar);
                    self.drag_bar(at.y);
                } else if let Some(token) = token {
                    self.editor_click(&token);
                } else if over(self.hits.editor_gutter) || over(self.hits.editor_text) {
                    self.press_text(at, shift, over(self.hits.editor_gutter));
                }
            }
            MouseEventKind::Down(MouseButton::Middle) => {
                if let Some(i) = token.and_then(|t| t.strip_prefix("@ed:tab:")?.parse().ok()) {
                    self.close_file(i);
                }
            }
            MouseEventKind::Down(MouseButton::Right) if over(self.hits.editor_text) => {
                self.focus = Focus::Center;
                self.text_menu(at);
            }
            MouseEventKind::ScrollUp if !shift => self.editor_scroll(-3),
            MouseEventKind::ScrollDown if !shift => self.editor_scroll(3),
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollUp => {
                if let Some(file) = self.editor.current() {
                    file.doc.left = file.doc.left.saturating_sub(4);
                }
            }
            MouseEventKind::ScrollRight | MouseEventKind::ScrollDown => {
                if let Some(file) = self.editor.current() {
                    file.doc.left += 4;
                }
            }
            _ => {}
        }
        true
    }

    fn press_text(&mut self, at: Position, shift: bool, gutter: bool) {
        let Some(pos) = self.editor_pos(at) else {
            return;
        };
        if let Some(find) = &mut self.editor.find {
            find.active = false;
        }
        let clicks = match self.editor.click {
            Some((when, last, n)) if when.elapsed() < DOUBLE_CLICK && last == pos && !shift => {
                n % 3 + 1
            }
            _ => 1,
        };
        self.editor.click = Some((Instant::now(), pos, clicks));
        self.editor.drag_at = Some(at);
        let Some(file) = self.editor.current() else {
            return;
        };
        let doc = &mut file.doc;
        if gutter {
            let (from, to) = doc.line_at(pos.line);
            doc.select(from, to);
            self.editor.drag = Some(Drag::Lines { line: pos.line });
            return;
        }
        if shift {
            let from = match doc.selection() {
                Some((a, b)) if doc.cursor() == a => b,
                Some((a, _)) => a,
                None => doc.cursor(),
            };
            doc.select(from, pos);
            self.editor.drag = Some(Drag::Text {
                clicks: 1,
                from,
                to: from,
            });
            return;
        }
        let (from, to) = match clicks {
            2 => doc.word_at(pos),
            3 => doc.line_at(pos.line),
            _ => (pos, pos),
        };
        doc.select(from, to);
        self.editor.drag = Some(Drag::Text { clicks, from, to });
    }

    fn text_menu(&mut self, at: Position) {
        let pos = self.editor_pos(at);
        if let (Some(pos), Some(file)) = (pos, self.editor.current()) {
            let inside = file
                .doc
                .selection()
                .is_some_and(|(a, b)| a <= pos && pos <= b);
            if !inside {
                file.doc.move_to(pos, false);
            }
        }
        let key = |c| Action::Editor(EditorAction::Edit(c));
        let items = vec![
            Item::new("Cut", "Ctrl+X", key('x')),
            Item::new("Copy", "Ctrl+C", key('c')),
            Item::new("Paste", "Ctrl+V", key('v')),
            Item::new("Select all", "Ctrl+A", key('a')),
            Item::new("Find", "Ctrl+F", key('f')),
            Item::new("Replace", "Ctrl+R", key('r')),
            Item::new("Go to line", "Ctrl+G", key('g')),
            Item::new("Comment on or off", "Ctrl+/", key('/')),
            Item::new("Save", "Ctrl+S", Action::Editor(EditorAction::Save)),
        ];
        self.show(Palette::new("Edit", items));
    }

    fn editor_click(&mut self, token: &str) {
        let Some(token) = token.strip_prefix("@ed:") else {
            return;
        };
        if let Some((what, i)) = token.split_once(':') {
            let Ok(i) = i.parse::<usize>() else {
                return;
            };
            if what == "close" {
                self.close_file(i);
            } else if i < self.editor.files.len() {
                if i == self.editor.at {
                    self.editor.files[i].preview = false;
                }
                self.editor.at = i;
                self.show_editor();
            }
            return;
        }
        let at = self.editor.at;
        match token {
            "reload" => return self.reload_file(at),
            "overwrite" => {
                self.save_file(at, true);
                return;
            }
            "next" => return self.find_go(true, false),
            "prev" => return self.find_go(false, false),
            "one" => return self.replace(false),
            "all" => return self.replace(true),
            "unfind" => {
                self.editor.find = None;
                return;
            }
            _ => {}
        }
        let Some(find) = &mut self.editor.find else {
            return;
        };
        match token {
            "find" | "replace" => {
                find.active = true;
                find.in_replace = token == "replace";
            }
            "case" => find.case = !find.case,
            "regex" => find.regex = !find.regex,
            _ => {}
        }
        find.stamp = None;
    }

    // ---- Dialogs ---------------------------------------------------------

    pub(crate) fn run_editor(&mut self, action: EditorAction) {
        let index = |app: &Self, path: &Path| app.editor.index(path);
        match action {
            EditorAction::Open(path) => self.open_file(&path, false),
            EditorAction::OpenOutside(path) => {
                self.open_url(path.to_string_lossy().into_owned());
            }
            EditorAction::QuickOpen => self.quick_open(),
            EditorAction::GoTo => {
                let lines = self.editor.current().map_or(1, |f| f.doc.lines().len());
                let field = Field::new("Line", "", format!("1 to {lines}, or line:column"));
                self.show_form(Form::new(FormKind::GoTo, "Go to line", "Go", vec![field]));
            }
            EditorAction::Save => {
                self.save_file(self.editor.at, false);
            }
            EditorAction::Overwrite(path) => {
                if let Some(i) = index(self, &path) {
                    self.save_file(i, true);
                }
            }
            EditorAction::Reload(path) => {
                if let Some(i) = index(self, &path) {
                    self.reload_file(i);
                }
            }
            EditorAction::SaveAndClose(path) => {
                if let Some(i) = index(self, &path)
                    && self.save_file(i, false)
                {
                    self.drop_file(i);
                }
            }
            EditorAction::CloseAnyway(path) => {
                if let Some(i) = index(self, &path) {
                    self.drop_file(i);
                }
            }
            EditorAction::Edit(c) => {
                if self.editor_in_front() {
                    self.editor_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
                }
            }
            EditorAction::NewFile(dir) => self.ask_name(dir, false),
            EditorAction::NewFolder(dir) => self.ask_name(dir, true),
            EditorAction::Rename(path) => {
                let field = Field::new("Name", file_name(&path), "");
                let intro = display_path(&path);
                let kind = FormKind::RenameFile { path };
                self.show_form(Form::new(kind, "Rename", "Rename", vec![field]).intro(intro));
            }
            EditorAction::AskDelete(path) => self.ask_delete(path),
            EditorAction::Delete(path) => self.delete_path(&path),
        }
    }

    fn ask_name(&mut self, dir: PathBuf, folder: bool) {
        let what = if folder { "New folder" } else { "New file" };
        let field = Field::new("Name", "", "may contain folders: src/new.rs");
        let intro = format!("In {}", display_path(&dir));
        let kind = FormKind::NewPath { dir, folder };
        self.show_form(Form::new(kind, what, "Create", vec![field]).intro(intro));
    }

    pub(crate) fn go_to_line(&mut self, text: &str) -> Result<(), String> {
        let (line, col) = text.split_once(':').unwrap_or((text, "1"));
        let number = |s: &str| s.trim().parse::<usize>().ok().filter(|n| *n > 0);
        let (Some(line), Some(col)) = (number(line), number(col)) else {
            return Err("Enter a line number".to_string());
        };
        if let Some(file) = self.editor.current() {
            let line = line.min(file.doc.lines().len()) - 1;
            let col = byte_at(&file.doc.lines()[line], col - 1);
            file.doc.move_to(Pos::new(line, col), false);
        }
        self.editor.reveal = true;
        Ok(())
    }

    fn quick_open(&mut self) {
        let root = self.active_workspace_dir();
        let intro = format!("Files in {}", display_path(&root));
        let palette = Palette::new("Open file", Vec::new())
            .searchable()
            .intro(intro);
        let from = root.clone();
        let work = async move {
            tokio::task::spawn_blocking(move || Ok(list_files(&from)))
                .await
                .unwrap_or_else(|err| Err(err.to_string()))
        };
        self.show_loading_with(palette, work, move |_, files: Vec<String>| {
            files
                .into_iter()
                .map(|rel| {
                    let (dir, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
                    let action = Action::Editor(EditorAction::Open(root.join(&rel)));
                    Item::new(name, dir, action)
                })
                .collect()
        });
    }

    pub(crate) fn editor_json(&self) -> Value {
        json!({
            "front": self.editor_in_front(),
            "active": self.editor.files.get(self.editor.at).map(|f| f.path.clone()),
            "files": self.editor.files.iter().map(|f| json!({
                "path": f.path,
                "unsaved": f.doc.is_dirty(),
            })).collect::<Vec<_>>(),
        })
    }

    /// Open files follow a renamed file or folder.
    pub(crate) fn editor_renamed(&mut self, from: &Path, to: &Path) {
        for i in 0..self.editor.files.len() {
            let path = self.editor.files[i].path.clone();
            let Ok(rest) = path.strip_prefix(from) else {
                continue;
            };
            let new = if rest.as_os_str().is_empty() {
                to.to_path_buf()
            } else {
                to.join(rest)
            };
            self.remove_backup(&path);
            let file = &mut self.editor.files[i];
            file.name = file_name(&new);
            file.doc.set_name(&file.name);
            file.path = new;
            file.backup = None;
        }
        self.back_up();
    }
}

impl Find {
    fn field(&mut self) -> (&mut String, &mut usize) {
        match &mut self.replace {
            Some(text) if self.in_replace => (text, &mut self.replace_cursor),
            _ => (&mut self.query, &mut self.cursor),
        }
    }
}

/// Files below `root`, without ignored ones if Git can tell.
fn list_files(root: &Path) -> Vec<String> {
    let git = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .stdin(std::process::Stdio::null())
        .output();
    if let Ok(out) = git
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut files: Vec<String> = text
            .split('\0')
            .filter(|f| !f.is_empty())
            .take(MAX_FOUND_FILES)
            .map(str::to_string)
            .collect();
        files.dedup();
        return files;
    }
    let mut files = Vec::new();
    let mut folders = std::collections::VecDeque::from([root.to_path_buf()]);
    let start = Instant::now();
    while let Some(dir) = folders.pop_front() {
        if start.elapsed() > Duration::from_secs(3) {
            break;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let skip = name.to_string_lossy().starts_with('.')
                || name == "node_modules"
                || name == "target";
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if skip {
                continue;
            }
            if kind.is_dir() {
                folders.push_back(entry.path());
            } else if let Ok(rel) = entry.path().strip_prefix(root) {
                files.push(rel.to_string_lossy().into_owned());
                if files.len() >= MAX_FOUND_FILES {
                    return files;
                }
            }
        }
    }
    files
}
