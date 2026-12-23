//! Files dropped on the window and pictures from the clipboard.
//!
//! No terminal tells its programs about a drop. Each one enters the paths as
//! text, but in its own way: as a paste or as if typed, with quotes, with
//! backslashes, as `file://` addresses or as they are.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::{FutureExt, StreamExt};
use konsol_core::{Focus, Tone};
use konsol_ui::model::OrchestrationTab;

use crate::app::App;
use crate::text_input;

const MAX_TEXT: usize = 64 * 1024;
const MAX_FILES: usize = 100;
/// Pasted pictures are deleted after this time.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// How long the clipboard may take before Ctrl+V does what it did anyway.
const CLIPBOARD_WAIT: Duration = Duration::from_millis(1500);

fn from_uri(text: &str) -> Option<PathBuf> {
    let rest = text.strip_prefix("file://")?;
    // The host is empty, `localhost` or the name of this computer.
    let path = &rest[rest.find('/')?..];
    let (mut bytes, mut left) = (Vec::new(), path.as_bytes());
    while let [first, after @ ..] = left {
        left = after;
        let hex = (*first == b'%')
            .then(|| std::str::from_utf8(after.get(..2)?).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if hex.is_some() {
            left = &after[2..];
        }
        bytes.push(hex.unwrap_or(*first));
    }
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

fn existing(text: &str) -> Option<PathBuf> {
    let path = if text.starts_with("file://") {
        from_uri(text)?
    } else if let Some(rest) = text.strip_prefix("~/") {
        dirs::home_dir()?.join(rest)
    } else {
        PathBuf::from(text)
    };
    (path.is_absolute() && path.symlink_metadata().is_ok()).then_some(path)
}

/// Words as a shell reads them; `None` if a quote is not closed.
fn words(text: &str) -> Option<Vec<String>> {
    let (mut out, mut word, mut quote) = (Vec::new(), None::<String>, None);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, ' ' | '\n' | '\r' | '\t') => out.extend(word.take()),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (Some(q), _) if c == q => quote = None,
            (None | Some('"'), '\\') => word.get_or_insert_default().push(chars.next()?),
            _ => word.get_or_insert_default().push(c),
        }
    }
    out.extend(word);
    quote.is_none().then_some(out)
}

/// The files that `text` names, if it names nothing else and all exist.
pub(crate) fn dropped(text: &str) -> Option<Vec<PathBuf>> {
    let text = text.trim();
    if !text.starts_with(['/', '\'', '"', '~', 'f', '\\']) || text.len() > MAX_TEXT {
        return None;
    }
    let all = |parts: Vec<&str>| -> Option<Vec<PathBuf>> {
        if parts.is_empty() || parts.len() > MAX_FILES {
            return None;
        }
        parts.into_iter().map(existing).collect()
    };
    let lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    // As it is first: names may contain spaces, quotes and backslashes.
    all(lines.collect()).or_else(|| all(words(text)?.iter().map(String::as_str).collect()))
}

/// One word for a shell, only changed if that is needed.
fn quoted(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = |c: char| c.is_alphanumeric() || "/._-+,:@%".contains(c);
    if text.chars().all(plain) {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// What agents understand as the path of an attachment.
fn escaped(path: &Path) -> String {
    let mut out = String::new();
    for c in path.to_string_lossy().chars() {
        if c == ' ' || "\\'\"()[]{}&;|<>*?$`!#".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A character that was typed or that a terminal entered for a drop.
fn plain_char(event: &Event) -> Option<char> {
    match event {
        Event::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers,
            kind: KeyEventKind::Press,
            ..
        }) if (*modifiers - KeyModifiers::SHIFT).is_empty() => Some(*c),
        _ => None,
    }
}

/// Some terminals (Terminator, others with the same widget) enter a dropped
/// path as if it was typed. Nobody types that fast, so turn it into a paste.
pub(crate) async fn gather(first: Event, events: &mut EventStream) -> Vec<Event> {
    let start = plain_char(&first).filter(|c| "/'\"~f\\".contains(*c));
    let Some(start) = start else {
        return vec![first];
    };
    let mut text = String::from(start);
    let mut all = vec![first];
    while text.len() < MAX_TEXT {
        // Only wait once it is clear that this is not a person.
        let next = if all.len() < 6 {
            events.next().now_or_never()
        } else {
            tokio::time::timeout(Duration::from_millis(15), events.next())
                .await
                .ok()
        };
        let Some(Some(Ok(event))) = next else {
            break;
        };
        let c = plain_char(&event);
        all.push(event);
        match c {
            Some(c) => text.push(c),
            None => {
                let last = all.pop();
                return as_paste(all, text).into_iter().chain(last).collect();
            }
        }
    }
    as_paste(all, text)
}

fn as_paste(all: Vec<Event>, text: String) -> Vec<Event> {
    if all.len() >= 4 && dropped(&text).is_some() {
        vec![Event::Paste(text)]
    } else {
        all
    }
}

/// Where a picture or file can be entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taker {
    Agent,
    Shell,
    /// Another program, for which Ctrl+V has its own meaning.
    Other,
}

const AGENTS: [&str; 14] = [
    "claude",
    "opencode",
    "codex",
    "agy",
    "antigravity",
    "gemini",
    "copilot",
    "cursor-agent",
    "aider",
    "amp",
    "goose",
    "qwen",
    "crush",
    "droid",
];

/// Whether `pid` is a coding agent that was started by hand.
fn is_agent(pid: u32) -> bool {
    let args = std::process::Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output();
    let args = args.map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
    // The second word is the script if the first one is an interpreter.
    args.unwrap_or_default()
        .split_whitespace()
        .take(2)
        .any(|w| {
            let name = Path::new(w).file_stem().unwrap_or_default();
            AGENTS.iter().any(|a| name == *a)
        })
}

/// What Ctrl+V finds besides text.
enum Found {
    Files(Vec<PathBuf>),
    Picture(Vec<u8>),
    Nothing,
}

fn look() -> Found {
    if cfg!(test) {
        return Found::Nothing;
    }
    if let Some(files) = crate::clipboard::read_files() {
        return Found::Files(files);
    }
    // Spreadsheets offer their cells as text and as a picture.
    if crate::clipboard::read_from_system_clipboard().is_some_and(|t| !t.is_empty()) {
        return Found::Nothing;
    }
    crate::clipboard::read_picture().map_or(Found::Nothing, Found::Picture)
}

impl App {
    fn taker(&self) -> Taker {
        let Some(tab) = self.tabs.get(self.active) else {
            return Taker::Other;
        };
        let Some(handle) = &tab.terminal.handle else {
            return Taker::Other;
        };
        let agent = tab.terminal.agent.as_deref();
        if agent.is_some_and(|a| a != "shell") {
            return Taker::Agent;
        }
        match handle.foreground_program() {
            Some(pid) if is_agent(pid) => Taker::Agent,
            None if handle.at_shell_prompt() => Taker::Shell,
            _ => Taker::Other,
        }
    }

    /// Enter files where the user is writing. False if there is no such place.
    pub(crate) fn enter_files(&mut self, files: &[PathBuf], space: bool) -> bool {
        let join = |f: fn(&Path) -> String| {
            let list: Vec<String> = files.iter().map(|p| f(p)).collect();
            list.join(" ")
        };
        let end = if space { " " } else { "" };
        if self.overlay.is_some() {
            let text = match files {
                [one] => one.to_string_lossy().into_owned(),
                _ => join(quoted),
            };
            self.paste_text(&text);
            return true;
        }
        self.focus = Focus::Center;
        if let Some(id) = self.active_orchestration.clone() {
            if self.orch_tab.get(&id).copied() != Some(OrchestrationTab::Comms) {
                self.toast("Open Agent Comms to send a file", Tone::Info);
                return true;
            }
            self.orch_comms_composing.insert(id, true);
            self.paste_text(&format!("{} ", join(quoted)));
            return true;
        }
        if self.active_project.is_some() {
            return false;
        }
        if self.editor_in_front() {
            self.paste_text(&join(|p| p.to_string_lossy().into_owned()));
            return true;
        }
        let taker = self.taker();
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return false;
        };
        if tab.terminal.is_acp() {
            for path in files {
                let name = quoted(path);
                text_input::insert_str(
                    &mut tab.terminal.acp_input,
                    &mut tab.terminal.acp_input_cursor,
                    &format!("{name} "),
                    1_000_000,
                );
                tab.terminal.acp_files.push((name, path.clone()));
            }
            return true;
        }
        let Some(handle) = tab.terminal.handle.clone() else {
            return false;
        };
        tab.scrollback = 0;
        handle.set_scrollback(0);
        if taker == Taker::Agent && handle.takes_pastes() {
            // Agents attach a picture if the paste is nothing but its path.
            for (i, path) in files.iter().enumerate() {
                if i > 0 {
                    let _ = handle.write(b" ");
                }
                let _ = handle.paste(&escaped(path));
            }
        } else {
            let _ = handle.paste(&format!("{}{end}", join(quoted)));
        }
        true
    }

    /// Files whose names are still in the prompt.
    pub(crate) fn take_attached(files: &mut Vec<(String, PathBuf)>, text: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for (name, path) in files.drain(..) {
            if text.contains(&name) && !out.contains(&path) {
                out.push(path);
            }
        }
        out
    }

    /// Ctrl+V in a terminal. False if the program there gets the key.
    pub(crate) fn paste_key(&mut self, key: KeyEvent) -> bool {
        let is_v = matches!(key.code, KeyCode::Char('v' | 'V'))
            && (key.modifiers - KeyModifiers::SHIFT == KeyModifiers::CONTROL
                || key.modifiers == KeyModifiers::SUPER);
        if !is_v || !self.tab_in_front() || self.taker() == Taker::Other {
            return false;
        }
        self.paste_picture(Some(key));
        true
    }

    /// Enter files or a picture from the clipboard; if there are none, the
    /// program gets `key`.
    pub(crate) fn paste_picture(&mut self, key: Option<KeyEvent>) {
        let place = |app: &Self| {
            let tab = app.tabs.get(app.active).map(|t| t.id.clone());
            (tab, app.active_orchestration.clone(), app.overlay.is_some())
        };
        let from = place(self);
        let work = async move {
            let look = tokio::task::spawn_blocking(look);
            match tokio::time::timeout(CLIPBOARD_WAIT, look).await {
                Ok(Ok(found)) => found,
                _ => Found::Nothing,
            }
        };
        self.in_background(work, move |app, found| {
            let same = place(app) == from;
            let files = match found {
                Found::Nothing => {
                    if let Some(key) = key.filter(|_| same) {
                        app.send_key(key);
                    }
                    return;
                }
                Found::Files(files) => files,
                Found::Picture(png) => match app.save_picture(&png) {
                    Ok(path) => vec![path],
                    Err(err) => {
                        app.toast(format!("The picture was not saved: {err}"), Tone::Danger);
                        return;
                    }
                },
            };
            if !same || !app.enter_files(&files, true) {
                app.toast("Nothing here takes a picture or file", Tone::Info);
            }
            app.needs_draw = true;
        });
    }

    fn save_picture(&self, png: &[u8]) -> std::io::Result<PathBuf> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let dir = self.state_dir().join("pasted");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        for old in std::fs::read_dir(&dir)?.flatten() {
            let made = old.metadata().and_then(|m| m.modified());
            let age = made
                .ok()
                .and_then(|m| SystemTime::now().duration_since(m).ok());
            if age.is_some_and(|a| a > KEEP) {
                let _ = std::fs::remove_file(old.path());
            }
        }
        let time = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
        let path = dir.join(format!("picture-{time}.png"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(png)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_way_to_enter_a_dropped_file_is_understood() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        let make = |name: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, "x").unwrap();
            path
        };
        let plain = make("a.png");
        let hard = make("it's (1) ğ.png");
        let both = Some(vec![plain.clone(), hard.clone()]);
        for text in [
            // Terminator, GNOME Terminal
            format!("'{dir}/a.png' '{dir}/it'\\''s (1) ğ.png' "),
            // iTerm2, Terminal.app, Ghostty, WezTerm
            format!("{dir}/a.png {dir}/it\\'s\\ \\(1\\)\\ ğ.png"),
            // kitty, and files that were copied in a file manager
            format!("{dir}/a.png\n{dir}/it's (1) ğ.png"),
            format!("file://{dir}/a.png\r\nfile://{dir}/it's%20(1)%20%C4%9F.png\r\n"),
            format!("file://localhost{dir}/a.png \"{dir}/it's (1) ğ.png\""),
        ] {
            assert_eq!(dropped(&text), both, "{text}");
        }
        assert_eq!(
            dropped(&format!("{dir}/it's (1) ğ.png")),
            Some(vec![hard.clone()])
        );
        for text in [
            "",
            "/",
            "/nonexistent/file.png",
            "for i in 1 2",
            "'not closed",
            "file://",
            "file:///%zz",
            &format!("{dir}/a.png | cat"),
            &format!("cat {dir}/a.png"),
        ] {
            assert!(
                dropped(text).is_none_or(|d| d == [Path::new("/")]),
                "{text}"
            );
        }
        // Both forms lead back to the same file.
        for path in [&plain, &hard] {
            assert_eq!(dropped(&quoted(path)), Some(vec![path.clone()]));
            assert_eq!(dropped(&escaped(path)), Some(vec![path.clone()]));
        }
        assert_eq!(quoted(&plain), plain.to_str().unwrap());

        let keys = |text: &str| -> Vec<Event> {
            let key = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            text.chars().map(key).collect()
        };
        let text = format!("'{dir}/a.png' ");
        assert_eq!(as_paste(keys(&text), text.clone()), [Event::Paste(text)]);
        let typed = "/usr/nothing-here";
        assert_eq!(as_paste(keys(typed), typed.into()), keys(typed));
    }
}
