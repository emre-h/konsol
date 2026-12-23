//! The features behind the lists and forms: search, turn undo, restored tabs,
//! profiles, GitHub and schedules.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use konsol_core::{
    AppCommand, Focus, RuntimeKind, TaskSpec, TaskStatus, Tone, display_path, expand_tilde,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::agent_link::AgentKind;
use crate::app::{App, AppSignal, Overlay};
use crate::checkpoints;
use crate::config::AgentConfig;
use crate::conversations::{self, Source};
use crate::github::{self, Issue, Pull};
use crate::manage::{Waiting, WorktreeInfo};
use crate::palette::{Field, Form, Item, Palette};
use crate::run_shells::RunShell;
use crate::schedules::{self, Due, Schedule, When};

/// Claude Code waits at most 5 seconds for a hook's answer.
const HELD_TURN_WAIT: Duration = Duration::from_secs(4);
/// A snapshot taken later than this may already contain the agent's edits.
const FREE_TURN_WAIT: Duration = Duration::from_secs(3);
/// After a failed snapshot the folder is left alone for a while.
const CHECKPOINT_PAUSE: Duration = Duration::from_secs(300);
const SCHEDULE_CHECK: Duration = Duration::from_secs(5);
const USAGE_CHECK: Duration = Duration::from_secs(300);
const MAX_RESTORED: usize = 30;

/// What choosing a list entry does.
#[derive(Debug, Clone)]
pub enum Action {
    Nothing,
    Key(char),
    SelectTab(String),
    OpenProject(String),
    OpenOrchestration(String),
    Resume(Box<Conversation>),
    Turns,
    UndoPreview {
        dir: PathBuf,
        target: String,
    },
    Undo {
        dir: PathBuf,
        target: String,
    },
    SetupForm(String),
    GitHub,
    Pulls,
    Issues,
    PullMenu(Box<Pull>),
    FixChecks(Box<Pull>),
    PullForm,
    OpenUrl(String),
    IssueForm(Box<Issue>),
    Schedules,
    ScheduleForm,
    ScheduleMenu(String),
    ScheduleRun(String),
    ScheduleToggle(String),
    ScheduleDelete(String),
    Profiles,
    ProfileForm,
    ProfileMenu(String),
    ProfileStart(String),
    FallbackMenu(String),
    SetFallback(String, Option<String>),
    ProfileRemove(String),
    CopyText(String),
    PasteCopied(String),
    ClearCopied,
    ClipboardHistory,
    Updates,
    Settings,
    AskThemeReset,
    ColorDepths,
    Editor(crate::editor::EditorAction),
    Button(
        crate::run_shells::ButtonAction,
        konsol_core::ToolbarScope,
        String,
    ),
    ColorDepth(&'static str),
    ResetTheme,
    Prompts,
    PromptMenu(Box<Waiting>),
    PromptNow(Box<Waiting>),
    PromptDrop(Box<Waiting>),
    Worktrees,
    WorktreeMenu(Box<WorktreeInfo>),
    WorktreeRemove {
        list: Vec<WorktreeInfo>,
        force: bool,
    },
    ShellIn(String),
    EnvProjects,
    Env(String),
    EnvMenu(String, String),
    EnvForm(String, String),
    EnvRemove(String, String),
}

#[derive(Debug, Clone)]
pub struct Conversation {
    pub agent: String,
    pub session: String,
    pub cwd: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub enum FormKind {
    Setup { project: String },
    Issue { dir: PathBuf, issue: Box<Issue> },
    Pull { dir: PathBuf, branch: String },
    Schedule { dir: PathBuf },
    Profile,
    Env { project: String, old: String },
    GoTo,
    NewPath { dir: PathBuf, folder: bool },
    RenameFile { path: PathBuf },
}

/// Work to do on the event loop once a background job is finished.
type Then = Box<dyn FnOnce(&mut App) + Send>;

#[derive(Clone)]
pub struct Callback(Arc<Mutex<Option<Then>>>);

impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Callback")
    }
}

impl Callback {
    pub(crate) fn run(self, app: &mut App) {
        let then = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(then) = then {
            then(app);
        }
    }
}

/// An open tab, saved so that it can be opened again at the next start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedTab {
    pub title: String,
    #[serde(default)]
    pub custom_title: bool,
    /// `None` for a command, which is only taken over while it runs.
    #[serde(default)]
    pub agent: Option<String>,
    pub cwd: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub remote: bool,
    /// Project whose "Shells" list has the tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The shell of a run button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<crate::run_shells::RunShell>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default)]
    pub acp: bool,
    /// The task was not finished.
    #[serde(default)]
    pub open_task: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_status: Option<TaskStatus>,
    /// Name of the terminal if it survives Konsol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
    /// The agent reports its turns.
    #[serde(default)]
    pub hooked: bool,
}

fn yes(text: &str) -> bool {
    matches!(
        text.to_lowercase().as_str(),
        "y" | "yes" | "true" | "1" | "e" | "evet"
    )
}

impl App {
    /// Run `work` without blocking the screen, then `then` with its result.
    pub(crate) fn in_background<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
        then: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        let tx = self.signal_tx.clone();
        tokio::spawn(async move {
            let result = work.await;
            let then: Then = Box::new(move |app| then(app, result));
            let _ = tx.send(AppSignal::Then(Callback(Arc::new(Mutex::new(Some(then))))));
        });
    }

    /// Open a web address; where no browser can be opened, copy it.
    pub(crate) fn open_url(&mut self, url: String) {
        let remote = std::env::var_os("SSH_CONNECTION").is_some();
        let here =
            std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
        if remote && !here {
            self.copy_text_to_clipboard(&url);
            return;
        }
        self.toast(format!("Opening {url}"), Tone::Info);
        let opened = url.clone();
        self.in_background(
            async move { github::open_in_browser(&opened).await },
            move |app, result| {
                if let Err(err) = result {
                    app.copy_text_to_clipboard(&url);
                    app.toast(format!("Link copied, no browser: {err}"), Tone::Warning);
                }
            },
        );
    }

    pub(crate) fn show(&mut self, palette: Palette) {
        self.overlay = Some(Overlay::Palette(Box::new(palette)));
    }

    pub(crate) fn show_form(&mut self, form: Form) {
        self.overlay = Some(Overlay::Form(Box::new(form)));
    }

    /// Show a list now and fill it when `work` is done, if it is still open.
    fn show_loading(
        &mut self,
        palette: Palette,
        work: impl Future<Output = Result<Vec<Item>, String>> + Send + 'static,
    ) {
        self.show_loading_with(palette, work, |_, items| items);
    }

    /// Like `show_loading`; `make` turns the result into entries.
    pub(crate) fn show_loading_with<T: Send + 'static>(
        &mut self,
        mut palette: Palette,
        work: impl Future<Output = Result<T, String>> + Send + 'static,
        make: impl FnOnce(&Self, T) -> Vec<Item> + Send + 'static,
    ) {
        self.list_request += 1;
        let request = self.list_request;
        palette.request = request;
        palette.loading = true;
        self.show(palette);
        self.in_background(work, move |app, result| {
            let result = result.map(|found| make(app, found));
            let Some(Overlay::Palette(p)) = app.overlay.as_mut() else {
                return;
            };
            if p.request != request {
                return;
            }
            p.loading = false;
            match result {
                Ok(items) => p.items.extend(items),
                Err(err) if p.items.is_empty() => p.empty = err,
                Err(err) => app.toast(err, Tone::Warning),
            }
        });
    }

    fn report(&mut self, result: Result<String, String>) {
        match result {
            Ok(text) => self.toast(text, Tone::Success),
            Err(err) => self.toast(err, Tone::Danger),
        }
    }

    pub(crate) fn run_action(&mut self, action: Action) {
        match action {
            Action::Nothing => {}
            Action::Key(c) => self.run_prefix_command(c),
            Action::SelectTab(id) => {
                if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
                    self.select_tab(i);
                    self.focus = Focus::Center;
                }
            }
            Action::OpenProject(id) => self.select_project(&id),
            Action::OpenOrchestration(id) => self.activate_ui_action(&format!("@orch:{id}")),
            Action::Resume(c) => self.resume_conversation(&c),
            Action::Turns => self.open_turns(),
            Action::UndoPreview { dir, target } => self.preview_undo(dir, target),
            Action::Undo { dir, target } => self.undo_turn(dir, target),
            Action::SetupForm(project) => self.open_setup_form(&project),
            Action::GitHub => self.open_github(),
            Action::Pulls => self.open_pulls(),
            Action::Issues => self.open_issues(),
            Action::PullMenu(pull) => self.open_pull_menu(*pull),
            Action::FixChecks(pull) => self.fix_checks(*pull),
            Action::PullForm => self.open_pull_form(),
            Action::OpenUrl(url) => self.open_url(url),
            Action::IssueForm(issue) => self.open_issue_form(*issue),
            Action::Schedules => self.open_schedules(),
            Action::ScheduleForm => self.open_schedule_form(),
            Action::ScheduleMenu(id) => self.open_schedule_menu(&id),
            Action::ScheduleRun(id) => self.run_schedule_now(&id),
            Action::ScheduleToggle(id) => {
                self.change_schedules(|list| {
                    if let Some(s) = list.iter_mut().find(|s| s.id == id) {
                        s.enabled = !s.enabled;
                        if s.enabled {
                            s.plan(chrono::Local::now());
                        }
                    }
                });
                self.open_schedules();
            }
            Action::ScheduleDelete(id) => {
                self.change_schedules(|list| list.retain(|s| s.id != id));
                self.open_schedules();
            }
            Action::Profiles => self.open_profiles(),
            Action::CopyText(text) => self.copy_text_to_clipboard(&text),
            Action::PasteCopied(text) => self.paste_copied(&text),
            Action::ClearCopied => self.clear_copied(),
            Action::ClipboardHistory => self.open_copied(),
            Action::Updates => self.open_updates(),
            Action::Settings => self.open_settings(),
            Action::ColorDepths => self.open_color_depths(),
            Action::Editor(action) => self.run_editor(action),
            Action::Button(action, scope, id) => self.run_button_action(action, scope, &id),
            Action::ColorDepth(value) => self.set_color_depth(value),
            Action::AskThemeReset => self.confirm_theme_reset(),
            Action::ResetTheme => self.reset_theme(),
            Action::Prompts => self.open_waiting_prompts(),
            Action::PromptMenu(w) => self.open_prompt_menu(*w),
            Action::PromptNow(w) => self.send_prompt_now(&w),
            Action::PromptDrop(w) => self.drop_prompt(&w),
            Action::Worktrees => self.open_worktrees(),
            Action::WorktreeMenu(info) => self.open_worktree_menu(*info),
            Action::WorktreeRemove { list, force } => self.remove_worktrees(list, force),
            Action::ShellIn(path) => self.shell_in(&path),
            Action::EnvProjects => self.open_env_projects(),
            Action::Env(project) => self.open_env(&project),
            Action::EnvMenu(project, name) => self.open_env_menu(&project, &name),
            Action::EnvForm(project, name) => self.open_env_form(project, name),
            Action::EnvRemove(project, name) => self.remove_env(&project, &name),
            Action::ProfileForm => self.open_profile_form(),
            Action::ProfileMenu(name) => self.open_profile_menu(&name),
            Action::ProfileStart(name) => self.spawn_agent_tab(&name),
            Action::FallbackMenu(name) => self.open_fallback_menu(&name),
            Action::SetFallback(name, to) => {
                if let Some(agent) = self.cfg.agents.get_mut(&name) {
                    agent.fallback = to;
                    self.persist_config();
                }
                self.open_profiles();
            }
            Action::ProfileRemove(name) => {
                self.cfg.agents.remove(&name);
                for agent in self.cfg.agents.values_mut() {
                    if agent.fallback.as_deref() == Some(name.as_str()) {
                        agent.fallback = None;
                    }
                }
                self.persist_config();
                self.open_profiles();
            }
        }
    }

    pub(crate) fn apply_form(&mut self, form: &Form) -> Result<(), String> {
        match form.kind.clone() {
            FormKind::GoTo => return self.go_to_line(&form.value(0)),
            FormKind::NewPath { dir, folder } => {
                return self.create_path(&dir, &form.value(0), folder);
            }
            FormKind::RenameFile { path } => return self.rename_path(&path, &form.value(0)),
            FormKind::Setup { project } => {
                let command = form.value(0);
                let Some(p) = self.projects.iter_mut().find(|p| p.id == project) else {
                    return Err("The project no longer exists".into());
                };
                p.setup_command = (!command.is_empty()).then_some(command);
                let p = p.clone();
                if let Some(store) = &self.store {
                    store
                        .save_project(&p)
                        .map_err(|err| format!("Not saved: {err:#}"))?;
                }
                self.toast("Saved the worktree setup command", Tone::Success);
            }
            FormKind::Issue { dir, issue } => {
                let agent = self.known_agent(&form.value(0))?;
                let mut prompt = github::issue_prompt(&issue);
                let extra = form.value(1);
                if !extra.is_empty() {
                    prompt = format!("{extra}\n\n{prompt}");
                }
                let title: String = format!("#{} {}", issue.number, issue.title)
                    .chars()
                    .take(80)
                    .collect();
                self.start_task(title, agent, prompt, &dir, true, true);
            }
            FormKind::Pull { dir, branch } => {
                let (title, body, base) = (form.value(0), form.value(1), form.value(2));
                if title.is_empty() {
                    return Err("The pull request needs a title".into());
                }
                let draft = yes(&form.value(3));
                self.toast(format!("Pushing {branch}…"), Tone::Info);
                self.in_background(
                    async move { github::open_pull(&dir, &branch, &title, &body, &base, draft).await },
                    |app, result| app.report(result.map(|url| format!("Opened {url}"))),
                );
            }
            FormKind::Schedule { dir } => {
                let title = form.value(0);
                let when = form.value(2);
                let prompt = form.value(3);
                if title.is_empty() || prompt.is_empty() {
                    return Err("Title and task are needed".into());
                }
                let now = chrono::Local::now();
                if When::parse(&when)?.next_after(now).is_none() {
                    return Err("This time is in the past or never comes".into());
                }
                let mut schedule = Schedule {
                    id: crate::store::random_token()[..12].to_string(),
                    title: title.chars().take(80).collect(),
                    agent: self.known_agent(&form.value(1))?,
                    prompt,
                    cwd: dir.to_string_lossy().into_owned(),
                    when,
                    worktree: yes(&form.value(4)),
                    enabled: true,
                    next_run: None,
                    history: Vec::new(),
                };
                schedule.plan(now);
                self.change_schedules(|list| list.push(schedule));
                self.open_schedules();
            }
            FormKind::Profile => self.save_profile(form)?,
            FormKind::Env { project, old } => self.save_env(&project, &old, form)?,
        }
        Ok(())
    }

    fn known_agent(&self, name: &str) -> Result<String, String> {
        let agents = self.orchestration_agents();
        if agents.iter().any(|a| a == name) {
            Ok(name.to_string())
        } else {
            Err(format!(
                "Unknown agent. Choose one of: {}",
                agents.join(", ")
            ))
        }
    }

    fn agent_hint(&self) -> String {
        self.orchestration_agents().join(", ")
    }

    fn start_task(
        &mut self,
        title: String,
        agent: String,
        prompt: String,
        dir: &Path,
        worktree: bool,
        activate: bool,
    ) {
        self.pending_commands.push(AppCommand::TaskCreate {
            spec: TaskSpec {
                title,
                prompt: Some(prompt),
                agent: Some(agent),
                cwd: Some(dir.to_string_lossy().into_owned()),
                worktree,
                activate: Some(activate),
                ..Default::default()
            },
            activate,
        });
    }

    // ---- Search -------------------------------------------------------

    pub(crate) fn open_search(&mut self) {
        let mut items = Vec::new();
        for tab in &self.tabs {
            let mark = self.attention.get(&tab.id);
            let action = Action::SelectTab(tab.id.clone());
            let mut item = Item::new(
                &tab.title,
                format!("tab · {}", tab.workspace_display),
                action,
            );
            item.tone = mark.map(|a| a.kind.tone());
            items.push(item);
        }
        for p in &self.projects {
            let detail = format!("project · {}", display_path(Path::new(&p.path)));
            items.push(Item::new(
                &p.name,
                detail,
                Action::OpenProject(p.id.clone()),
            ));
        }
        for o in &self.orchestrations {
            let detail = format!("orchestration · {}", display_path(Path::new(&o.cwd)));
            let action = Action::OpenOrchestration(o.id.clone());
            items.push(Item::new(&o.name, detail, action));
        }
        for t in self.tasks.iter().rev().filter(|t| t.tab_id.is_none()) {
            if let (Some(agent), Some(session)) = (&t.agent, &t.acp_session_id)
                && Path::new(&t.cwd).is_dir()
            {
                let conversation = Conversation {
                    agent: agent.clone(),
                    session: session.clone(),
                    cwd: t.cwd.clone(),
                    title: t.title.clone(),
                };
                let detail = format!("task · {agent} · {}", t.status.label());
                items.push(Item::new(
                    &t.title,
                    detail,
                    Action::Resume(Box::new(conversation)),
                ));
            }
        }
        items.extend([
            Item::new("Go to the next waiting agent", "Ctrl+B w", Action::Key('w')),
            Item::new("Search the text of this tab", "Ctrl+B /", Action::Key('/')),
            Item::new("Links in this tab", "Ctrl+B k", Action::Key('k')),
            Item::new("Clipboard history", "Ctrl+B Y", Action::ClipboardHistory),
            Item::new("Updates", "new releases of Konsol", Action::Updates),
            Item::new("Editor", "Ctrl+B v", Action::Key('v')),
            Item::new(
                "Open a file in the editor",
                "Ctrl+B v, Ctrl+P",
                Action::Editor(crate::editor::EditorAction::QuickOpen),
            ),
            Item::new("Waiting prompts", "Ctrl+B i", Action::Prompts),
            Item::new("Clean up worktrees", "Ctrl+B W", Action::Worktrees),
            Item::new("Project variables", "environment", Action::EnvProjects),
            Item::new("Undo a turn", "Ctrl+B u", Action::Turns),
            Item::new(
                "GitHub pull requests and issues",
                "Ctrl+B g",
                Action::GitHub,
            ),
            Item::new("Scheduled tasks", "Ctrl+B s", Action::Schedules),
            Item::new("Agent profiles and fallback", "Ctrl+B e", Action::Profiles),
            Item::new("New shell tab", "Ctrl+B c", Action::Key('c')),
            Item::new("New agent tab", "Ctrl+B a", Action::Key('a')),
            Item::new("New task", "Ctrl+B t", Action::Key('t')),
            Item::new("Settings", "Ctrl+B ,", Action::Key(',')),
            Item::new("Terminal colors", "256 or all", Action::ColorDepths),
            Item::new("Reset theme", "colors", Action::AskThemeReset),
            Item::new("Keyboard help", "Ctrl+B ?", Action::Key('?')),
        ]);
        for p in &self.projects {
            let title = format!("Worktree setup command: {}", p.name);
            let detail = p.setup_command.as_deref().unwrap_or("not set");
            items.push(Item::new(title, detail, Action::SetupForm(p.id.clone())));
        }
        let sources = self.conversation_sources();
        let known: Vec<String> = self
            .tabs
            .iter()
            .filter_map(|t| t.terminal.acp_session_id.clone())
            .chain(self.tasks.iter().filter_map(|t| t.acp_session_id.clone()))
            .collect();
        self.show_loading(Palette::new("Search", items).searchable(), async move {
            let found = tokio::task::spawn_blocking(move || conversations::collect(&sources))
                .await
                .unwrap_or_default();
            Ok(found
                .into_iter()
                .filter(|c| !known.contains(&c.session))
                .map(|c| {
                    let at = chrono::DateTime::<chrono::Local>::from(c.at);
                    let detail = format!(
                        "{} · {} · {}",
                        c.agent,
                        at.format("%d %b"),
                        display_path(Path::new(&c.cwd))
                    );
                    let action = Action::Resume(Box::new(Conversation {
                        agent: c.agent,
                        session: c.session,
                        cwd: c.cwd,
                        title: c.title.clone(),
                    }));
                    Item::new(c.title, detail, action)
                })
                .collect())
        });
    }

    fn conversation_sources(&self) -> Vec<Source> {
        if cfg!(test) {
            return Vec::new();
        }
        let mut sources = Vec::new();
        for (name, agent) in &self.cfg.agents {
            let (var, default) = match AgentKind::from_name(Some(self.agent_family(name))) {
                Some(AgentKind::Claude) => ("CLAUDE_CONFIG_DIR", ".claude"),
                Some(AgentKind::Codex) => ("CODEX_HOME", ".codex"),
                _ => continue,
            };
            let own = agent.env.get(var).map(|dir| expand_tilde(dir));
            let home = own
                .or_else(|| std::env::var_os(var).map(PathBuf::from))
                .or_else(|| dirs::home_dir().map(|h| h.join(default)));
            if let Some(home) = home
                && !sources.iter().any(|s: &Source| s.home == home)
            {
                sources.push(Source {
                    agent: name.clone(),
                    codex: default == ".codex",
                    home,
                });
            }
        }
        sources
    }

    fn resume_conversation(&mut self, c: &Conversation) {
        let open = |t: &crate::app::Tab| t.terminal.acp_session_id.as_deref() == Some(&c.session);
        if let Some(i) = self.tabs.iter().position(open) {
            self.select_tab(i);
            return;
        }
        let title: String = c.title.chars().take(40).collect();
        let cwd = PathBuf::from(&c.cwd);
        let opened = self
            .launch_for_agent(&c.agent, Some(title), cwd, Some(RuntimeKind::Pty))
            .and_then(|mut launch| {
                launch.resume_session_id = Some(c.session.clone());
                self.create_tab(launch, true, None)
            });
        match opened {
            Ok(_) => self.focus = Focus::Center,
            Err(err) => self.toast(err.to_string(), Tone::Danger),
        }
    }

    // ---- Turn checkpoints ---------------------------------------------

    /// Record the files before the agent in `tab_idx` starts to work. When a
    /// hook reported the start, its answer is held back until this is done.
    pub(crate) fn checkpoint_before_turn(&mut self, tab_idx: usize, prompt: &str) {
        let Some(dir) = self.checkpoint_dir(tab_idx) else {
            return;
        };
        let label = checkpoints::before_label(if prompt.trim().is_empty() {
            &self.tabs[tab_idx].title
        } else {
            prompt
        });
        let held = self.deferred_reply.take();
        let wait = if held.is_some() {
            HELD_TURN_WAIT
        } else {
            FREE_TURN_WAIT
        };
        self.checkpoint(dir, label, wait, held);
    }

    pub(crate) fn checkpoint_after_turn(&mut self, tab_idx: usize) {
        if let Some(dir) = self.checkpoint_dir(tab_idx) {
            let label = checkpoints::after_label(&self.tabs[tab_idx].title);
            self.checkpoint(dir, label, Duration::from_secs(30), None);
        }
    }

    fn checkpoint_dir(&self, tab_idx: usize) -> Option<PathBuf> {
        let tab = self.tabs.get(tab_idx)?;
        let wanted = self.cfg.features.checkpoints
            && !tab.remote
            && self.is_non_shell_agent(tab.terminal.agent.as_deref())
            && self
                .checkpoint_pause
                .get(&tab.workspace)
                .is_none_or(|t| t.elapsed() > CHECKPOINT_PAUSE);
        wanted.then(|| tab.workspace.clone())
    }

    fn checkpoint(
        &self,
        dir: PathBuf,
        label: String,
        wait: Duration,
        held: Option<tokio::sync::oneshot::Sender<konsol_core::CommandResult>>,
    ) {
        let work_dir = dir.clone();
        self.in_background(
            async move {
                let taken = tokio::time::timeout(wait, checkpoints::take(&work_dir, &label)).await;
                if let Some(reply) = held {
                    let _ = reply.send(Ok(json!({ "ok": true })));
                }
                match taken {
                    Ok(Ok(_)) => None,
                    Ok(Err(err)) => Some(format!("{err:#}")),
                    Err(_) => Some("took too long".to_string()),
                }
            },
            move |app, failed| {
                if let Some(err) = failed {
                    // Normal outside of a repository, so only logged.
                    tracing::info!("no checkpoint in {}: {err}", dir.display());
                    app.checkpoint_pause.insert(dir, Instant::now());
                }
            },
        );
    }

    fn open_turns(&mut self) {
        let dir = self.active_workspace_dir();
        let mut palette = Palette::new("Undo a turn", Vec::new()).searchable().intro(
            "Choose the state to go back to. Only files change; commits and the staging area stay as they are.",
        );
        palette.empty = "No checkpoints for this folder yet".into();
        self.show_loading(palette, async move {
            let (root, list) = checkpoints::list(&dir)
                .await
                .map_err(|_| "This folder is not in a Git repository".to_string())?;
            Ok(list
                .into_iter()
                .map(|c| {
                    let at = chrono::DateTime::from_timestamp(c.at, 0)
                        .unwrap_or_default()
                        .with_timezone(&chrono::Local);
                    let action = Action::UndoPreview {
                        dir: root.clone(),
                        target: c.refname,
                    };
                    Item::new(c.label, at.format("%d %b %H:%M:%S").to_string(), action)
                })
                .collect())
        });
    }

    fn preview_undo(&mut self, dir: PathBuf, target: String) {
        let mut palette = Palette::new("Undo a turn", Vec::new());
        palette.empty = "The files are already in this state".into();
        self.show_loading(palette, async move {
            let changes = checkpoints::preview(&dir, &target)
                .await
                .map_err(|err| format!("{err:#}"))?;
            if changes.is_empty() {
                return Ok(Vec::new());
            }
            let title = format!("Go back: change {} file(s)", changes.len());
            let mut items = vec![
                Item::new(title, "can be undone again", Action::Undo { dir, target })
                    .tone(Tone::Warning),
                Item::new("Cancel", "", Action::Nothing),
            ];
            items.extend(changes.into_iter().take(500).map(|c| {
                let (what, tone) = match c.kind {
                    'A' => ("bring back", Tone::Success),
                    'D' => ("remove", Tone::Danger),
                    _ => ("restore", Tone::Info),
                };
                Item::new(c.path, what, Action::Nothing).tone(tone)
            }));
            Ok(items)
        });
    }

    /// Title of a tab whose agent works on files in `root`.
    fn working_in(&self, root: &Path) -> Option<String> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        self.tabs
            .iter()
            .find(|tab| {
                let task_works = self.tasks.iter().any(|t| {
                    t.tab_id.as_ref() == Some(&tab.id)
                        && matches!(t.status, TaskStatus::Working | TaskStatus::Starting)
                });
                let dir = tab.workspace.canonicalize();
                let dir = dir.as_deref().unwrap_or(&tab.workspace);
                tab.terminal.is_alive()
                    && dir.starts_with(&root)
                    && (task_works
                        || self.busy_tabs.contains(&tab.id)
                        || (tab.terminal.is_acp() && tab.terminal.is_busy()))
            })
            .map(|t| t.title.clone())
    }

    fn undo_turn(&mut self, dir: PathBuf, target: String) {
        if let Some(title) = self.working_in(&dir) {
            self.toast(
                format!("'{title}' works in this folder. Stop it first"),
                Tone::Warning,
            );
            return;
        }
        let in_use: Vec<PathBuf> = self.tabs.iter().map(|t| t.workspace.clone()).collect();
        self.in_background(
            async move { checkpoints::restore(&dir, &target, &in_use).await },
            |app, result| match result {
                Ok(done) => {
                    let mut text = format!("Went back: {} file(s) changed", done.changed);
                    let tone = if done.kept.is_empty() {
                        Tone::Success
                    } else {
                        text.push_str(&format!(", {} left alone", done.kept.len()));
                        Tone::Warning
                    };
                    let names = done.kept.join(", ");
                    app.toast(text.clone(), tone);
                    if !names.is_empty() {
                        text = format!("{text} (not recorded): {names}");
                    }
                    app.log_activity("undo", text, tone, None, None);
                }
                Err(err) => app.toast(format!("Undo failed: {err:#}"), Tone::Danger),
            },
        );
    }

    // ---- Worktree setup ------------------------------------------------

    fn open_setup_form(&mut self, project: &str) {
        let Some(p) = self.projects.iter().find(|p| p.id == project) else {
            return;
        };
        let proposal = crate::worktree_setup::propose_setup(Path::new(&p.path));
        let hint = match (&p.setup_command, &proposal) {
            (None, Some(_)) => "Proposed from the lock file. Save it to approve it.",
            _ => "Empty: no setup.",
        };
        let value = p.setup_command.clone().or(proposal).unwrap_or_default();
        let kind = FormKind::Setup {
            project: p.id.clone(),
        };
        let intro = format!(
            "Runs in each new worktree of {} before its agent starts, also for worktrees that agents ask for. Agents cannot change it.",
            p.name
        );
        let fields = vec![Field::new("Command", value, hint)];
        self.show_form(Form::new(kind, "Worktree setup", "Save", fields).intro(intro));
    }

    // ---- GitHub --------------------------------------------------------

    fn open_github(&mut self) {
        let items = vec![
            Item::new(
                "Pull requests",
                "state, checks, fix failures",
                Action::Pulls,
            ),
            Item::new("Issues", "start a task from an issue", Action::Issues),
            Item::new(
                "Open a pull request…",
                "for the current branch",
                Action::PullForm,
            ),
        ];
        let dir = display_path(&self.active_workspace_dir());
        self.show(Palette::new("GitHub", items).intro(dir));
    }

    fn open_pulls(&mut self) {
        let dir = self.active_workspace_dir();
        let mut palette = Palette::new("Open pull requests", Vec::new()).searchable();
        palette.empty = "No open pull requests".into();
        self.show_loading(palette, async move {
            let list = github::pulls(&dir).await?;
            Ok(list
                .into_iter()
                .map(|p| {
                    let title = format!("#{} {}", p.number, p.title);
                    let detail = format!("{} · {}", p.state, p.checks.label());
                    let tone = p.checks.tone();
                    Item::new(title, detail, Action::PullMenu(Box::new(p))).tone(tone)
                })
                .collect())
        });
    }

    fn open_pull_menu(&mut self, pull: Pull) {
        let mut items = Vec::new();
        if pull.checks == github::Checks::Failed {
            let action = Action::FixChecks(Box::new(pull.clone()));
            items.push(Item::new(
                "Send the failed checks to the agent",
                "it fixes, you push",
                action,
            ));
        }
        items.push(Item::new(
            "Open in the browser",
            "",
            Action::OpenUrl(pull.url.clone()),
        ));
        let intro = format!(
            "{}\nBranch {} · {} · {}",
            pull.title,
            pull.branch,
            pull.state,
            pull.checks.label()
        );
        self.show(Palette::new(&format!("Pull request #{}", pull.number), items).intro(intro));
    }

    fn fix_checks(&mut self, pull: Pull) {
        let dir = self.active_workspace_dir();
        self.toast("Reading the failed checks…", Tone::Info);
        let branch = pull.branch.clone();
        self.in_background(
            async move {
                let prompt = github::failure_prompt(&dir, &pull).await?;
                let here = github::current_branch(&dir).await.ok();
                Ok((prompt, here, dir, pull.number))
            },
            move |app, result: Result<_, String>| {
                let (prompt, here, dir, number) = match result {
                    Ok(found) => found,
                    Err(err) => return app.toast(err, Tone::Danger),
                };
                let agent = app.tasks.iter().find(|t| {
                    t.worktree.as_ref().is_some_and(|w| w.branch == branch)
                        && t.status != TaskStatus::Cancelled
                        && t.tab_id.is_some()
                });
                if let Some(task) = agent {
                    let text = format!("Sent the failed checks to '{}'", task.title);
                    app.pending_commands.push(AppCommand::TaskSend {
                        task: task.id.clone(),
                        text: prompt,
                        submit: true,
                        mode: konsol_core::SendMode::Queue,
                    });
                    app.toast(text, Tone::Success);
                } else if here.as_deref() == Some(branch.as_str()) {
                    let agent = app.cfg.default_agent.clone();
                    let title = format!("Fix checks of #{number}");
                    app.start_task(title, agent, prompt, &dir, false, true);
                } else {
                    app.toast(
                        format!("No agent works on {branch}. Check it out here first"),
                        Tone::Warning,
                    );
                }
            },
        );
    }

    fn open_pull_form(&mut self) {
        let dir = self.active_workspace_dir();
        let branch_dir = dir.clone();
        self.in_background(
            async move { github::current_branch(&branch_dir).await },
            move |app, branch| {
                let branch = match branch {
                    Ok(branch) => branch,
                    Err(err) => return app.toast(err, Tone::Danger),
                };
                let intro = format!(
                    "Pushes branch {branch} to origin and opens a pull request on GitHub. Uncommitted changes are not included."
                );
                let fields = vec![
                    Field::new("Title", "", ""),
                    Field::new("Description", "", ""),
                    Field::new("Into branch", "", "Empty: the repository's default branch"),
                    Field::new("Draft", "no", "yes or no"),
                ];
                let kind = FormKind::Pull { dir, branch };
                let form = Form::new(kind, "Open a pull request", "Push and open", fields);
                app.show_form(form.intro(intro));
            },
        );
    }

    fn open_issues(&mut self) {
        let dir = self.active_workspace_dir();
        let mut palette = Palette::new("Open issues", Vec::new()).searchable();
        palette.empty = "No open issues".into();
        self.show_loading(palette, async move {
            let list = github::issues(&dir).await?;
            Ok(list
                .into_iter()
                .map(|i| {
                    let title = format!("#{} {}", i.number, i.title);
                    let detail = i.author.clone();
                    Item::new(title, detail, Action::IssueForm(Box::new(i)))
                })
                .collect())
        });
    }

    fn open_issue_form(&mut self, issue: Issue) {
        let body: String = issue.body.lines().take(8).collect::<Vec<_>>().join("\n");
        let intro = format!(
            "#{} {} (by {})\n{}\n \nStarts a task in a new worktree.",
            issue.number,
            issue.title,
            issue.author,
            body.chars().take(600).collect::<String>()
        );
        let fields = vec![
            Field::new("Agent", self.cfg.default_agent.clone(), self.agent_hint()),
            Field::new("Your note", "", "Optional, added before the issue text"),
        ];
        let kind = FormKind::Issue {
            dir: self.active_workspace_dir(),
            issue: Box::new(issue),
        };
        self.show_form(Form::new(kind, "Task from issue", "Start", fields).intro(intro));
    }

    // ---- Schedules -----------------------------------------------------

    pub(crate) fn load_schedules(&mut self, path: PathBuf) {
        self.schedules = schedules::load(&path);
        self.schedules_path = Some(path);
    }

    fn change_schedules(&mut self, change: impl FnOnce(&mut Vec<Schedule>)) {
        let Some(path) = &self.schedules_path else {
            return change(&mut self.schedules);
        };
        match schedules::update(path, change) {
            Ok(((), list)) => self.schedules = list,
            Err(err) => self.toast(format!("Schedules not saved: {err}"), Tone::Danger),
        }
    }

    pub(crate) fn open_schedules(&mut self) {
        let mut items = vec![Item::new(
            "New scheduled task…",
            "in the current folder",
            Action::ScheduleForm,
        )];
        items.extend(self.schedules.iter().map(|s| {
            let detail = format!("{} · {} · {}", s.agent, s.when, s.next_label());
            let tone = if s.enabled {
                Tone::Success
            } else {
                Tone::Muted
            };
            Item::new(&s.title, detail, Action::ScheduleMenu(s.id.clone())).tone(tone)
        }));
        let intro = if self.cfg.features.schedules {
            "Tasks start only while Konsol is open. A start missed by more than an hour is skipped."
        } else {
            "Schedules are switched off in Settings."
        };
        self.show(Palette::new("Scheduled tasks", items).intro(intro));
    }

    fn open_schedule_form(&mut self) {
        let dir = self.active_workspace_dir();
        let worktree = if self.in_git_repo(&dir) { "yes" } else { "no" };
        let fields = vec![
            Field::new("Title", "", ""),
            Field::new("Agent", self.cfg.default_agent.clone(), self.agent_hint()),
            Field::new(
                "When",
                "weekdays 09:00",
                "every 2h · daily 09:00 · mon,thu 18:30 · once 2026-12-24 09:00 · 5 cron fields",
            ),
            Field::new("Task", "", "What the agent should do"),
            Field::new(
                "New worktree",
                worktree,
                "yes: every run works in its own worktree",
            ),
        ];
        let intro = format!("Folder: {}", display_path(&dir));
        let kind = FormKind::Schedule { dir };
        self.show_form(Form::new(kind, "New scheduled task", "Save", fields).intro(intro));
    }

    fn open_schedule_menu(&mut self, id: &str) {
        let Some(s) = self.schedules.iter().find(|s| s.id == id) else {
            return;
        };
        let id = || s.id.clone();
        let toggle = if s.enabled { "Switch off" } else { "Switch on" };
        let mut items = vec![
            Item::new("Run now", "", Action::ScheduleRun(id())),
            Item::new(toggle, s.next_label(), Action::ScheduleToggle(id())),
            Item::new("Delete", "", Action::ScheduleDelete(id())).tone(Tone::Danger),
        ];
        items.extend(s.history.iter().rev().map(|run| {
            let tab = run.task.as_ref().and_then(|title| {
                let task = self.tasks.iter().find(|t| &t.title == title)?;
                task.tab_id.clone()
            });
            let action = tab.map_or(Action::Nothing, Action::SelectTab);
            Item::new(format!("Run {}", run.at), &run.note, action)
        }));
        let intro = format!(
            "{} · {} · {}\n{}",
            s.agent,
            s.when,
            display_path(Path::new(&s.cwd)),
            s.prompt.chars().take(300).collect::<String>()
        );
        let title = s.title.clone();
        self.show(Palette::new(&title, items).intro(intro));
    }

    fn run_schedule_now(&mut self, id: &str) {
        let Some(s) = self.schedules.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        let (task, note) = self.start_schedule(&s);
        let id = s.id;
        self.change_schedules(|list| {
            if let Some(s) = list.iter_mut().find(|s| s.id == id) {
                s.record(chrono::Local::now(), task, note);
            }
        });
    }

    /// Start one run unless the last one still works.
    fn start_schedule(&mut self, s: &Schedule) -> (Option<String>, &'static str) {
        let last = s.history.iter().rev().find_map(|run| run.task.as_ref());
        let running = self.tasks.iter().any(|t| {
            Some(&t.title) == last
                && matches!(
                    t.status,
                    TaskStatus::Working | TaskStatus::Starting | TaskStatus::Queued
                )
        });
        if running {
            return (None, "skipped: the last run still works");
        }
        if !Path::new(&s.cwd).is_dir() {
            self.toast(format!("'{}': its folder is gone", s.title), Tone::Danger);
            return (None, "failed: the folder is gone");
        }
        let now = chrono::Local::now().format("%d %b %H:%M:%S");
        let title = format!("{} · {now}", s.title);
        self.start_task(
            title.clone(),
            s.agent.clone(),
            s.prompt.clone(),
            Path::new(&s.cwd),
            s.worktree,
            false,
        );
        (Some(title), "started")
    }

    /// Start due tasks. A run is saved as claimed before it starts, so neither
    /// a crash nor a second Konsol starts it twice.
    fn tick_schedules(&mut self) {
        if self.schedules_checked.elapsed() < SCHEDULE_CHECK {
            return;
        }
        self.schedules_checked = Instant::now();
        let now = chrono::Local::now();
        if !self.schedules.iter().any(|s| s.due(now) != Due::No) {
            return;
        }
        let mut due = Vec::new();
        self.change_schedules(|list| {
            for s in list {
                match s.due(now) {
                    Due::No => continue,
                    Due::Run => due.push(s.clone()),
                    Due::Missed => s.record(now, None, "missed: Konsol was closed"),
                }
                s.plan(now);
            }
        });
        for s in due {
            let (task, note) = self.start_schedule(&s);
            self.change_schedules(|list| {
                if let Some(s) = list.iter_mut().find(|x| x.id == s.id) {
                    s.record(now, task, note);
                }
            });
        }
    }

    // ---- Profiles ------------------------------------------------------

    /// The built-in agent that a profile is based on, else the name itself.
    pub(crate) fn agent_family<'a>(&'a self, name: &'a str) -> &'a str {
        self.cfg
            .agents
            .get(name)
            .and_then(|a| a.base.as_deref())
            .unwrap_or(name)
    }

    pub(crate) fn open_profiles(&mut self) {
        let mut items = vec![Item::new(
            "New profile…",
            "a second Claude or Codex account",
            Action::ProfileForm,
        )];
        for name in self.orchestration_agents() {
            let Some(agent) = self.cfg.agents.get(&name) else {
                continue;
            };
            let mut detail = Vec::new();
            if let Some(base) = &agent.base {
                detail.push(format!("profile of {base}"));
            }
            if let Some(until) = self.used_up_until(&name) {
                detail.push(format!("used up until {}", until.format("%a %H:%M")));
            }
            if let Some(to) = &agent.fallback {
                detail.push(format!("then {to}"));
            }
            items.push(Item::new(
                &name,
                detail.join(" · "),
                Action::ProfileMenu(name.clone()),
            ));
        }
        let intro = "A profile is an agent with its own sign-in folder. An agent whose plan is used up can hand new tasks to another one.";
        self.show(Palette::new("Agent profiles", items).intro(intro));
    }

    fn open_profile_menu(&mut self, name: &str) {
        let Some(agent) = self.cfg.agents.get(name) else {
            return;
        };
        let name = || name.to_string();
        let mut items = vec![
            Item::new(
                "Open a tab",
                "sign in there the first time",
                Action::ProfileStart(name()),
            ),
            Item::new(
                "When its plan is used up…",
                agent.fallback.as_deref().unwrap_or("wait"),
                Action::FallbackMenu(name()),
            ),
        ];
        if agent.base.is_some() {
            let action = Action::ProfileRemove(name());
            let item = Item::new("Remove this profile", "its folder and sign-in stay", action);
            items.push(item.tone(Tone::Danger));
        }
        let intro = agent
            .env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        self.show(Palette::new(&name(), items).intro(intro));
    }

    fn open_fallback_menu(&mut self, name: &str) {
        let set = |to: Option<String>| Action::SetFallback(name.to_string(), to);
        let mut items = vec![Item::new("Wait", "start nothing else", set(None))];
        for other in self.orchestration_agents() {
            if other != name {
                items.push(Item::new(other.clone(), "", set(Some(other))));
            }
        }
        let intro = "New tasks start with this agent instead. Running conversations never switch. Works where Konsol can read the plan's limits: Claude and Codex.";
        let title = format!("When {name} is used up");
        self.show(Palette::new(&title, items).intro(intro));
    }

    fn open_profile_form(&mut self) {
        let fields = vec![
            Field::new("Name", "", "For example claude-work"),
            Field::new("Agent", "claude", "claude or codex"),
            Field::new("Folder", "", "Empty: ~/.konsol/profiles/<name>"),
            Field::new(
                "Fallback for",
                "",
                "Optional: agent whose new tasks move here when its plan is used up",
            ),
        ];
        let form = Form::new(FormKind::Profile, "New profile", "Create", fields);
        self.show_form(form.intro("Uses its own folder for settings, history and sign-in."));
    }

    fn save_profile(&mut self, form: &Form) -> Result<(), String> {
        let (name, base) = (form.value(0), form.value(1));
        let valid = (1..=24).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid {
            return Err("Use lowercase letters, digits and '-' for the name".into());
        }
        if self.cfg.agents.contains_key(&name) {
            return Err("This name is taken".into());
        }
        let var = match base.as_str() {
            "claude" => "CLAUDE_CONFIG_DIR",
            "codex" => "CODEX_HOME",
            _ => return Err("Only claude and codex support a second account".into()),
        };
        let Some(from) = self.cfg.agents.get(&base).cloned() else {
            return Err(format!("'{base}' is not configured"));
        };
        let target = form.value(3);
        if !target.is_empty() {
            self.known_agent(&target)?;
        }
        let dir = match form.value(2) {
            dir if dir.is_empty() => crate::config::konsol_home_dir()
                .join("profiles")
                .join(&name),
            dir => expand_tilde(&dir),
        };
        if !dir.is_absolute() {
            return Err("The folder must be an absolute path".into());
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&dir)
            .map_err(|err| format!("Cannot create the folder: {err}"))?;
        let mut env = from.env.clone();
        env.insert(var.to_string(), dir.to_string_lossy().into_owned());
        let profile = AgentConfig {
            description: format!("{base} with its own sign-in"),
            base: Some(base),
            fallback: None,
            env,
            ..from
        };
        self.cfg.agents.insert(name.clone(), profile);
        if let Some(agent) = self.cfg.agents.get_mut(&target) {
            agent.fallback = Some(name.clone());
        }
        self.persist_config();
        self.open_profile_menu(&name);
        Ok(())
    }

    /// Until when the plan of `agent` is used up, from the last reading.
    fn used_up_until(&self, agent: &str) -> Option<chrono::DateTime<chrono::Local>> {
        let now = chrono::Local::now().timestamp();
        let usage = self.usage_snapshot.agents.iter().find(|a| a.id == agent)?;
        usage
            .windows
            .iter()
            // "Weekly · Model" limits one model only.
            .filter(|w| w.used_percent >= 100.0 && !w.label.contains('·'))
            .filter_map(|w| w.reset_at.filter(|at| *at > now))
            .max()
            .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
            .map(|at| at.with_timezone(&chrono::Local))
    }

    /// The agent to start for new work instead of `agent`, told to the user.
    pub(crate) fn with_fallback(&mut self, agent: &str) -> String {
        let mut chosen = agent.to_string();
        let mut passed = Vec::new();
        while let Some(until) = self.used_up_until(&chosen) {
            let next = self
                .cfg
                .agents
                .get(&chosen)
                .and_then(|a| a.fallback.clone());
            let Some(next) = next.filter(|n| *n != chosen && !passed.contains(n)) else {
                break;
            };
            if !self.cfg.agents.contains_key(&next) {
                break;
            }
            let text = format!(
                "{chosen} is used up until {}: starting {next}",
                until.format("%a %H:%M")
            );
            self.toast(text.clone(), Tone::Warning);
            self.log_activity("fallback", text, Tone::Warning, None, None);
            passed.push(std::mem::replace(&mut chosen, next));
        }
        chosen
    }

    // ---- Regular work --------------------------------------------------

    pub(crate) fn tick_extras(&mut self) {
        if self.cfg.features.schedules {
            self.tick_schedules();
        }
        let has_fallback = self.cfg.agents.values().any(|a| a.fallback.is_some());
        if has_fallback
            && self
                .usage_last_refresh
                .is_none_or(|t| t.elapsed() > USAGE_CHECK)
        {
            self.request_usage_refresh(false);
        }
    }

    // ---- Restoring tabs ------------------------------------------------

    pub(crate) fn saved_tabs(&self) -> Vec<SavedTab> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.terminal.is_alive())
            .filter_map(|(i, tab)| {
                let kept = tab.terminal.handle.as_ref().and_then(|h| h.kept_name());
                if kept.is_none() && (tab.remote || tab.terminal.agent.is_none()) {
                    return None;
                }
                let task = tab
                    .terminal
                    .task_id
                    .as_ref()
                    .and_then(|id| self.tasks.iter().find(|t| &t.id == id));
                let session = task.map_or(&tab.terminal.acp_session_id, |t| &t.acp_session_id);
                // Not every shell reports its folder; Linux can tell it at once.
                let live = tab
                    .terminal
                    .handle
                    .as_ref()
                    .filter(|_| cfg!(target_os = "linux") && !tab.cwd_from_osc7)
                    .filter(|_| !self.is_non_shell_agent(tab.terminal.agent.as_deref()))
                    .and_then(|handle| konsol_term::process_cwd(handle.pid()?))
                    .filter(|dir| dir.is_dir());
                let cwd = live.as_ref().unwrap_or(&tab.workspace);
                Some(SavedTab {
                    title: tab.title.clone(),
                    custom_title: tab.custom_title,
                    agent: tab.terminal.agent.clone(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    active: i == self.active,
                    remote: tab.remote,
                    project: tab.project.clone(),
                    run: tab.run.clone(),
                    session: session.clone(),
                    task: tab.terminal.task_id.clone(),
                    acp: tab.terminal.is_acp(),
                    open_task: task.is_some_and(|t| !t.status.is_terminal()),
                    task_status: task.map(|t| t.status),
                    kept: kept.map(str::to_string),
                    hooked: self.hook_tabs.contains(&tab.id),
                })
            })
            .collect()
    }

    /// Open the tabs of the last session again. Agents continue their
    /// conversation and wait; nothing is sent to them. Returns their number.
    pub(crate) fn restore_tabs(&mut self, saved: Vec<SavedTab>) -> usize {
        // Saved as empty until all are open: an entry that crashes Konsol
        // must not do so at every start.
        self.persist_state_now(None, None);
        let mut active = None;
        let mut kept = self.kept_terminals();
        let (mut taken_over, mut opened) = (0, 0);
        for tab in saved {
            if let Some(name) = tab.kept.as_ref().filter(|n| kept.contains(n)) {
                kept.retain(|n| n != name);
                if let Some(index) = self.adopt_terminal(name, Some(&tab)) {
                    taken_over += 1;
                    if tab.active {
                        active = Some(index);
                    }
                    continue;
                }
                // It may still run, so do not continue its conversation twice.
                if self.kept_terminals().contains(name) {
                    self.toast(
                        format!("'{}' could not be taken over", tab.title),
                        Tone::Danger,
                    );
                    continue;
                }
            }
            let Some(agent) = tab.agent.as_deref().filter(|_| !tab.remote) else {
                continue;
            };
            if !self.cfg.features.restore_tabs || opened == MAX_RESTORED {
                continue;
            }
            opened += 1;
            let shell = !self.is_non_shell_agent(Some(agent));
            let cwd = PathBuf::from(&tab.cwd);
            let task = match &tab.task {
                Some(id) => match self.tasks.iter().position(|t| &t.id == id) {
                    Some(i) => Some(i),
                    None => continue,
                },
                None => None,
            };
            // A task without a conversation has nothing to continue.
            if !cwd.is_dir() || (task.is_some() && (shell || tab.session.is_none())) {
                continue;
            }
            let title = (!shell || tab.custom_title).then(|| tab.title.clone());
            let runtime = if tab.acp {
                RuntimeKind::Acp
            } else {
                RuntimeKind::Pty
            };
            let Ok(mut launch) = self.launch_for_agent(agent, title, cwd, Some(runtime)) else {
                continue;
            };
            launch.resume_session_id = tab.session.clone();
            if let Some(i) = task {
                let task = &self.tasks[i];
                launch.model = task.model.clone();
                launch.effort = task.effort;
                launch.role_label = task.role.map(|r| r.as_str().to_string());
                launch.permission_policy = Some(task.permission_policy);
            }
            let (index, tab_id, terminal_id) =
                match self.create_tab(launch, false, tab.task.clone()) {
                    Ok((i, _)) => (i, self.tabs[i].id.clone(), self.tabs[i].terminal.id.clone()),
                    Err(err) => {
                        tracing::warn!("tab '{}' not restored: {err}", tab.title);
                        continue;
                    }
                };
            self.tabs[index].custom_title = tab.custom_title;
            self.tabs[index].project = tab.project.clone();
            self.tabs[index].run = tab.run.clone().map(RunShell::in_new_shell);
            if tab.active {
                active = Some(index);
            }
            if let Some(i) = task {
                let task = &mut self.tasks[i];
                task.tab_id = Some(tab_id.clone());
                task.terminal_id = Some(terminal_id);
                if tab.open_task {
                    task.status = TaskStatus::Waiting;
                    task.note = Some("restored: waiting for you".to_string());
                }
                let (id, status) = (task.id.clone(), task.status);
                let binding = task.orchestration_id.clone();
                // Known state, so it does not notify.
                self.seen_status.insert(id.clone(), status);
                if let Some(binding) = binding {
                    self.link_task_to_orchestration(&binding, &id, Some(&tab_id));
                }
            }
        }
        // Opened too shortly before the crash to be saved.
        for name in kept {
            taken_over += usize::from(self.adopt_terminal(&name, None).is_some());
        }
        if taken_over > 0 {
            let text = format!("Took over {taken_over} terminal(s) that kept running");
            self.toast(text.clone(), Tone::Success);
            self.log_activity("tab", text, Tone::Success, None, None);
        }
        if let Some(i) = active {
            self.active = i;
        }
        self.state_dirty = true;
        self.tabs.len()
    }
}
