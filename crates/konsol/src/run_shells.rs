//! Shells opened from the action bar and from a project's "Shells" list.
//!
//! A run button keeps using its shell while that is open: a run that is still
//! going is stopped and the command starts again at the prompt.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use konsol_core::{ActionSpec, CommandError, Focus, Tone, ToolbarScope, expand_tilde};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::extras::Action;
use crate::palette::{Item, Palette};

/// Runs the command and becomes the shell afterwards. The command is not
/// typed, so it stays out of the shell history. As a job of its own it can be
/// told apart from an idle shell; Ctrl+C ends only the command, and Ctrl+Z is
/// off because nobody could continue the job.
const SCRIPT: &str = "trap '' TSTP; trap : INT; set -m; \
    (trap : INT; /bin/sh \"$KONSOL_RUN\"; :); trap - INT TSTP; exec \"$@\"";

/// What `$KONSOL_RUN` contains: the command, and reports of its state.
fn script(shell: &str, cwd: &Path, command: &str) -> String {
    use crate::shell_link::quote;
    let cwd = quote(&cwd.to_string_lossy());
    let fish = Path::new(shell).file_name().is_some_and(|n| n == "fish");
    let first = if fish {
        format!("-C {} ", quote(crate::shell_link::FISH))
    } else {
        String::new()
    };
    let (shell, command) = (quote(shell), quote(command));
    format!(
        "# Written by Konsol for a button of the action bar.\n\
         trap : INT\n\
         printf '\\033]7337;start\\033\\\\\\033[1m$ %s\\033[0m\\n' {command}\n\
         cd {cwd} && {shell} {first}-c {command}\n\
         code=$?\n\
         printf '\\033]7337;%s\\033\\\\' \"$code\"\n\
         exit \"$code\"\n"
    )
}

/// How long a stopped command may take to end.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// Shells without bracketed paste do not show that they are ready.
const SETTLE: Duration = Duration::from_millis(600);
/// After so long the end of a run is worth a message.
const LONG_RUN: Duration = Duration::from_secs(10);
/// Ticks after a start in which a new foreground process is the command.
const LEARN_TICKS: u8 = 4;

/// Marks the tab as the shell of a run button.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunShell {
    /// Button and the project or folder it ran in.
    key: String,
    /// Process group of the command.
    #[serde(default)]
    group: Option<u32>,
    /// File with the command, see [`script`].
    #[serde(default)]
    script: Option<PathBuf>,
    #[serde(default)]
    state: RunState,
    #[serde(skip)]
    started: Option<Instant>,
    /// It was asked to stop.
    #[serde(skip)]
    stopping: bool,
    #[serde(skip)]
    learn: u8,
    #[serde(skip)]
    next: Option<NextRun>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunState {
    #[default]
    Unknown,
    Running,
    Ended(i32),
}

/// Choices in the menu of a button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonAction {
    Run,
    Stop,
    Kill,
    Show,
    Edit,
}

/// Exit codes of a command that was stopped on purpose.
const STOPPED: [i32; 3] = [130, 137, 143];

#[derive(Debug, Clone)]
struct NextRun {
    command: String,
    cwd: String,
    since: Instant,
    interrupted: bool,
    idle: Option<Instant>,
}

struct ShellSpec<'a> {
    project: Option<String>,
    cwd: &'a str,
    title: Option<String>,
    /// Command and the key of its button.
    run: Option<(&'a str, String)>,
    activate: bool,
}

impl RunShell {
    /// Opened again at a start of Konsol: the script went with the old shell.
    pub(crate) fn in_new_shell(self) -> Self {
        self.clean_up();
        Self {
            key: self.key,
            ..Default::default()
        }
    }

    /// The shell is gone.
    pub(crate) fn clean_up(&self) {
        if let Some(file) = &self.script {
            let _ = std::fs::remove_file(file);
        }
    }
}

impl App {
    fn open_shell_in(&mut self, spec: ShellSpec) -> Result<(), CommandError> {
        let cwd = self.resolve_cwd(Some(spec.cwd))?;
        let named = spec.title.is_some();
        let mut launch = self.launch_for_agent("shell", spec.title, cwd, None)?;
        let mut file = None;
        if let Some((command, _)) = &spec.run {
            let path = self
                .state_dir()
                .join("run")
                .join(format!("{}.sh", &crate::store::random_token()[..12]));
            let text = script(&self.cfg.shell(), &launch.cwd, command);
            crate::agent_link::write_private(&path, &text)
                .map_err(|err| CommandError::new(format!("cannot write the command: {err}")))?;
            let shown = path.to_string_lossy().into_owned();
            launch.env.push(("KONSOL_RUN".to_string(), shown));
            file = Some(path);
            let mut args = ["-c", SCRIPT, "sh"].map(String::from).to_vec();
            args.push(std::mem::replace(&mut launch.program, "/bin/sh".into()));
            args.append(&mut launch.args);
            launch.args = args;
        }
        let (index, _) = self.create_tab(launch, spec.activate, None)?;
        let tab = &mut self.tabs[index];
        tab.project = spec.project;
        tab.custom_title |= named;
        tab.run = spec.run.map(|(_, key)| RunShell {
            key,
            script: file,
            started: Some(Instant::now()),
            learn: LEARN_TICKS,
            ..Default::default()
        });
        if spec.activate {
            self.focus = Focus::Center;
        }
        self.state_dirty = true;
        Ok(())
    }

    /// Private folder for files of the running session.
    pub(crate) fn state_dir(&self) -> PathBuf {
        let state = self
            .store
            .as_ref()
            .and_then(|s| s.snapshot_path().parent().map(Path::to_path_buf));
        state.unwrap_or_else(|| std::env::temp_dir().join(format!("konsol-{}", std::process::id())))
    }

    pub fn open_project_shell(&mut self, project_id: &str) {
        let Some(project) = self.projects.iter().find(|p| p.id == project_id) else {
            return;
        };
        let cwd = project.path.clone();
        if !Path::new(&cwd).is_dir() {
            self.toast(
                format!("Project directory no longer exists: {cwd}"),
                Tone::Danger,
            );
            return;
        }
        let opened = self.open_shell_in(ShellSpec {
            project: Some(project_id.to_string()),
            cwd: &cwd,
            title: None,
            run: None,
            activate: true,
        });
        if let Err(err) = opened {
            self.toast(err.to_string(), Tone::Danger);
        }
    }

    /// Commands and shells of the action bar open in the list of the project
    /// they run in. False for every other action.
    pub(crate) fn run_in_shell(
        &mut self,
        scope: ToolbarScope,
        button: &str,
        action: &ActionSpec,
    ) -> bool {
        let (cwd, title, command, activate) = match action {
            ActionSpec::RunCommand {
                title,
                command,
                cwd: Some(cwd),
                worktree: false,
                activate,
            } => (cwd, Some(title), Some(command), *activate),
            ActionSpec::OpenTab {
                title,
                agent,
                command,
                cwd: Some(cwd),
            } if agent.as_deref().is_none_or(|a| a == "shell") => {
                (cwd, title.as_ref(), command.as_ref(), true)
            }
            _ => return false,
        };
        let project = match scope {
            ToolbarScope::Project => self.toolbar_project_index().map(|i| &self.projects[i]),
            ToolbarScope::Global => self.project_of(&expand_tilde(cwd)),
        };
        let project = project.map(|p| p.id.clone());
        let place = project.as_deref().unwrap_or(cwd);
        let key = format!("{}:{button}:{place}", scope.as_str());
        if let Some(command) = command {
            let open = self.tabs.iter().position(|t| {
                t.run.as_ref().is_some_and(|r| r.key == key) && t.terminal.is_alive()
            });
            if let Some(index) = open {
                if let Some(run) = self.tabs[index].run.as_mut() {
                    run.next = Some(NextRun {
                        command: command.clone(),
                        cwd: cwd.clone(),
                        since: Instant::now(),
                        interrupted: false,
                        idle: None,
                    });
                }
                if activate {
                    self.select_tab(index);
                    self.focus = Focus::Center;
                }
                self.tick_run_shells();
                return true;
            }
        }
        let opened = self.open_shell_in(ShellSpec {
            project,
            cwd,
            title: title.cloned(),
            run: command.map(|command| (command.as_str(), key)),
            activate,
        });
        if let Err(err) = opened {
            self.toast(err.to_string(), Tone::Danger);
        }
        true
    }

    /// The command of a button reported that it began or ended.
    pub(crate) fn command_state(&mut self, terminal_id: &str, ended: Option<i32>) {
        let Some(i) = self.tabs.iter().position(|t| t.terminal.id == terminal_id) else {
            return;
        };
        let seen = self.tab_in_front() && self.active == i;
        let tab = &mut self.tabs[i];
        let Some(run) = &mut tab.run else {
            return;
        };
        run.state = ended.map_or(RunState::Running, RunState::Ended);
        let title = tab.title.clone();
        let long = run.started.is_some_and(|t| t.elapsed() > LONG_RUN);
        // A run that is about to start again did not fail.
        let restarts = run.next.is_some();
        self.state_dirty = true;
        match ended {
            Some(code) if !seen && !restarts && !STOPPED.contains(&code) => {
                if code != 0 {
                    self.toast(format!("'{title}' failed (exit {code})"), Tone::Danger);
                } else if long {
                    self.toast(format!("'{title}' is finished"), Tone::Success);
                }
            }
            _ => {}
        }
    }

    /// The open shell of a button, for the project that is shown.
    fn button_tab(&self, scope: ToolbarScope, id: &str) -> Option<usize> {
        let prefix = format!("{}:{id}:", scope.as_str());
        let shells = || {
            self.tabs.iter().enumerate().filter_map(|(i, t)| {
                let place = t.run.as_ref()?.key.strip_prefix(&prefix)?;
                t.terminal.is_alive().then_some((i, place))
            })
        };
        shells().next()?;
        let buttons = match scope {
            ToolbarScope::Global => &self.global_toolbar,
            ToolbarScope::Project => &self.projects[self.toolbar_project_index()?].toolbar,
        };
        let fixed = match &buttons.iter().find(|b| b.id == id)?.action {
            ActionSpec::RunCommand { cwd, .. } | ActionSpec::OpenTab { cwd, .. } => cwd.clone(),
            _ => None,
        };
        let dir = fixed.map_or_else(|| self.active_workspace_dir(), |cwd| expand_tilde(&cwd));
        let project = match scope {
            ToolbarScope::Project => self.toolbar_project_index().map(|i| &self.projects[i]),
            ToolbarScope::Global => self.project_of(&dir),
        };
        let dir = dir.to_string_lossy();
        let wanted = project.map_or(dir.as_ref(), |p| p.id.as_str());
        shells().find(|(_, place)| *place == wanted).map(|(i, _)| i)
    }

    /// How the last command of a button goes.
    pub(crate) fn button_mark(
        &self,
        scope: ToolbarScope,
        id: &str,
    ) -> Option<(&'static str, Tone)> {
        let run = self.tabs[self.button_tab(scope, id)?].run.as_ref()?;
        match run.state {
            RunState::Running => Some(("●", Tone::Success)),
            RunState::Ended(0) => Some(("✓", Tone::Success)),
            RunState::Ended(code) if STOPPED.contains(&code) => None,
            RunState::Ended(_) => Some(("✗", Tone::Danger)),
            RunState::Unknown => None,
        }
    }

    pub(crate) fn open_button_menu(&mut self, scope: ToolbarScope, id: &str) {
        let of = |action| Action::Button(action, scope, id.to_string());
        let mut items = Vec::new();
        let mut intro = String::new();
        let shell = self
            .button_tab(scope, id)
            .and_then(|i| self.tabs[i].run.as_ref());
        if let Some(run) = shell {
            let running = run.state == RunState::Running;
            intro = match run.state {
                RunState::Running => "It is running.".to_string(),
                RunState::Ended(0) => "The last run was successful.".to_string(),
                RunState::Ended(code) => format!("The last run ended with exit code {code}."),
                RunState::Unknown => String::new(),
            };
            let label = if running { "Restart" } else { "Run again" };
            items.push(Item::new(label, "in the same shell", of(ButtonAction::Run)));
            if running {
                items.push(Item::new("Stop", "Ctrl+C", of(ButtonAction::Stop)));
            }
            if running && run.stopping {
                let kill = Item::new(
                    "Force to stop",
                    "unsaved work is lost",
                    of(ButtonAction::Kill),
                );
                items.push(kill.tone(Tone::Danger));
            }
            items.push(Item::new("Show its shell", "", of(ButtonAction::Show)));
        } else {
            items.push(Item::new("Run", "", of(ButtonAction::Run)));
        }
        items.push(Item::new("Edit the button", "", of(ButtonAction::Edit)));
        self.show(Palette::new("Action button", items).intro(intro));
    }

    pub(crate) fn run_button_action(
        &mut self,
        action: ButtonAction,
        scope: ToolbarScope,
        id: &str,
    ) {
        match action {
            ButtonAction::Run => return self.invoke_toolbar_button(scope, id),
            ButtonAction::Edit => return self.open_toolbar_editor(scope, Some(id)),
            _ => {}
        }
        let Some(i) = self.button_tab(scope, id) else {
            return;
        };
        if action == ButtonAction::Show {
            self.select_tab(i);
            self.focus = Focus::Center;
            return;
        }
        let tab = &mut self.tabs[i];
        let (Some(run), Some(handle)) = (&mut tab.run, &tab.terminal.handle) else {
            return;
        };
        // Never a program that the user started there.
        let Some(group) = handle
            .foreground_program()
            .filter(|g| run.group == Some(*g))
        else {
            return;
        };
        if action == ButtonAction::Stop {
            run.stopping = true;
            handle.interrupt();
        } else {
            #[cfg(unix)]
            std::thread::spawn(move || konsol_term::kill_process_group(group));
            #[cfg(not(unix))]
            let _ = group;
        }
    }

    /// Stop, then start again what a run button asked for.
    pub(crate) fn tick_run_shells(&mut self) {
        let mut notes = Vec::new();
        for tab in &mut self.tabs {
            let (Some(run), Some(handle)) = (&mut tab.run, &tab.terminal.handle) else {
                continue;
            };
            if run.learn == 0 && run.next.is_none() && run.state != RunState::Running {
                continue;
            }
            let running = handle.foreground_program();
            if running.is_none() && run.learn == 0 && run.state == RunState::Running {
                // Ended without a report, as when it was killed.
                run.state = RunState::Unknown;
                self.needs_draw = true;
            }
            if run.learn > 0 {
                run.learn -= 1;
                if running.is_some() {
                    run.group = running;
                    run.learn = 0;
                    self.state_dirty = true;
                }
            }
            let Some(next) = &mut run.next else { continue };
            if let Some(program) = running {
                next.idle = None;
                if run.group != Some(program) {
                    notes.push(format!(
                        "Not started: '{}' is busy with another program",
                        tab.title
                    ));
                    run.next = None;
                } else if !next.interrupted {
                    next.interrupted = true;
                    let _ = handle.write(b"\x03");
                } else if next.since.elapsed() > STOP_WAIT {
                    notes.push(format!(
                        "Not started: the last run in '{}' does not stop",
                        tab.title
                    ));
                    run.next = None;
                }
                continue;
            }
            let idle = next.idle.get_or_insert_with(Instant::now).elapsed();
            let prompt = handle.with_screen(|s| s.bracketed_paste());
            if (!prompt && idle < SETTLE) || run.learn > 0 {
                continue;
            }
            let here = handle.pid().and_then(konsol_term::process_cwd);
            let here = here.unwrap_or_else(|| tab.workspace.clone());
            let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            let target = expand_tilde(&next.cwd);
            // The space keeps it out of the history of most shells.
            let mut line = format!(" {}", next.command);
            let ready = run.script.as_ref().is_some_and(|file| {
                let text = script(&self.cfg.shell(), &target, &next.command);
                crate::agent_link::write_private(file, &text).is_ok()
            });
            if ready {
                line = " sh \"$KONSOL_RUN\"".to_string();
            } else if real(&here) != real(&target) {
                let quoted = target.to_string_lossy().replace('\'', "'\\''");
                line = format!(" cd '{quoted}'; {}", next.command);
            }
            // First remove what may be typed already.
            let typed = handle
                .write(b"\x15")
                .and_then(|()| handle.write_text(&line, true));
            if let Err(err) = typed {
                notes.push(format!("Not started in '{}': {err}", tab.title));
            }
            tab.scrollback = 0;
            handle.set_scrollback(0);
            run.next = None;
            run.group = None;
            run.stopping = false;
            run.started = Some(Instant::now());
            run.learn = LEARN_TICKS;
        }
        for note in notes {
            self.toast(note, Tone::Warning);
        }
    }
}
