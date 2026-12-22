//! Shells opened from the action bar and from a project's "Shells" list.
//!
//! A run button keeps using its shell while that is open: a run that is still
//! going is stopped and the command starts again at the prompt.

use std::path::Path;
use std::time::{Duration, Instant};

use konsol_core::{ActionSpec, CommandError, Focus, Tone, ToolbarScope, expand_tilde};
use serde::{Deserialize, Serialize};

use crate::app::App;

/// Runs the command and becomes the shell afterwards. The command is not
/// typed, so it stays out of the shell history. As a job of its own it can be
/// told apart from an idle shell; Ctrl+C ends only the command, and Ctrl+Z is
/// off because nobody could continue the job.
const SCRIPT: &str = "command=$1; shell=$2; shift 2; trap '' TSTP; trap : INT; set -m; \
    (trap : INT; \"$shell\" -c \"$command\"; :); trap - INT TSTP; exec \"$@\"";

/// How long a stopped command may take to end.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// Shells without bracketed paste do not show that they are ready.
const SETTLE: Duration = Duration::from_millis(600);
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
    #[serde(skip)]
    learn: u8,
    #[serde(skip)]
    next: Option<NextRun>,
}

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

impl App {
    fn open_shell_in(&mut self, spec: ShellSpec) -> Result<(), CommandError> {
        let cwd = self.resolve_cwd(Some(spec.cwd))?;
        let named = spec.title.is_some();
        let mut launch = self.launch_for_agent("shell", spec.title, cwd, None)?;
        if let Some((command, _)) = &spec.run {
            let mut args = ["-c", SCRIPT, "sh", command, &self.cfg.shell()]
                .map(String::from)
                .to_vec();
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
            learn: LEARN_TICKS,
            ..Default::default()
        });
        if spec.activate {
            self.focus = Focus::Center;
        }
        self.state_dirty = true;
        Ok(())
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

    /// Stop, then start again what a run button asked for.
    pub(crate) fn tick_run_shells(&mut self) {
        let mut notes = Vec::new();
        for tab in &mut self.tabs {
            let (Some(run), Some(handle)) = (&mut tab.run, &tab.terminal.handle) else {
                continue;
            };
            if run.learn == 0 && run.next.is_none() {
                continue;
            }
            let running = handle.foreground_program();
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
            if real(&here) != real(&target) {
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
            run.learn = LEARN_TICKS;
        }
        for note in notes {
            self.toast(note, Tone::Warning);
        }
    }
}
