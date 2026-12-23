//! Terminals that survive the end of Konsol, see [`konsol_term::keeper`].

use serde::{Deserialize, Serialize};

use konsol_core::Tone;
use konsol_term::{SpawnRequest, TerminalHandle};

use crate::app::{App, Tab, TerminalSlot};
use crate::extras::SavedTab;

/// What the next Konsol needs to know about a terminal. It holds the task
/// token, so it only lives in the memory of the keeper.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct KeptMeta {
    pub tab: String,
    pub task: Option<String>,
    pub token: Option<String>,
    pub agent: Option<String>,
    pub label: String,
    pub title: String,
    pub cwd: String,
    pub remote: bool,
    pub antigravity: bool,
    /// Where the agent expects Konsol's tools and hooks.
    pub mcp_url: Option<String>,
}

impl App {
    /// Start a terminal, in a keeper when that is possible.
    pub(crate) fn spawn_terminal(
        &self,
        req: SpawnRequest,
        meta: &KeptMeta,
    ) -> anyhow::Result<TerminalHandle> {
        #[cfg(unix)]
        if let Some(keeper) = self
            .keeper
            .as_ref()
            .filter(|_| self.cfg.features.keep_terminals)
        {
            let name = crate::agent_link::link_name(&meta.tab);
            let (again, events) = (req.clone(), self.term_tx.clone());
            let meta = serde_json::to_value(meta)?;
            match TerminalHandle::spawn_kept(keeper, &name, req, meta, events) {
                Err(err) if !err.is::<konsol_term::keeper::ProgramFailed>() => {
                    tracing::warn!("terminal without a keeper: {err:#}");
                    return TerminalHandle::spawn(again, self.term_tx.clone());
                }
                done => return done,
            }
        }
        let _ = meta;
        TerminalHandle::spawn(req, self.term_tx.clone())
    }

    /// Names of the terminals that an ended Konsol left running.
    pub(crate) fn kept_terminals(&self) -> Vec<String> {
        #[cfg(unix)]
        if let Some(keeper) = &self.keeper {
            return keeper.kept();
        }
        Vec::new()
    }

    /// Take over the terminal `name` with everything that belongs to its tab.
    #[cfg(not(unix))]
    pub(crate) fn adopt_terminal(&mut self, _: &str, _: Option<&SavedTab>) -> Option<usize> {
        None
    }

    /// Take over the terminal `name` with everything that belongs to its tab.
    #[cfg(unix)]
    pub(crate) fn adopt_terminal(&mut self, name: &str, saved: Option<&SavedTab>) -> Option<usize> {
        let keeper = self.keeper.as_ref()?;
        let lines = self.cfg.scrollback_lines;
        let attached = TerminalHandle::attach(keeper, name, lines, self.term_tx.clone());
        let (handle, meta) = match attached {
            Ok((handle, meta)) => (handle, serde_json::from_value(meta).unwrap_or_default()),
            Err(err) => {
                tracing::warn!("terminal {name} not taken over: {err:#}");
                return None;
            }
        };
        let meta: KeptMeta = meta;
        let used = |t: &Tab| t.id == meta.tab || t.terminal.id == handle.id();
        if meta.tab.is_empty() || self.tabs.iter().any(used) {
            return None;
        }
        // The ids are part of the agent's addresses, so they stay the same.
        for id in [&meta.tab, handle.id()] {
            if let Some((prefix, n)) = id.rsplit_once('-')
                && let Ok(n) = n.parse()
            {
                let counter = self.counters.entry(prefix.to_string()).or_insert(0);
                *counter = (*counter).max(n);
            }
        }
        let task = meta
            .task
            .as_ref()
            .and_then(|id| self.tasks.iter().position(|t| &t.id == id));
        let session = match task {
            Some(i) => self.tasks[i].acp_session_id.clone(),
            None => saved.and_then(|s| s.session.clone()),
        };
        let cwd = std::path::PathBuf::from(saved.map_or(&meta.cwd, |s| &s.cwd));
        let (left, right) = self.default_panels();
        let tab = Tab {
            id: meta.tab.clone(),
            title: saved.map_or(&meta.title, |s| &s.title).clone(),
            custom_title: saved.map_or(meta.remote, |s| s.custom_title),
            remote: meta.remote,
            agent_title_active: false,
            workspace_display: konsol_core::display_path(&cwd),
            workspace: cwd,
            terminal: TerminalSlot {
                id: handle.id().to_string(),
                program_label: meta.label,
                agent: meta.agent,
                handle: Some(handle),
                acp: None,
                transcript: Default::default(),
                acp_input: String::new(),
                acp_input_cursor: 0,
                acp_files: Vec::new(),
                wheel: Default::default(),
                acp_session_id: session,
                task_id: meta.task.clone(),
            },
            left,
            right,
            scrollback: 0,
            cwd_from_osc7: false,
            project: saved.and_then(|s| s.project.clone()),
            run: saved.and_then(|s| s.run.clone()),
        };
        if let (Some(task), Some(token)) = (meta.task, meta.token) {
            self.task_tokens.insert(task, token);
        }
        if saved.is_some_and(|s| s.hooked) {
            self.hook_tabs.insert(meta.tab.clone());
        }
        if meta.mcp_url.is_some() && meta.mcp_url != self.mcp_url {
            self.toast(
                format!(
                    "'{}' still runs but cannot reach Konsol: the port changed",
                    tab.title
                ),
                Tone::Warning,
            );
        }
        let (tab_id, terminal_id) = (tab.id.clone(), tab.terminal.id.clone());
        self.tabs.push(tab);
        if meta.antigravity {
            self.antigravity_tabs.insert(tab_id.clone());
            self.sync_antigravity_mcp_config();
        }
        if let Some(i) = task {
            let task = &mut self.tasks[i];
            task.tab_id = Some(tab_id.clone());
            task.terminal_id = Some(terminal_id);
            // Loading closed every open task, but this one goes on.
            let ended = task.note.as_deref() == Some(crate::store::SESSION_ENDED);
            if let Some(status) = saved
                .and_then(|s| s.task_status)
                .or(ended.then_some(konsol_core::TaskStatus::Working))
            {
                task.status = status;
            }
            if ended {
                task.note = None;
            }
            let (id, status) = (task.id.clone(), task.status);
            let binding = task.orchestration_id.clone();
            self.seen_status.insert(id.clone(), status);
            if let Some(binding) = binding {
                self.link_task_to_orchestration(&binding, &id, Some(&tab_id));
            }
        }
        Some(self.tabs.len() - 1)
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use konsol_term::keeper::{Keeper, run};

    /// Not a test: the process that a keeper of the tests runs in.
    #[test]
    #[ignore = "started by other tests"]
    fn keeper_process() {
        let _ = run();
    }

    pub(crate) fn keeper(dir: &std::path::Path) -> Keeper {
        let args = ["--exact", "kept::tests::keeper_process", "--ignored"];
        Keeper {
            program: std::env::current_exe().unwrap(),
            args: args.map(String::from).to_vec(),
            dir: dir.join("t"),
        }
    }
}
