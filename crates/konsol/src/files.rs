//! The "Files" list of each project in the navigation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use konsol_core::{Tone, display_path};
use konsol_ui::model::{NavFile, NavFiles};

use crate::app::App;
use crate::editor::{EditorAction, SavedEditor};
use crate::extras::Action;
use crate::palette::{Item, Palette};

/// Entries shown of one folder, and rows shown of one project.
const MAX_ENTRIES: usize = 1_000;
const MAX_ROWS: usize = 3_000;

#[derive(Debug, Default)]
struct Listing {
    /// Names, folders first.
    entries: Vec<(String, bool)>,
    left_out: usize,
    error: Option<String>,
    changed: Option<SystemTime>,
}

#[derive(Debug, Default)]
pub(crate) struct Tree {
    /// Projects whose list is unfolded.
    open: HashSet<String>,
    folders: HashSet<PathBuf>,
    hidden: bool,
    lists: HashMap<PathBuf, Listing>,
}

fn changed(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).ok()?.modified().ok()
}

fn list(dir: &Path) -> Listing {
    let changed = changed(dir);
    let read = match std::fs::read_dir(dir) {
        Ok(read) => read,
        Err(err) => {
            return Listing {
                error: Some(err.kind().to_string()),
                changed,
                ..Default::default()
            };
        }
    };
    let mut entries: Vec<(String, bool)> = read
        .flatten()
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            let folder = kind.is_dir() || (kind.is_symlink() && entry.path().is_dir());
            Some((entry.file_name().into_string().ok()?, folder))
        })
        .collect();
    entries.sort_by_cached_key(|(name, folder)| (!folder, name.to_lowercase()));
    Listing {
        left_out: entries.len().saturating_sub(MAX_ENTRIES),
        entries,
        error: None,
        changed,
    }
}

impl Tree {
    pub fn save(&self, saved: &mut SavedEditor) {
        saved.trees = self.open.iter().cloned().collect();
        saved.trees.sort();
        let folders = self.folders.iter();
        saved.folders = folders.map(|p| p.to_string_lossy().into_owned()).collect();
        saved.folders.sort();
        saved.hidden = self.hidden;
    }

    pub fn restore(&mut self, saved: &SavedEditor) {
        self.open = saved.trees.iter().cloned().collect();
        self.folders = saved.folders.iter().map(PathBuf::from).collect();
        self.hidden = saved.hidden;
    }

    fn rows<'a>(
        &'a self,
        dir: &Path,
        depth: usize,
        of: &dyn Fn(&Path) -> (bool, bool),
        out: &mut Vec<NavFile<'a>>,
    ) {
        let remark = |name| NavFile {
            id: String::new(),
            name,
            depth,
            folder: None,
            active: false,
            dirty: false,
        };
        let Some(list) = self.lists.get(dir) else {
            return;
        };
        if let Some(err) = &list.error {
            out.push(remark(err));
            return;
        }
        let shown = |name: &str| self.hidden || !name.starts_with('.');
        let all = list.entries.iter().filter(|(name, _)| shown(name));
        for (name, folder) in all.take(MAX_ENTRIES) {
            if out.len() >= MAX_ROWS {
                return;
            }
            let path = dir.join(name);
            let open = self.folders.contains(&path);
            let (active, dirty) = of(&path);
            let kind = if *folder { "folder" } else { "file" };
            out.push(NavFile {
                id: format!("@{kind}:{}", path.display()),
                name,
                depth,
                folder: folder.then_some(open),
                active,
                dirty,
            });
            if *folder && open {
                self.rows(&path, depth + 1, of, out);
            }
        }
        if list.left_out > 0 {
            out.push(remark("… more files"));
        }
    }
}

impl App {
    pub(crate) fn nav_files(&self, id: &str, path: &str) -> Option<NavFiles<'_>> {
        if !self.cfg.features.file_manager {
            return None;
        }
        let open = self.tree.open.contains(id);
        let mut rows = Vec::new();
        if open {
            let front = self.editor_in_front();
            let state = |path: &Path| {
                let file = self.editor.files.iter().enumerate();
                let found = file.into_iter().find(|(_, f)| f.path == path);
                found.map_or((false, false), |(i, f)| {
                    (front && i == self.editor.at, f.doc.is_dirty())
                })
            };
            self.tree.rows(Path::new(path), 0, &state, &mut rows);
        }
        Some(NavFiles {
            open,
            hidden: self.tree.hidden,
            rows,
        })
    }

    /// Read folders that are shown and new or changed.
    pub(crate) fn refresh_tree(&mut self) -> bool {
        if !self.cfg.features.file_manager {
            return false;
        }
        let mut waiting: Vec<PathBuf> = self
            .projects
            .iter()
            .filter(|p| self.tree.open.contains(&p.id))
            .map(|p| PathBuf::from(&p.path))
            .collect();
        let mut shown = HashSet::new();
        let mut new = false;
        while let Some(dir) = waiting.pop() {
            if !shown.insert(dir.clone()) {
                continue;
            }
            let known = self.tree.lists.get(&dir);
            if known.is_none_or(|l| l.changed != changed(&dir)) {
                self.tree.lists.insert(dir.clone(), list(&dir));
                new = true;
            }
            for (name, folder) in &self.tree.lists[&dir].entries {
                let path = dir.join(name);
                if *folder && self.tree.folders.contains(&path) {
                    waiting.push(path);
                }
            }
        }
        self.tree.lists.retain(|dir, _| shown.contains(dir));
        new
    }

    /// Handles rows of the list; false for others.
    pub(crate) fn activate_file_row(&mut self, id: &str) -> bool {
        if let Some(project) = id.strip_prefix("@files:") {
            if !self.tree.open.remove(project) {
                self.tree.open.insert(project.to_string());
            }
        } else if id == "@hidden-files" {
            self.tree.hidden = !self.tree.hidden;
        } else if let Some(path) = id.strip_prefix("@folder:") {
            let path = PathBuf::from(path);
            if !self.tree.folders.remove(&path) {
                self.tree.folders.insert(path);
            }
        } else if let Some(path) = id.strip_prefix("@file:") {
            self.open_file(Path::new(path), true);
            return true;
        } else {
            return false;
        }
        self.refresh_tree();
        self.state_dirty = true;
        true
    }

    /// Keys on the selected row; false if they mean something else.
    pub(crate) fn file_row_key(&mut self, key: crossterm::event::KeyCode) -> bool {
        use crossterm::event::KeyCode::{Char, Delete, F, Left, Right};
        let Some(id) = self.panel_selected[0].clone() else {
            return false;
        };
        let open = if let Some(project) = id.strip_prefix("@files:") {
            Some(self.tree.open.contains(project))
        } else {
            let folder = id.strip_prefix("@folder:");
            folder.map(|p| self.tree.folders.contains(Path::new(p)))
        };
        let file = id.starts_with("@file:") || id.starts_with("@folder:");
        match key {
            Right if open == Some(false) => self.activate_file_row(&id),
            Left if open == Some(true) => self.activate_file_row(&id),
            Left if file => {
                // Up to the folder that contains it.
                let path = id.split_once(':').map_or("", |(_, path)| path);
                let parent = Path::new(path).parent().unwrap_or(Path::new(""));
                let parent = format!("@folder:{}", parent.display());
                if self.hits.action_order[0].contains(&parent) {
                    self.panel_selected[0] = Some(parent);
                }
                true
            }
            Char('.') => self.activate_file_row("@hidden-files"),
            Char('m') | F(2) | Delete if file || open.is_some() => {
                self.open_file_menu(&id);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn open_file_menu(&mut self, id: &str) -> bool {
        let own = id
            .strip_prefix("@file:")
            .or_else(|| id.strip_prefix("@folder:"));
        let root = id.strip_prefix("@files:").and_then(|id| {
            let project = self.projects.iter().find(|p| p.id == id);
            project.map(|p| p.path.clone())
        });
        let Some(path) = own.map(PathBuf::from).or(root.map(PathBuf::from)) else {
            return false;
        };
        let dir = if id.starts_with("@file:") {
            path.parent().unwrap_or(&path).to_path_buf()
        } else {
            path.clone()
        };
        let editor = |a| Action::Editor(a);
        let mut items = Vec::new();
        if id.starts_with("@file:") {
            items.push(Item::new(
                "Open",
                "",
                editor(EditorAction::Open(path.clone())),
            ));
            let outside = editor(EditorAction::OpenOutside(path.clone()));
            items.push(Item::new("Open with its own program", "", outside));
        }
        items.extend([
            Item::new("New file", "", editor(EditorAction::NewFile(dir.clone()))),
            Item::new(
                "New folder",
                "",
                editor(EditorAction::NewFolder(dir.clone())),
            ),
            Item::new(
                "Shell here",
                "",
                Action::ShellIn(dir.to_string_lossy().into_owned()),
            ),
            Item::new(
                "Copy the path",
                "",
                Action::CopyText(path.to_string_lossy().into_owned()),
            ),
        ]);
        if own.is_some() {
            items.push(Item::new(
                "Rename",
                "",
                editor(EditorAction::Rename(path.clone())),
            ));
            let delete = editor(EditorAction::AskDelete(path.clone()));
            items.push(Item::new("Delete…", "", delete).tone(Tone::Danger));
        }
        self.show(Palette::new("File", items).intro(display_path(&path)));
        true
    }

    /// `name` may name folders that do not exist yet.
    pub(crate) fn create_path(
        &mut self,
        dir: &Path,
        name: &str,
        folder: bool,
    ) -> Result<(), String> {
        let name = name.trim_matches('/');
        let outside = Path::new(name)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)));
        if name.is_empty() || outside {
            return Err("Enter a name".to_string());
        }
        let path = dir.join(name);
        if path.symlink_metadata().is_ok() {
            return Err(format!("{name} already exists"));
        }
        let parent = path.parent().unwrap_or(dir).to_path_buf();
        let made = if folder {
            std::fs::create_dir_all(&path)
        } else {
            std::fs::create_dir_all(&parent)
                .and_then(|()| std::fs::File::create_new(&path).map(drop))
        };
        made.map_err(|err| err.to_string())?;
        // Show it in the list.
        for part in parent.ancestors().take_while(|p| p.starts_with(dir)) {
            self.tree.folders.insert(part.to_path_buf());
        }
        self.refresh_tree();
        if !folder {
            self.open_file(&path, false);
        }
        self.state_dirty = true;
        Ok(())
    }

    pub(crate) fn rename_path(&mut self, path: &Path, name: &str) -> Result<(), String> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err("Enter a name without slashes".to_string());
        }
        let to = path.with_file_name(name);
        if to == path {
            return Ok(());
        }
        // Where case does not matter, both can be the same file.
        let same = |a: &Path, b: &Path| {
            std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok()
                && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
        };
        if to.symlink_metadata().is_ok() && !same(path, &to) {
            return Err(format!("{name} already exists"));
        }
        std::fs::rename(path, &to).map_err(|err| err.to_string())?;
        let inside: Vec<PathBuf> = self.tree.folders.iter().cloned().collect();
        for old in inside {
            if let Ok(rest) = old.strip_prefix(path) {
                self.tree.folders.remove(&old);
                // Joining an empty rest would add a slash.
                let rest = (rest != Path::new("")).then(|| to.join(rest));
                self.tree.folders.insert(rest.unwrap_or_else(|| to.clone()));
            }
        }
        self.editor_renamed(path, &to);
        self.refresh_tree();
        self.state_dirty = true;
        Ok(())
    }

    pub(crate) fn ask_delete(&mut self, path: PathBuf) {
        let link = path.symlink_metadata().is_ok_and(|m| m.is_symlink());
        let full =
            !link && std::fs::read_dir(&path).is_ok_and(|mut entries| entries.next().is_some());
        if full {
            let shell = path.to_string_lossy().into_owned();
            let items = vec![
                Item::new("Shell there", "", Action::ShellIn(shell)),
                Item::new("Cancel", "", Action::Nothing),
            ];
            let text =
                "The folder is not empty. Konsol only deletes single files and empty folders.";
            self.show(Palette::new("Delete", items).intro(text));
            return;
        }
        let delete = Action::Editor(EditorAction::Delete(path.clone()));
        let items = vec![
            Item::new("Cancel", "", Action::Nothing),
            Item::new("Delete", "cannot be undone", delete).tone(Tone::Danger),
        ];
        let intro = format!("Delete {} for good?", display_path(&path));
        self.show(Palette::new("Delete", items).intro(intro));
    }

    pub(crate) fn delete_path(&mut self, path: &Path) {
        let folder = path.symlink_metadata().is_ok_and(|m| m.is_dir());
        let done = if folder {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        };
        match done {
            Ok(()) => self.toast(format!("Deleted {}", display_path(path)), Tone::Info),
            Err(err) => self.toast(format!("Not deleted: {err}"), Tone::Danger),
        }
        self.refresh_tree();
    }
}
