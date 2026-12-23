//! Lists to look after things that pile up: waiting prompts, worktrees and
//! the environment variables of projects.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use konsol_core::{
    AppCommand, SendMode, TaskStatus, Tone, WorktreeRecord, display_path, expand_tilde,
};
use konsol_ui::text::ellipsize;

use crate::app::App;
use crate::extras::{Action, FormKind};
use crate::palette::{Field, Form, Item, Palette};
use crate::worktree;

pub(crate) type ProjectEnv = BTreeMap<String, BTreeMap<String, String>>;

/// A prompt that waits until its agent is free.
#[derive(Debug, Clone)]
pub struct Waiting {
    /// Task id, or tab id when `turn` is set.
    owner: String,
    text: String,
    /// Handed to the ACP session already, which starts it after this turn.
    turn: Option<u64>,
}

/// A worktree with what is needed to judge whether it can go.
#[derive(Debug, Clone)]
pub struct WorktreeInfo {
    record: WorktreeRecord,
    used_by: Option<String>,
    missing: bool,
    /// Uncommitted files; `None` when Git could not tell.
    dirty: Option<usize>,
    /// Commits that are on no other branch.
    own_commits: Option<usize>,
    modified: Option<std::time::SystemTime>,
}

impl WorktreeInfo {
    /// Nothing is lost with it.
    fn disposable(&self) -> bool {
        self.used_by.is_none()
            && (self.missing || (self.dirty == Some(0) && self.own_commits == Some(0)))
    }

    fn state(&self) -> (String, Tone) {
        if let Some(user) = &self.used_by {
            return (format!("used by {user}"), Tone::Info);
        }
        if self.missing {
            return ("folder is gone".into(), Tone::Muted);
        }
        let mut parts = Vec::new();
        match self.dirty {
            Some(0) => {}
            Some(n) => parts.push(format!("{n} uncommitted file(s)")),
            None => parts.push("state unknown".into()),
        }
        match self.own_commits {
            Some(0) => {}
            Some(n) => parts.push(format!("{n} commit(s) not merged")),
            None if self.dirty.is_some() => parts.push("commits unknown".into()),
            None => {}
        }
        if parts.is_empty() {
            ("merged or unchanged".into(), Tone::Success)
        } else {
            (parts.join(", "), Tone::Warning)
        }
    }
}

fn one_line(text: &str, width: usize) -> String {
    ellipsize(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        width,
    )
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `path` without symbolic links, as Git reports it. The last part may be gone.
fn real_path(path: &Path) -> PathBuf {
    let real = std::fs::canonicalize(path).ok().or_else(|| {
        let parent = std::fs::canonicalize(path.parent()?).ok()?;
        Some(parent.join(path.file_name()?))
    });
    real.unwrap_or_else(|| path.to_path_buf())
}

impl App {
    // ---- Waiting prompts -----------------------------------------------

    pub(crate) fn waiting_prompts(&self) -> Vec<Waiting> {
        let queued = self.tasks.iter().flat_map(|task| {
            task.queue.iter().map(|text| Waiting {
                owner: task.id.clone(),
                text: text.clone(),
                turn: None,
            })
        });
        let handed_over = self.tabs.iter().flat_map(|tab| {
            let list = tab.terminal.acp.as_ref().map(|acp| acp.queued());
            list.unwrap_or_default()
                .into_iter()
                .map(|(id, text)| Waiting {
                    owner: tab.id.clone(),
                    text,
                    turn: Some(id),
                })
        });
        handed_over.chain(queued).collect()
    }

    /// Prompts that wait for the tab in front.
    pub(crate) fn waiting_here(&self) -> usize {
        let Some(tab) = self.tabs.get(self.active) else {
            return 0;
        };
        let task = tab.terminal.task_id.as_ref();
        let task = task.and_then(|id| self.tasks.iter().find(|t| &t.id == id));
        task.map_or(0, |t| t.queue.len())
            + tab
                .terminal
                .acp
                .as_ref()
                .map_or(0, |acp| acp.queued().len())
    }

    fn owner_title(&self, w: &Waiting) -> &str {
        let task = self.tasks.iter().find(|t| t.id == w.owner);
        let tab = self.tabs.iter().find(|t| t.id == w.owner);
        task.map(|t| t.title.as_str())
            .or(tab.map(|t| t.title.as_str()))
            .unwrap_or("closed tab")
    }

    pub(crate) fn open_waiting_prompts(&mut self) {
        let items = self
            .waiting_prompts()
            .into_iter()
            .map(|w| {
                let detail = one_line(self.owner_title(&w), 30);
                Item::new(
                    one_line(&w.text, 120),
                    detail,
                    Action::PromptMenu(Box::new(w)),
                )
            })
            .collect();
        let mut palette = Palette::new("Waiting prompts", items)
            .searchable()
            .intro("Sent when the agent is done with what it is doing.");
        palette.empty = "No prompt is waiting".into();
        self.show(palette);
    }

    pub(crate) fn open_prompt_menu(&mut self, w: Waiting) {
        let boxed = || Box::new(w.clone());
        let acp = w.turn.is_some()
            || self
                .task_tab(&w.owner)
                .is_some_and(|i| self.tabs[i].terminal.is_acp());
        let how = if acp {
            "interrupts the current turn"
        } else {
            "typed into the running agent"
        };
        let items = vec![
            Item::new("Send now", how, Action::PromptNow(boxed())),
            Item::new("Do not send", "", Action::PromptDrop(boxed())).tone(Tone::Danger),
            Item::new("Copy the text", "", Action::CopyText(w.text.clone())),
        ];
        let text: String = w.text.chars().take(1500).collect();
        let title = format!("Prompt for {}", one_line(self.owner_title(&w), 40));
        self.show(Palette::new(&title, items).intro(text));
    }

    fn task_tab(&self, task: &str) -> Option<usize> {
        let task = self.tasks.iter().find(|t| t.id == task)?;
        let tab = task.tab_id.as_ref()?;
        self.tabs.iter().position(|t| &t.id == tab)
    }

    /// Take a prompt out of its queue; `None` when it was sent meanwhile.
    fn withdraw(&mut self, w: &Waiting) -> Option<usize> {
        if let Some(turn) = w.turn {
            let tab = self.tabs.iter().find(|t| t.id == w.owner)?;
            return tab.terminal.acp.as_ref()?.withdraw(turn).then_some(0);
        }
        let task = self.tasks.iter_mut().find(|t| t.id == w.owner)?;
        let at = task.queue.iter().position(|text| *text == w.text)?;
        task.queue.remove(at);
        self.state_dirty = true;
        Some(at)
    }

    pub(crate) fn drop_prompt(&mut self, w: &Waiting) {
        if self.withdraw(w).is_none() {
            self.toast("This prompt was sent already", Tone::Warning);
        } else {
            let text = format!("Not sent: {}", one_line(&w.text, 60));
            if let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|t| w.turn.is_some() && t.id == w.owner)
            {
                // The transcript shows it as sent.
                tab.terminal.transcript.push(konsol_core::TranscriptEntry {
                    at: crate::app::clock_now(),
                    kind: konsol_core::TranscriptKind::System,
                    title: None,
                    text: text.clone(),
                    tone: Tone::Muted,
                    status: None,
                    call_id: None,
                });
            }
            self.toast(text, Tone::Success);
        }
        if !self.waiting_prompts().is_empty() {
            self.open_waiting_prompts();
        }
    }

    pub(crate) fn send_prompt_now(&mut self, w: &Waiting) {
        let tab = if w.turn.is_some() {
            self.tabs.iter().position(|t| t.id == w.owner)
        } else {
            self.task_tab(&w.owner)
        };
        let acp = tab.and_then(|i| self.tabs[i].terminal.acp.clone());
        if let (Some(acp), Some(turn)) = (&acp, w.turn) {
            if acp.prefer(turn) {
                acp.cancel();
            } else {
                self.toast("This prompt was sent already", Tone::Warning);
            }
            return;
        }
        let Some(at) = self.withdraw(w) else {
            self.toast("This prompt was sent already", Tone::Warning);
            return;
        };
        let busy = acp.as_ref().is_some_and(|acp| acp.is_busy());
        let sent = self.cmd_task_send(&w.owner, w.text.clone(), true, SendMode::Steer);
        match (sent, acp) {
            (Ok(_), Some(acp)) if busy => {
                // It was added behind the current turn.
                if let Some((turn, _)) = acp.queued().last() {
                    acp.prefer(*turn);
                    acp.cancel();
                }
            }
            (Ok(_), _) => {}
            (Err(err), _) => {
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == w.owner) {
                    let at = at.min(task.queue.len());
                    task.queue.insert(at, w.text.clone());
                }
                self.toast(err.to_string(), Tone::Danger);
            }
        }
    }

    // ---- Worktrees -----------------------------------------------------

    /// Who still needs the worktree at `path`.
    fn worktree_user(&self, path: &str) -> Option<String> {
        let dir = real_path(Path::new(path));
        let tab = self
            .tabs
            .iter()
            .find(|t| t.terminal.is_alive() && real_path(&t.workspace).starts_with(&dir));
        let task = self.tasks.iter().find(|t| {
            t.worktree.as_ref().is_some_and(|w| w.path == path)
                && (t.verifying
                    || matches!(
                        t.status,
                        TaskStatus::Queued | TaskStatus::Starting | TaskStatus::Working
                    ))
        });
        tab.map(|t| format!("tab {}", t.title))
            .or(task.map(|t| format!("task {}", t.title)))
    }

    pub(crate) fn open_worktrees(&mut self) {
        let known = self.worktrees.clone();
        let mut repos: Vec<PathBuf> = known.iter().map(|w| PathBuf::from(&w.repo)).collect();
        repos.extend(self.projects.iter().map(|p| PathBuf::from(&p.path)));
        repos.sort();
        repos.dedup();
        let root = real_path(&self.cfg.worktree_root());
        let merged: BTreeMap<String, String> = self
            .tasks
            .iter()
            .filter_map(|t| t.worktree.as_ref())
            .filter_map(|w| Some((w.path.clone(), w.merged_sha.clone()?)))
            .collect();
        let mut palette = Palette::new("Worktrees", Vec::new()).searchable();
        palette.empty = "Konsol has no worktrees".into();
        self.show_loading_with(
            palette,
            async move {
                let mut records = known;
                for repo in repos {
                    for (path, branch) in worktree::list_worktrees(&repo).await {
                        // Also those that Konsol made but no longer remembers.
                        let path = real_path(&path);
                        let ours = path.starts_with(&root)
                            && !records
                                .iter()
                                .any(|r| real_path(Path::new(&r.path)) == path);
                        if let (true, Some(branch)) = (ours, branch) {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            records.push(WorktreeRecord {
                                id: String::new(),
                                name: name.into_owned(),
                                branch,
                                path: path.to_string_lossy().into_owned(),
                                repo: repo.to_string_lossy().into_owned(),
                                base: None,
                                base_sha: None,
                                task_id: None,
                                created_at: String::new(),
                            });
                        }
                    }
                }
                let merged = &merged;
                let checks = records.into_iter().map(|record| async move {
                    let repo = Path::new(&record.repo);
                    let mut own_commits = worktree::own_commits(repo, &record.branch).await;
                    // Squashed work is on the target branch as another commit.
                    if own_commits != Some(0)
                        && let Some(sha) = merged.get(&record.path)
                        && worktree::work_is_in(repo, &record.branch, sha).await
                    {
                        own_commits = Some(0);
                    }
                    let dir = PathBuf::from(&record.path);
                    let missing = !dir.is_dir();
                    let dirty = worktree::status_porcelain(&dir).await.ok();
                    WorktreeInfo {
                        own_commits,
                        dirty: dirty.filter(|_| !missing).map(|s| s.lines().count()),
                        modified: std::fs::metadata(&dir).and_then(|m| m.modified()).ok(),
                        missing,
                        used_by: None,
                        record,
                    }
                });
                Ok(futures::future::join_all(checks).await)
            },
            |app, mut found: Vec<WorktreeInfo>| {
                for info in &mut found {
                    info.used_by = app.worktree_user(&info.record.path);
                }
                found.sort_by_key(|i| (!i.disposable(), i.used_by.is_some(), i.modified));
                worktree_items(found)
            },
        );
    }

    pub(crate) fn open_worktree_menu(&mut self, info: WorktreeInfo) {
        let mut items = Vec::new();
        let remove = |force| Action::WorktreeRemove {
            list: vec![info.clone()],
            force,
        };
        if info.used_by.is_none() {
            if info.missing {
                items.push(Item::new("Forget it", "the folder is gone", remove(false)));
            } else if info.dirty == Some(0) {
                let branch = if info.own_commits == Some(0) {
                    "and its branch"
                } else {
                    "the branch with its commits stays"
                };
                items.push(Item::new("Remove the folder", branch, remove(false)));
            } else {
                let what = match info.dirty {
                    Some(n) => format!("Remove and lose {n} uncommitted file(s)"),
                    None => "Remove without knowing its state".to_string(),
                };
                items.push(Item::new(what, "cannot be undone", remove(true)).tone(Tone::Danger));
            }
        }
        if !info.missing {
            let path = info.record.path.clone();
            items.push(Item::new("Open a shell there", "", Action::ShellIn(path)));
        }
        items.push(Item::new("Back", "", Action::Worktrees));
        let intro = format!(
            "{}\nBranch {} · {}",
            display_path(Path::new(&info.record.path)),
            info.record.branch,
            info.state().0
        );
        self.show(Palette::new(&info.record.name, items).intro(intro));
    }

    pub(crate) fn remove_worktrees(&mut self, list: Vec<WorktreeInfo>, force: bool) {
        for info in list {
            // Somebody may have started to work there meanwhile.
            if let Some(user) = self.worktree_user(&info.record.path) {
                let text = format!("Kept {}: used by {user}", info.record.name);
                self.toast(text, Tone::Warning);
                continue;
            }
            let path = info.record.path.clone();
            if !self.worktrees.iter().any(|w| w.path == path) {
                let id = self.next_id("wt");
                self.worktrees.push(WorktreeRecord { id, ..info.record });
            }
            self.pending_commands.push(AppCommand::WorktreeRemove {
                path,
                force,
                delete_branch: true,
            });
        }
    }

    // ---- Environment of projects ----------------------------------------

    /// The project that `dir` belongs to, also through a worktree.
    pub(crate) fn project_of(&self, dir: &Path) -> Option<&konsol_core::Project> {
        let worktree = self
            .worktrees
            .iter()
            .filter(|w| dir.starts_with(&w.path))
            .max_by_key(|w| w.path.len());
        let dir = worktree.map_or(dir, |w| Path::new(&w.repo));
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        self.projects
            .iter()
            .filter(|p| dir.starts_with(&p.path))
            .max_by_key(|p| p.path.len())
    }

    pub(crate) fn project_env_for(&self, dir: &Path) -> Vec<(String, String)> {
        let vars = self
            .project_of(dir)
            .and_then(|p| self.project_env.get(&p.id));
        vars.into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub(crate) fn load_project_env(&mut self, path: PathBuf) {
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(env) => {
                    self.project_env = env;
                    if let Ok(value) = serde_json::to_value(&self.project_env) {
                        self.env_written.note(&path, value);
                    }
                }
                Err(err) => {
                    // Do not overwrite what the user may still repair.
                    let text = format!("{} is damaged: {err}", display_path(&path));
                    self.toast(text, Tone::Danger);
                    return;
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.env_written.note(&path, serde_json::json!({}));
            }
            Err(err) => {
                self.toast(
                    format!("Cannot read {}: {err}", display_path(&path)),
                    Tone::Danger,
                );
                return;
            }
        }
        self.project_env_path = Some(path);
    }

    fn save_project_env(&self) -> Result<(), String> {
        let Some(path) = &self.project_env_path else {
            if cfg!(test) {
                return Ok(());
            }
            return Err("The variables file could not be read, so it is not changed".into());
        };
        let ours = serde_json::to_value(&self.project_env).map_err(|e| e.to_string())?;
        let read = || serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok();
        self.env_written
            .commit(path, ours, read, |merged| {
                let new = path.with_extension("json.new");
                crate::agent_link::write_private(&new, &format!("{merged:#}"))
                    .and_then(|()| std::fs::rename(&new, path))
            })
            .map_err(|err| format!("Not saved: {err}"))
    }

    pub(crate) fn open_env_projects(&mut self) {
        let here = self
            .project_of(&self.active_workspace_dir())
            .map(|p| p.id.clone());
        if let Some(project) = here {
            return self.open_env(&project);
        }
        let items = self
            .projects
            .iter()
            .map(|p| {
                let count = self.project_env.get(&p.id).map_or(0, BTreeMap::len);
                let detail = format!("{count} variable(s)");
                Item::new(&p.name, detail, Action::Env(p.id.clone()))
            })
            .collect();
        let mut palette = Palette::new("Project variables", items).searchable();
        palette.empty = "No projects yet".into();
        self.show(palette);
    }

    pub(crate) fn open_env(&mut self, project: &str) {
        let Some(p) = self.projects.iter().find(|p| p.id == project) else {
            return;
        };
        let add = Action::EnvForm(project.to_string(), String::new());
        let mut items = vec![Item::new("Add a variable…", "", add)];
        for (name, value) in self.project_env.get(project).into_iter().flatten() {
            // Often a secret, so it is not shown.
            let detail = format!("•••• ({} characters)", value.chars().count());
            let action = Action::EnvMenu(project.to_string(), name.clone());
            items.push(Item::new(name, detail, action));
        }
        let title = format!("Variables of {}", p.name);
        let intro = "Set in every shell, agent and check that starts in this project or its worktrees. Running programs keep what they have.";
        self.show(Palette::new(&title, items).intro(intro));
    }

    pub(crate) fn open_env_menu(&mut self, project: &str, name: &str) {
        let id = || (project.to_string(), name.to_string());
        let (edit, remove) = (id(), id());
        let items = vec![
            Item::new("Change", "shows the value", Action::EnvForm(edit.0, edit.1)),
            Item::new("Remove", "", Action::EnvRemove(remove.0, remove.1)).tone(Tone::Danger),
            Item::new("Back", "", Action::Env(project.to_string())),
        ];
        self.show(Palette::new(name, items));
    }

    pub(crate) fn open_env_form(&mut self, project: String, name: String) {
        let value = self.project_env.get(&project).and_then(|v| v.get(&name));
        let fields = vec![
            Field::new("Name", name.clone(), "For example DATABASE_URL"),
            Field::new(
                "Value",
                value.cloned().unwrap_or_default(),
                "Saved in a file that only you can read, not encrypted",
            ),
        ];
        let kind = FormKind::Env { project, old: name };
        self.show_form(Form::new(kind, "Project variable", "Save", fields));
    }

    pub(crate) fn save_env(&mut self, project: &str, old: &str, form: &Form) -> Result<(), String> {
        let (name, value) = (form.value(0), form.value(1));
        if !valid_name(&name) {
            return Err("Use letters, digits and '_' for the name".into());
        }
        if name.starts_with("KONSOL") {
            return Err("Names that start with KONSOL are used by Konsol itself".into());
        }
        let before = self.project_env.clone();
        let vars = self.project_env.entry(project.to_string()).or_default();
        vars.remove(old);
        vars.insert(name, value);
        if let Err(err) = self.save_project_env() {
            self.project_env = before;
            return Err(err);
        }
        self.open_env(project);
        Ok(())
    }

    pub(crate) fn remove_env(&mut self, project: &str, name: &str) {
        if let Some(vars) = self.project_env.get_mut(project) {
            vars.remove(name);
        }
        self.project_env.retain(|_, vars| !vars.is_empty());
        if let Err(err) = self.save_project_env() {
            self.toast(err, Tone::Danger);
        }
        self.open_env(project);
    }

    pub(crate) fn shell_in(&mut self, path: &str) {
        let dir = expand_tilde(path);
        let opened = self
            .launch_for_agent("shell", None, dir, None)
            .and_then(|launch| self.create_tab(launch, true, None));
        match opened {
            Ok(_) => self.focus = konsol_core::Focus::Center,
            Err(err) => self.toast(err.to_string(), Tone::Danger),
        }
    }
}

fn worktree_items(found: Vec<WorktreeInfo>) -> Vec<Item> {
    let gone: Vec<WorktreeInfo> = found.iter().filter(|i| i.disposable()).cloned().collect();
    let mut items = Vec::new();
    if gone.len() > 1 {
        let title = format!("Remove all {} finished worktrees", gone.len());
        let action = Action::WorktreeRemove {
            list: gone,
            force: false,
        };
        items.push(Item::new(title, "nothing is lost", action).tone(Tone::Success));
    }
    items.extend(found.into_iter().map(|info| {
        let (state, tone) = info.state();
        let days = info
            .modified
            .and_then(|at| at.elapsed().ok())
            .map(|age| age.as_secs() / 86_400);
        let age = match days {
            None => String::new(),
            Some(0) => " · today".to_string(),
            Some(n) => format!(" · {n} day(s) old"),
        };
        let title = info.record.name.clone();
        Item::new(
            title,
            format!("{state}{age}"),
            Action::WorktreeMenu(Box::new(info)),
        )
        .tone(tone)
    }));
    items
}
