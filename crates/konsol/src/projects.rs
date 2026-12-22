//! Projects, macOS-safe Folder Picker, Customizable Action Ribbon (Toolbar),
//! and Settings / Theme Accent controller.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use konsol_core::{
    ActionSpec, AppCommand, Focus, Project, TabSpec, ThemeAccentPreset, Tone, ToolbarButton,
    ToolbarScope, display_path, parse_hex_rgb,
};
use konsol_ui::model::{
    NavOrch, NavProject, ProjectOrchSummary, ProjectView, ToolbarButtonView, ToolbarView,
};
use serde_json::{Value, json};

use crate::app::{App, DeleteTarget, Overlay, RenameTarget, folder_title_for_cwd};

/// One directory entry displayed inside the macOS-safe Folder Picker.
#[derive(Debug, Clone)]
pub struct FolderEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_parent: bool,
}

/// Safely list only direct subdirectories of `dir` without recursing into
/// protected macOS TCC folders (`~/Desktop`, `~/Documents`, `~/Downloads`)
/// until the user explicitly chooses to enter them.
pub fn read_folder_entries_safe(dir: &Path, show_hidden: bool) -> Result<Vec<FolderEntry>, String> {
    let mut entries = Vec::new();
    if let Some(parent) = dir.parent()
        && parent != dir
    {
        entries.push(FolderEntry {
            name: "..".to_string(),
            path: parent.to_path_buf(),
            is_parent: true,
        });
    }
    let read = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return Err(format!(
                "Access denied by OS for {} — grant Folder / Full Disk Access to your terminal in macOS System Settings, or choose another folder.",
                display_path(dir)
            ));
        }
        Err(err) => {
            return Err(format!("Cannot read {}: {err}", display_path(dir)));
        }
    };
    let mut subdirs: Vec<FolderEntry> = Vec::new();
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        // Use `file_type()` on the DirEntry so we never dereference/open
        // protected child directories just to list the parent directory.
        // Never follow symlink targets here: dereferencing a symlink into a
        // TCC-protected folder would trigger a permission prompt just by
        // listing the parent directory.
        let is_dir = item.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
        if is_dir {
            subdirs.push(FolderEntry {
                name,
                path: item.path(),
                is_parent: false,
            });
        }
    }
    subdirs.sort_by_key(|e| e.name.to_ascii_lowercase());
    entries.extend(subdirs);
    Ok(entries)
}

/// Row to highlight in the listing of a folder: the folder the user just came
/// out of, else the first subfolder, so that Enter keeps going deeper instead
/// of bouncing back through "..".
pub fn folder_start_row(entries: &[FolderEntry], came_from: Option<&Path>) -> usize {
    entries
        .iter()
        .position(|e| !e.is_parent && Some(e.path.as_path()) == came_from)
        .or_else(|| entries.iter().position(|e| !e.is_parent))
        .unwrap_or(0)
}

/// Show `target` in the folder picker, or report why that is not possible.
pub fn show_folder(
    target: PathBuf,
    show_hidden: bool,
    current_dir: &mut PathBuf,
    entries: &mut Vec<FolderEntry>,
    selected: &mut usize,
    error: &mut Option<String>,
) {
    match read_folder_entries_safe(&target, show_hidden) {
        Ok(list) => {
            *selected = folder_start_row(&list, Some(current_dir));
            *current_dir = target;
            *entries = list;
            *error = None;
        }
        Err(err) => *error = Some(err),
    }
}

fn canonical_path_string(path: &Path) -> String {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon.to_string_lossy().into_owned()
}

impl App {
    /// Cached canonical path (short-lived disk I/O avoidance for render paths).
    pub fn canonical_cached(&self, path: &Path) -> String {
        let key = path.to_string_lossy().into_owned();
        if let Some(cached) = self.canonical_cache.borrow().get(&key) {
            return cached.clone();
        }
        let canon = canonical_path_string(path);
        self.canonical_cache.borrow_mut().insert(key, canon.clone());
        canon
    }

    pub fn git_branch_cached(&self, dir: &str) -> Option<String> {
        const TTL: std::time::Duration = std::time::Duration::from_secs(5);
        if let Some((val, at)) = self.git_branch_cache.borrow().get(dir)
            && at.elapsed() < TTL
        {
            return val.clone();
        }
        let val = detect_git_branch_quick(Path::new(dir));
        self.git_branch_cache
            .borrow_mut()
            .insert(dir.to_string(), (val.clone(), std::time::Instant::now()));
        val
    }
}

fn detect_git_branch_quick(dir: &Path) -> Option<String> {
    let head_file = dir.join(".git").join("HEAD");
    let text = std::fs::read_to_string(head_file).ok()?;
    let trimmed = text.trim();
    if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
        Some(branch.to_string())
    } else if !trimmed.is_empty() {
        Some(trimmed.chars().take(8).collect())
    } else {
        None
    }
}

impl App {
    // ------------------------------------------------------------------
    // Settings & Theme Accent
    // ------------------------------------------------------------------

    pub fn open_settings(&mut self) {
        self.refresh_plugins();
        let selected = ThemeAccentPreset::parse(&self.cfg.ui.accent)
            .and_then(|p| ThemeAccentPreset::ALL.iter().position(|x| *x == p))
            .unwrap_or(ThemeAccentPreset::ALL.len()); // custom hex row
        let custom_hex = if ThemeAccentPreset::parse(&self.cfg.ui.accent).is_some() {
            String::new()
        } else {
            self.cfg.ui.accent.clone()
        };
        let custom_hex_cursor = custom_hex.chars().count();
        let nav_hex_input = self.cfg.ui.nav_color.clone();
        let nav_hex_cursor = nav_hex_input.chars().count();
        let bg_hex_input = self.cfg.ui.bg_color.clone();
        let bg_hex_cursor = bg_hex_input.chars().count();
        let mcp_port_input = self.cfg.mcp.port.to_string();
        let mcp_port_cursor = mcp_port_input.chars().count();
        self.overlay = Some(Overlay::Settings {
            selected,
            custom_hex,
            custom_hex_cursor,
            editing_hex: false,
            nav_hex_input,
            nav_hex_cursor,
            editing_nav_hex: false,
            bg_hex_input,
            bg_hex_cursor,
            editing_bg_hex: false,
            mcp_port_input,
            mcp_port_cursor,
            editing_port: false,
            error: None,
        });
    }

    pub fn apply_theme_accent(&mut self, spec: &str) -> Result<(), String> {
        let cleaned = spec.trim();
        let canonical = if let Some(preset) = ThemeAccentPreset::parse(cleaned) {
            preset.as_str().to_string()
        } else if let Some((r, g, b)) = parse_hex_rgb(cleaned) {
            format!("#{r:02X}{g:02X}{b:02X}")
        } else {
            return Err("Enter a valid #RRGGBB hex color (e.g. #FF8800)".to_string());
        };
        self.cfg.ui.accent = canonical.clone();
        self.rebuild_theme();
        self.persist_config();
        self.toast(format!("Theme accent set to {canonical}"), Tone::Success);
        Ok(())
    }

    fn rebuild_theme(&mut self) {
        self.theme = konsol_ui::Theme::with_colors(
            &self.cfg.ui.accent,
            &self.cfg.ui.nav_color,
            &self.cfg.ui.bg_color,
        );
    }

    fn parse_theme_hex(spec: &str) -> Result<String, String> {
        let cleaned = spec.trim();
        if let Some((r, g, b)) = parse_hex_rgb(cleaned) {
            Ok(format!("#{r:02X}{g:02X}{b:02X}"))
        } else {
            Err("Enter a valid #RRGGBB hex color (e.g. #131822)".to_string())
        }
    }

    pub fn apply_nav_color(&mut self, spec: &str) -> Result<(), String> {
        let canonical = Self::parse_theme_hex(spec)?;
        self.cfg.ui.nav_color = canonical.clone();
        self.rebuild_theme();
        self.persist_config();
        self.toast(
            format!("Navigation color set to {canonical}"),
            Tone::Success,
        );
        Ok(())
    }

    pub fn apply_bg_color(&mut self, spec: &str) -> Result<(), String> {
        let canonical = Self::parse_theme_hex(spec)?;
        self.cfg.ui.bg_color = canonical.clone();
        self.rebuild_theme();
        self.persist_config();
        self.toast(
            format!("General background set to {canonical}"),
            Tone::Success,
        );
        Ok(())
    }

    pub fn apply_mcp_server_settings(&mut self, enabled: bool, port: u16) -> Result<(), String> {
        if port == 0 {
            return Err("Port must be between 1 and 65535".to_string());
        }
        let changed = self.cfg.mcp.enabled != enabled
            || self.cfg.mcp.port != port
            || (enabled && (self.mcp_url.is_none() || self.mcp_actual_port != Some(port)))
            || (!enabled && self.mcp_url.is_some());
        self.cfg.mcp.enabled = enabled;
        self.cfg.mcp.port = port;
        #[cfg(not(test))]
        if let Ok(path) = crate::config::Config::path()
            && let Err(err) = self.cfg.save_to(&path)
        {
            tracing::warn!("failed to save MCP settings to {}: {err:#}", path.display());
        }
        if changed {
            self.pending_mcp_restart = Some((enabled, self.cfg.mcp.host.clone(), port));
            if enabled {
                self.toast(
                    format!(
                        "Restarting MCP & Hooks server on {}:{}...",
                        self.cfg.mcp.host, port
                    ),
                    Tone::Info,
                );
            } else {
                self.toast("Stopping MCP & Hooks server...", Tone::Info);
            }
        } else {
            self.toast(format!("MCP port unchanged ({port})"), Tone::Info);
        }
        Ok(())
    }

    /// Persist config.toml changes (skipped under unit tests).
    pub fn persist_config(&self) {
        #[cfg(not(test))]
        if let Ok(path) = crate::config::Config::path()
            && let Err(err) = self.cfg.save_to(&path)
        {
            tracing::warn!("failed to save config to {}: {err:#}", path.display());
        }
    }

    pub fn apply_auto_mode(&mut self, enabled: bool) {
        self.cfg.auto_mode = enabled;
        self.auto_mode_flag
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        if let Ok(path) = crate::config::Config::path()
            && let Err(err) = self.cfg.save_to(&path)
        {
            tracing::warn!(
                "failed to save Auto mode setting to {}: {err:#}",
                path.display()
            );
        }
        self.sync_live_acp_policies();
        if enabled {
            // Existing live PTY agent tabs currently blocked on a folder trust
            // prompt: start the retrying watcher (deduplicated per tab). Task
            // prompt loops already handle their own trust confirmation.
            let pending: Vec<usize> = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(_, tab)| self.is_non_shell_agent(tab.terminal.agent.as_deref()))
                .filter_map(|(idx, tab)| {
                    let handle = tab.terminal.handle.as_ref()?;
                    if !handle.is_alive() {
                        return None;
                    }
                    let screen = handle.screen_text(false, 45);
                    crate::commands::is_folder_trust_screen(&screen).then_some(idx)
                })
                .collect();
            for idx in pending {
                self.spawn_auto_trust_watcher(idx);
            }
        }
        let note = if enabled {
            "Auto mode ON — permissions & folder trust auto-approved (ReadOnly stays read-only)"
        } else {
            "Auto mode OFF — policies may ask for approval"
        };
        self.log_activity("permission", note, Tone::Info, None, None);
        self.toast(note, Tone::Info);
    }

    /// Push the current effective permission policy + scope into every live
    /// ACP session so toggling Auto mode affects already-running agents too.
    pub fn sync_live_acp_policies(&mut self) {
        let updates: Vec<(
            konsol_acp::AcpHandle,
            konsol_core::PermissionPolicy,
            Option<konsol_core::TaskScope>,
        )> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                let acp = tab.terminal.acp.clone()?;
                let task = tab
                    .terminal
                    .task_id
                    .as_deref()
                    .and_then(|tid| self.tasks.iter().find(|t| t.id == tid));
                let base = task
                    .map(|t| t.permission_policy)
                    .unwrap_or(self.cfg.default_permission_policy);
                let scope = task.and_then(|t| t.scope.clone());
                Some((acp, self.effective_permission_policy(base), scope))
            })
            .collect();
        for (acp, policy, scope) in updates {
            acp.set_fs_policy(policy, scope);
        }
    }

    pub fn on_mcp_server_restarted(
        &mut self,
        enabled: bool,
        requested_port: u16,
        new_url: Option<String>,
        actual_port: Option<u16>,
        err: Option<String>,
    ) {
        let previous_url = self.mcp_url.clone();
        self.mcp_url = new_url.clone();
        self.mcp_actual_port = if enabled && err.is_none() {
            actual_port
        } else {
            None
        };
        // Refresh on-disk per-tab MCP config files for future agent launches.
        // Already-running PTY/ACP processes keep their old env/config URL, so
        // warn the user when the endpoint changed while agents are alive.
        if let Some(url) = new_url.as_deref() {
            let cfg_dir = crate::config::state_dir().join("mcp-configs");
            if std::fs::create_dir_all(&cfg_dir).is_ok() {
                let entries: Vec<(String, Option<String>)> = self
                    .tabs
                    .iter()
                    .map(|t| (t.id.clone(), t.terminal.task_id.clone()))
                    .collect();
                for (tab_id, task_id) in entries {
                    if let Some(tab_url) = self.mcp_url_for(task_id.as_deref(), Some(&tab_id)) {
                        let payload = serde_json::json!({
                            "mcpServers": {
                                "konsol": {
                                    "type": "http",
                                    "url": tab_url,
                                    "timeout": crate::agent_link::MCP_CALL_TIMEOUT_SECS * 1000,
                                }
                            }
                        });
                        let path = cfg_dir.join(format!("{tab_id}.json"));
                        let _ = std::fs::write(
                            path,
                            serde_json::to_string_pretty(&payload).unwrap_or_default(),
                        );
                    }
                }
            }
            let _ = url;
        }
        let live_agents = self.tabs.iter().filter(|t| t.terminal.is_alive()).count();
        let endpoint_changed = previous_url != new_url;
        if let Some(err) = err {
            self.log_activity(
                "mcp",
                format!("MCP server restart failed: {err}"),
                Tone::Danger,
                None,
                None,
            );
            self.toast(format!("MCP server failed: {err}"), Tone::Danger);
        } else if !enabled {
            if endpoint_changed && live_agents > 0 {
                let note = format!(
                    "MCP & Hooks server stopped; {live_agents} running agent(s) lost their MCP endpoint — restart them to reconnect"
                );
                self.log_activity("mcp", note.clone(), Tone::Warning, None, None);
                self.toast(note, Tone::Warning);
            } else {
                self.log_activity("mcp", "MCP & Hooks server stopped", Tone::Info, None, None);
                self.toast("MCP & Hooks server stopped", Tone::Info);
            }
        } else if let Some(url) = new_url {
            let mut note = match actual_port {
                Some(p) if p != requested_port => {
                    format!("MCP server restarted on {url} (port {requested_port} was busy)")
                }
                _ => format!("MCP server restarted on {url}"),
            };
            if endpoint_changed && live_agents > 0 {
                note.push_str(&format!(
                    " — {live_agents} running agent(s) still hold the old endpoint; restart them to reconnect MCP"
                ));
                self.log_activity("mcp", note.clone(), Tone::Warning, None, None);
                self.toast(note, Tone::Warning);
            } else {
                self.log_activity("mcp", note.clone(), Tone::Success, None, None);
                self.toast(note, Tone::Success);
            }
        }
        self.sync_antigravity_mcp_config();
        self.needs_draw = true;
    }

    // ------------------------------------------------------------------
    // Projects & macOS-safe Folder Picker
    // ------------------------------------------------------------------

    /// Ensure every loaded orchestration's workspace `cwd` has a corresponding
    /// `Project` record so all orchestrations appear cleanly nested under `Projects`.
    pub fn sync_projects_from_orchestrations(&mut self) {
        let orch_cwds: Vec<(String, i64)> = self
            .orchestrations
            .iter()
            .map(|o| (o.cwd.clone(), o.created_epoch_secs))
            .collect();
        for (cwd, epoch) in orch_cwds {
            let canon = canonical_path_string(Path::new(&cwd));
            if !self.projects.iter().any(|p| p.path == canon) {
                let id = self.next_id("proj");
                let name = folder_title_for_cwd(Path::new(&canon));
                let proj = Project {
                    id,
                    name,
                    path: canon,
                    last_opened_epoch_secs: epoch.max(1),
                    hidden: false,
                    toolbar: Vec::new(),
                };
                if let Some(store) = &self.store {
                    let _ = store.save_project(&proj);
                }
                self.projects.push(proj);
            }
        }
        self.sort_projects_by_recent();
    }

    pub fn sort_projects_by_recent(&mut self) {
        self.projects.sort_by(|a, b| {
            b.last_opened_epoch_secs
                .cmp(&a.last_opened_epoch_secs)
                .then_with(|| a.name.cmp(&b.name))
        });
    }

    /// Find or create a `Project` for `path`, bumping its `last_opened_epoch_secs`.
    pub fn ensure_project_for_path(&mut self, path: &Path, touch: bool) -> String {
        let canon = canonical_path_string(path);
        let now = chrono::Utc::now().timestamp();
        if let Some(proj) = self.projects.iter_mut().find(|p| p.path == canon) {
            if touch {
                proj.last_opened_epoch_secs = now;
                proj.hidden = false;
            }
            let id = proj.id.clone();
            let snapshot = proj.clone();
            if let Some(store) = &self.store {
                let _ = store.save_project(&snapshot);
            }
            self.sort_projects_by_recent();
            return id;
        }
        let id = self.next_id("proj");
        let name = folder_title_for_cwd(Path::new(&canon));
        let proj = Project {
            id: id.clone(),
            name,
            path: canon,
            last_opened_epoch_secs: now,
            hidden: false,
            toolbar: Vec::new(),
        };
        if let Some(store) = &self.store {
            let _ = store.save_project(&proj);
        }
        self.projects.push(proj);
        self.sort_projects_by_recent();
        id
    }

    pub fn select_project(&mut self, project_id: &str) {
        let now = chrono::Utc::now().timestamp();
        let Some(proj) = self.projects.iter_mut().find(|p| p.id == project_id) else {
            return;
        };
        proj.last_opened_epoch_secs = now;
        proj.hidden = false;
        let snap = proj.clone();
        if let Some(store) = &self.store {
            let _ = store.save_project(&snap);
        }
        self.sort_projects_by_recent();
        self.active_orchestration = None;
        self.active_project = Some(project_id.to_string());
        self.toolbar_general = false;
        self.toolbar_scope_project = None;
        self.focus = Focus::Center;
        self.project_scroll
            .entry(project_id.to_string())
            .or_insert(0);
    }

    pub fn open_rename_project(&mut self, project_id: &str) {
        if let Some(proj) = self.projects.iter().find(|p| p.id == project_id) {
            let value = proj.name.clone();
            let cursor = value.chars().count();
            self.overlay = Some(Overlay::Rename {
                target: RenameTarget::Project(proj.id.clone()),
                value,
                cursor,
            });
        }
    }

    pub fn rename_project(
        &mut self,
        project_id: &str,
        new_name: &str,
    ) -> Result<(), konsol_core::CommandError> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(konsol_core::CommandError::new(
                "project name must not be empty",
            ));
        }
        if trimmed.chars().count() > 80 {
            return Err(konsol_core::CommandError::new(
                "project name is too long (max 80 chars)",
            ));
        }
        let Some(proj) = self.projects.iter_mut().find(|p| p.id == project_id) else {
            return Err(konsol_core::CommandError::new("project not found"));
        };
        proj.name = trimmed.to_string();
        let snap = proj.clone();
        if let Some(store) = &self.store {
            let _ = store.save_project(&snap);
        }
        self.toast(format!("Renamed project to '{trimmed}'"), Tone::Info);
        Ok(())
    }

    /// Hide a project from the left sidebar (keeps its Konsol record & custom
    /// toolbar buttons; remains accessible and restorable from `≡ List`).
    pub fn hide_project(&mut self, project_id: &str) {
        let Some(proj) = self.projects.iter_mut().find(|p| p.id == project_id) else {
            return;
        };
        proj.hidden = true;
        let name = proj.name.clone();
        let snap = proj.clone();
        if self.active_project.as_deref() == Some(project_id) {
            self.active_project = None;
        }
        if let Some(store) = &self.store {
            let _ = store.save_project(&snap);
        }
        self.toast(
            format!("Hidden '{name}' from left menu (open anytime via ≡ List)"),
            Tone::Info,
        );
    }

    /// Open a safe typed confirmation dialog before deleting a project from Konsol.
    /// Explicitly reassures the user that files on disk are NEVER deleted.
    pub fn request_delete_project(&mut self, project_id: &str) {
        if !self.projects.iter().any(|p| p.id == project_id) {
            return;
        }
        self.overlay = Some(Overlay::ConfirmDeleteOrchestration {
            target: DeleteTarget::Project(project_id.to_string()),
            confirm_input: String::new(),
            confirm_input_cursor: 0,
            error: None,
        });
    }

    /// Remove a project entry from Konsol (NEVER deletes files on disk).
    pub fn remove_project(&mut self, project_id: &str) {
        let Some(pos) = self.projects.iter().position(|p| p.id == project_id) else {
            return;
        };
        let removed = self.projects.remove(pos);
        if self.active_project.as_deref() == Some(project_id) {
            self.active_project = None;
        }
        self.project_scroll.remove(project_id);
        if let Some(store) = &self.store {
            let _ = store.delete_project(project_id);
        }
        // Remove this workspace's Konsol orchestrations too so they cannot
        // recreate the deleted project on the next launch. Workspace files on
        // disk are never touched.
        let removed_orchs: Vec<String> = self
            .orchestrations
            .iter()
            .filter(|o| canonical_path_string(Path::new(&o.cwd)) == removed.path)
            .map(|o| o.id.clone())
            .collect();
        for oid in removed_orchs {
            self.delete_orchestration(&oid);
        }
        // Persist even when no orchestration existed, so legacy state.json
        // project entries cannot resurrect this project either.
        self.persist_state_now(None, None);
        self.toast(
            format!(
                "Removed '{}' from Projects (folder on disk untouched)",
                removed.name
            ),
            Tone::Info,
        );
    }

    pub fn open_folder_picker(&mut self, start_dir: Option<PathBuf>) {
        let initial = start_dir
            .filter(|p| p.is_dir())
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| self.cwd.clone());
        let (entries, error) = match read_folder_entries_safe(&initial, false) {
            Ok(list) => (list, None),
            Err(err) => (Vec::new(), Some(err)),
        };
        let path_input = initial.to_string_lossy().into_owned();
        let path_cursor = path_input.chars().count();
        self.overlay = Some(Overlay::FolderPicker {
            current_dir: initial,
            selected: folder_start_row(&entries, None),
            entries,
            show_hidden: false,
            creating_folder: false,
            new_folder_name: String::new(),
            new_folder_name_cursor: 0,
            path_input,
            path_cursor,
            editing_path: false,
            error,
        });
    }

    pub fn open_projects_list(&mut self) {
        self.sort_projects_by_recent();
        self.overlay = Some(Overlay::ProjectsList {
            selected: 0,
            filter: String::new(),
            filter_cursor: 0,
        });
    }

    pub fn filtered_project_indices(&self, filter: &str) -> Vec<usize> {
        let q = filter.trim().to_ascii_lowercase();
        self.projects
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                q.is_empty()
                    || p.name.to_ascii_lowercase().contains(&q)
                    || p.path.to_ascii_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Build the top-4 recent projects for the left sidebar, nesting each
    /// project's orchestrations underneath it.
    pub fn build_nav_projects_and_orphans(&self) -> (Vec<NavProject<'_>>, Vec<NavOrch<'_>>) {
        let all_orchs = self.build_nav_orchestrations();
        let mut used_orch_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut nav_projects = Vec::new();

        for proj in self.projects.iter().filter(|p| !p.hidden).take(4) {
            let proj_orchs: Vec<NavOrch<'_>> = self
                .orchestrations
                .iter()
                .zip(all_orchs.iter())
                .filter(|(o, _)| self.canonical_cached(Path::new(&o.cwd)) == proj.path)
                .map(|(_, nav_o)| {
                    used_orch_ids.insert(nav_o.orch_id);
                    NavOrch {
                        orch_id: nav_o.orch_id,
                        name: nav_o.name,
                        active: nav_o.active,
                        running_count: nav_o.running_count,
                        total_agents: nav_o.total_agents,
                        agents: nav_o
                            .agents
                            .iter()
                            .map(|a| konsol_ui::model::NavOrchAgent {
                                agent_id: a.agent_id,
                                agent: a.agent,
                                role_title: a.role_title,
                                status: a.status,
                                tab_id: a.tab_id,
                                active: a.active,
                            })
                            .collect(),
                    }
                })
                .collect();
            nav_projects.push(NavProject {
                project_id: proj.id.as_str(),
                name: proj.name.as_str(),
                active: self.active_orchestration.is_none()
                    && self.active_project.as_deref() == Some(proj.id.as_str()),
                orchestrations: proj_orchs,
            });
        }

        // Only show orchestrations belonging to projects NOT in the top 4 if they are
        // currently active or have running agents (keeps the sidebar focused on top 4).
        let orphans: Vec<NavOrch<'_>> = all_orchs
            .into_iter()
            .filter(|o| !used_orch_ids.contains(o.orch_id) && (o.active || o.running_count > 0))
            .collect();
        (nav_projects, orphans)
    }

    /// Resolve the project context currently active in the UI (active Project view,
    /// active Orchestration's cwd, or active Tab's workspace).
    pub fn current_project_index(&self) -> Option<usize> {
        if let Some(pid) = &self.active_project
            && let Some(idx) = self.projects.iter().position(|p| &p.id == pid)
        {
            return Some(idx);
        }
        let dir = self.active_workspace_dir();
        let canon = self.canonical_cached(&dir);
        self.projects.iter().position(|p| p.path == canon)
    }

    pub fn build_active_project_view<'a>(
        &'a self,
        path_storage: &'a mut String,
        branch_storage: &'a mut Option<String>,
    ) -> Option<ProjectView<'a>> {
        if self.active_orchestration.is_some() {
            return None;
        }
        let pid = self.active_project.as_deref()?;
        let proj = self.projects.iter().find(|p| p.id == pid)?;
        *path_storage = display_path(Path::new(&proj.path));
        *branch_storage = self.git_branch_cached(&proj.path);

        let orchestrations: Vec<ProjectOrchSummary<'a>> = self
            .orchestrations
            .iter()
            .filter(|o| self.canonical_cached(Path::new(&o.cwd)) == proj.path)
            .map(|o| {
                let running = o
                    .agents
                    .iter()
                    .filter(|a| {
                        a.task_id
                            .as_deref()
                            .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
                            .is_some_and(|t| {
                                matches!(
                                    t.status,
                                    konsol_core::TaskStatus::Starting
                                        | konsol_core::TaskStatus::Working
                                        | konsol_core::TaskStatus::Waiting
                                )
                            })
                    })
                    .count();
                ProjectOrchSummary {
                    orch_id: o.id.as_str(),
                    name: o.name.as_str(),
                    goal: o.goal.as_deref(),
                    running,
                    total: o.agents.len(),
                }
            })
            .collect();

        let project_toolbar = proj
            .toolbar
            .iter()
            .map(|b| ToolbarButtonView {
                id: b.id.as_str(),
                scope: ToolbarScope::Project,
                label: b.label.as_str(),
                icon: b.icon.as_slice(),
                description: b.description.as_deref(),
                tone: b.tone,
                icon_only: b.icon_only,
            })
            .collect();
        let global_toolbar = self
            .global_toolbar
            .iter()
            .map(|b| ToolbarButtonView {
                id: b.id.as_str(),
                scope: ToolbarScope::Global,
                label: b.label.as_str(),
                icon: b.icon.as_slice(),
                description: b.description.as_deref(),
                tone: b.tone,
                icon_only: b.icon_only,
            })
            .collect();

        Some(ProjectView {
            id: proj.id.as_str(),
            name: proj.name.as_str(),
            path: path_storage.as_str(),
            git_branch: branch_storage.as_deref(),
            orchestrations,
            project_toolbar,
            global_toolbar,
            scroll: self.project_scroll.get(pid).copied().unwrap_or(0),
        })
    }

    pub fn handle_project_key(&mut self, key: KeyEvent) {
        let Some(pid) = self.active_project.clone() else {
            return;
        };
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        match key.code {
            KeyCode::Char('n') | KeyCode::Char('a') => {
                self.open_new_orchestration_dialog();
            }
            KeyCode::Char('c') => {
                self.open_project_shell(&pid);
            }
            KeyCode::Char('b') => {
                self.open_toolbar_editor(ToolbarScope::Project, None);
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.open_rename_project(&pid);
            }
            KeyCode::Char('X') => {
                self.request_delete_project(&pid);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let cur = self.project_scroll.get(&pid).copied().unwrap_or(0);
                self.project_scroll.insert(pid, cur.saturating_sub(2));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let cur = self.project_scroll.get(&pid).copied().unwrap_or(0);
                self.project_scroll.insert(pid, cur.saturating_add(2));
            }
            _ => {}
        }
    }

    pub fn open_project_shell(&mut self, project_id: &str) {
        let Some(proj) = self.projects.iter().find(|p| p.id == project_id) else {
            return;
        };
        let cwd = proj.path.clone();
        if !Path::new(&cwd).is_dir() {
            self.toast(
                format!("Project directory no longer exists: {cwd}"),
                Tone::Danger,
            );
            return;
        }
        self.active_project = None;
        self.active_orchestration = None;
        self.pending_commands.push(AppCommand::TabCreate {
            spec: TabSpec {
                title: None,
                command: None,
                agent: Some("shell".to_string()),
                cwd: Some(cwd),
            },
            activate: true,
        });
    }

    pub fn handle_project_click(&mut self, token: &str) -> bool {
        let Some(pid) = self.active_project.clone() else {
            return false;
        };
        match token {
            "@proj:new-orch" => {
                self.open_new_orchestration_dialog();
                true
            }
            "@proj:shell" => {
                self.open_project_shell(&pid);
                true
            }
            "@proj:tb-add" => {
                self.open_toolbar_editor(ToolbarScope::Project, None);
                true
            }
            "@proj:rename" => {
                self.open_rename_project(&pid);
                true
            }
            "@proj:remove" => {
                self.request_delete_project(&pid);
                true
            }
            _ => {
                if let Some(oid) = token.strip_prefix("@proj:open-orch:") {
                    self.active_project = None;
                    self.select_orchestration(oid);
                    true
                } else if let Some(rest) = token.strip_prefix("@proj:tb-run:") {
                    if let Some((scope_s, id)) = rest.split_once(':')
                        && let Some(scope) = ToolbarScope::parse(scope_s)
                    {
                        self.invoke_toolbar_button(scope, id);
                    }
                    true
                } else if let Some(rest) = token.strip_prefix("@proj:tb-edit:") {
                    if let Some((scope_s, id)) = rest.split_once(':')
                        && let Some(scope) = ToolbarScope::parse(scope_s)
                    {
                        self.open_toolbar_editor(scope, Some(id));
                    }
                    true
                } else if let Some(rest) = token.strip_prefix("@proj:tb-del:") {
                    if let Some((scope_s, id)) = rest.split_once(':')
                        && let Some(scope) = ToolbarScope::parse(scope_s)
                    {
                        let cwd = self
                            .projects
                            .iter()
                            .find(|p| p.id == pid)
                            .map(|p| p.path.clone());
                        let _ = self.cmd_toolbar_remove_button(scope, cwd.as_deref(), id);
                    }
                    true
                } else {
                    false
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Customizable Action Ribbon (Toolbar)
    // ------------------------------------------------------------------

    pub fn build_toolbar_view(&self) -> ToolbarView<'_> {
        let proj_idx = self.toolbar_project_index();
        let project_name = proj_idx.map(|i| self.projects[i].name.as_str());
        let mut buttons = Vec::new();
        if let Some(pi) = proj_idx {
            for b in &self.projects[pi].toolbar {
                buttons.push(ToolbarButtonView {
                    id: b.id.as_str(),
                    scope: ToolbarScope::Project,
                    label: b.label.as_str(),
                    icon: b.icon.as_slice(),
                    description: b.description.as_deref(),
                    tone: b.tone,
                    icon_only: b.icon_only,
                });
            }
        }
        for b in &self.global_toolbar {
            buttons.push(ToolbarButtonView {
                id: b.id.as_str(),
                scope: ToolbarScope::Global,
                label: b.label.as_str(),
                icon: b.icon.as_slice(),
                description: b.description.as_deref(),
                tone: b.tone,
                icon_only: b.icon_only,
            });
        }
        let multiline = buttons.iter().any(|b| b.icon.len() >= 2);
        ToolbarView {
            project_name,
            buttons,
            multiline,
            edit_mode: self.toolbar_edit_mode,
            show_usage: self.cfg.ui.show_usage_button,
        }
    }

    /// Move a toolbar button in memory without touching disk (used during a
    /// live drag; persistence happens once on mouse-up).
    pub fn reorder_toolbar_button_live(
        &mut self,
        scope: ToolbarScope,
        id: &str,
        target_index: usize,
    ) -> bool {
        match scope {
            ToolbarScope::Global => {
                let Some(from) = self.global_toolbar.iter().position(|b| b.id == id) else {
                    return false;
                };
                let item = self.global_toolbar.remove(from);
                let to = target_index.min(self.global_toolbar.len());
                self.global_toolbar.insert(to, item);
                if to == from {
                    return false;
                }
                self.needs_draw = true;
                true
            }
            ToolbarScope::Project => {
                let Some(pi) = self.toolbar_project_index() else {
                    return false;
                };
                let Some(from) = self.projects[pi].toolbar.iter().position(|b| b.id == id) else {
                    return false;
                };
                let item = self.projects[pi].toolbar.remove(from);
                let to = target_index.min(self.projects[pi].toolbar.len());
                self.projects[pi].toolbar.insert(to, item);
                if to == from {
                    return false;
                }
                self.needs_draw = true;
                true
            }
        }
    }

    /// Persist the current order of one toolbar scope to disk.
    pub fn persist_toolbar_scope(&mut self, scope: ToolbarScope) {
        match scope {
            ToolbarScope::Global => {
                if let Some(store) = &self.store {
                    let _ = store.save_global_toolbar(&self.global_toolbar);
                }
            }
            ToolbarScope::Project => {
                if let Some(pi) = self.toolbar_project_index() {
                    let snap = self.projects[pi].clone();
                    if let Some(store) = &self.store {
                        let _ = store.save_project(&snap);
                    }
                }
            }
        }
    }

    /// Move a toolbar button to a new index within its own scope and persist
    /// the updated order. Returns true when the order actually changed.
    #[allow(dead_code)]
    pub fn reorder_toolbar_button(
        &mut self,
        scope: ToolbarScope,
        id: &str,
        target_index: usize,
    ) -> bool {
        let changed = self.reorder_toolbar_button_live(scope, id, target_index);
        if changed {
            self.persist_toolbar_scope(scope);
        }
        changed
    }

    /// Current ordered button ids for a ribbon scope.
    pub fn toolbar_scope_ids(&self, scope: ToolbarScope) -> Vec<String> {
        match scope {
            ToolbarScope::Global => self.global_toolbar.iter().map(|b| b.id.clone()).collect(),
            ToolbarScope::Project => self
                .toolbar_project_index()
                .map(|pi| {
                    self.projects[pi]
                        .toolbar
                        .iter()
                        .map(|b| b.id.clone())
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Project index that owns the Action Ribbon right now. Honors the
    /// explicit General override selected from the scope chip.
    pub fn toolbar_project_index(&self) -> Option<usize> {
        if let Some(pid) = &self.toolbar_scope_project
            && let Some(idx) = self.projects.iter().position(|p| &p.id == pid)
        {
            return Some(idx);
        }
        if self.toolbar_general {
            return None;
        }
        self.current_project_index()
    }

    /// Open the Action Bar scope picker listing General plus every project.
    pub fn open_toolbar_scope_picker(&mut self) {
        let active_pi = self.toolbar_project_index();
        let active_pid = active_pi.map(|i| self.projects[i].id.clone());
        let mut items = Vec::new();
        let global_count = self.global_toolbar.len();
        items.push(crate::app::ToolbarScopeChoice {
            project_id: None,
            label: "General".to_string(),
            detail: format!(
                "Global action bar · {global_count} button{}",
                if global_count == 1 { "" } else { "s" }
            ),
            active: active_pi.is_none(),
        });
        for p in &self.projects {
            let count = p.toolbar.len();
            items.push(crate::app::ToolbarScopeChoice {
                project_id: Some(p.id.clone()),
                label: p.name.clone(),
                detail: format!(
                    "{count} project action button{} · {}",
                    if count == 1 { "" } else { "s" },
                    display_path(Path::new(&p.path))
                ),
                active: active_pid.as_deref() == Some(p.id.as_str()),
            });
        }
        let selected = items.iter().position(|it| it.active).unwrap_or(0);
        self.overlay = Some(Overlay::ToolbarScopePicker { selected, items });
        self.needs_draw = true;
    }

    /// Switch the Action Ribbon to General (None) or a specific project
    /// without closing the active Project/Orchestration screen.
    pub fn apply_toolbar_scope(&mut self, project_id: Option<String>) {
        match project_id {
            Some(pid) => {
                self.toolbar_general = false;
                self.toolbar_drag = None;
                if let Some(name) = self
                    .projects
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.name.clone())
                {
                    self.toolbar_scope_project = Some(pid);
                    self.toast(format!("Action bar scope: project '{name}'"), Tone::Info);
                } else {
                    self.toolbar_scope_project = None;
                    self.toast("Project not found for action bar scope", Tone::Warning);
                }
                self.needs_draw = true;
            }
            None => {
                self.toolbar_general = true;
                self.toolbar_scope_project = None;
                self.toolbar_drag = None;
                self.needs_draw = true;
                self.toast("Action bar scope: General", Tone::Info);
            }
        }
    }

    /// Remove a ribbon button from edit mode (the per-button × control).
    pub fn delete_toolbar_button_from_ribbon(&mut self, scope: ToolbarScope, id: &str) {
        let cwd = match scope {
            ToolbarScope::Global => None,
            ToolbarScope::Project => self
                .toolbar_project_index()
                .map(|pi| self.projects[pi].path.clone())
                .or_else(|| Some(self.active_workspace_dir().to_string_lossy().into_owned())),
        };
        if let Err(err) = self.cmd_toolbar_remove_button(scope, cwd.as_deref(), id) {
            self.toast(err.0, Tone::Danger);
        }
        if let Some(drag) = &self.toolbar_drag
            && drag.scope == scope
            && drag.id == id
        {
            self.toolbar_drag = None;
        }
        self.needs_draw = true;
    }

    /// Project context for the toolbar editor: the ribbon scope if set, else
    /// the active Project Overview screen (so project-screen buttons still
    /// work even while the ribbon is pinned to General).
    fn editor_project_index(&self) -> Option<usize> {
        self.toolbar_project_index().or_else(|| {
            self.active_project
                .as_deref()
                .and_then(|pid| self.projects.iter().position(|p| p.id == pid))
        })
    }

    pub fn open_toolbar_editor(&mut self, scope: ToolbarScope, edit_id: Option<&str>) {
        let existing = edit_id.and_then(|id| match scope {
            ToolbarScope::Global => self.global_toolbar.iter().find(|b| b.id == id).cloned(),
            ToolbarScope::Project => self.editor_project_index().and_then(|pi| {
                self.projects[pi]
                    .toolbar
                    .iter()
                    .find(|b| b.id == id)
                    .cloned()
            }),
        });
        let (editing_id, label, icon_input, command, tone, icon_only, original_action) =
            if let Some(b) = existing {
                let cmd = match &b.action {
                    ActionSpec::RunCommand { command, .. } => command.clone(),
                    ActionSpec::TerminalInput { text, .. } => text.clone(),
                    ActionSpec::OpenTab { command, .. } => command.clone().unwrap_or_default(),
                    ActionSpec::AgentTask { prompt, .. } => prompt.clone(),
                    ActionSpec::Notify { message, .. } => message.clone(),
                    ActionSpec::SelectTab { tab } => tab.clone(),
                    ActionSpec::PermissionRespond { request_id, .. } => request_id.clone(),
                    ActionSpec::OpenDialog { dialog_id } => dialog_id.clone(),
                };
                (
                    Some(b.id),
                    b.label,
                    b.icon.join("|"),
                    cmd,
                    b.tone,
                    b.icon_only,
                    Some(b.action),
                )
            } else {
                (
                    None,
                    String::new(),
                    "▶".to_string(),
                    String::new(),
                    Tone::Accent,
                    false,
                    None,
                )
            };
        let label_cursor = label.chars().count();
        let icon_input_cursor = icon_input.chars().count();
        let command_cursor = command.chars().count();
        self.overlay = Some(Overlay::ToolbarEditor {
            editing_id,
            scope,
            label,
            label_cursor,
            icon_input,
            icon_input_cursor,
            command,
            command_cursor,
            tone,
            icon_only,
            active_field: 1, // start on Label
            original_action,
            error: None,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_toolbar_editor(
        &mut self,
        editing_id: Option<String>,
        scope: ToolbarScope,
        label: String,
        icon_input: String,
        command: String,
        tone: Tone,
        icon_only: bool,
        original_action: Option<ActionSpec>,
    ) -> Result<(), String> {
        let label = label.trim().to_string();
        if label.is_empty() {
            return Err("Label must not be empty".to_string());
        }
        let command = command.trim().to_string();
        let icon: Vec<String> = icon_input
            .split('|')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(2)
            .map(str::to_string)
            .collect();
        let scope_cwd = match scope {
            ToolbarScope::Project => match self.editor_project_index() {
                Some(pi) => Some(self.projects[pi].path.clone()),
                None => {
                    return Err(
                        "No project is active for the Action Bar — open or select a project first"
                            .to_string(),
                    );
                }
            },
            ToolbarScope::Global => None,
        };
        let description_text = command.clone();
        let action = match original_action {
            Some(ActionSpec::RunCommand {
                title: _,
                command: _,
                cwd,
                worktree,
                activate,
            }) => {
                if command.is_empty() {
                    return Err("Command must not be empty".to_string());
                }
                ActionSpec::RunCommand {
                    title: label.clone(),
                    command,
                    cwd: match scope {
                        ToolbarScope::Global => cwd,
                        ToolbarScope::Project => cwd.or_else(|| scope_cwd.clone()),
                    },
                    worktree,
                    activate,
                }
            }
            Some(ActionSpec::TerminalInput { submit, .. }) => {
                if command.is_empty() {
                    return Err("Text must not be empty".to_string());
                }
                ActionSpec::TerminalInput {
                    text: command,
                    submit,
                }
            }
            Some(ActionSpec::OpenTab {
                title,
                agent,
                command: _,
                cwd,
            }) => ActionSpec::OpenTab {
                title,
                agent,
                command: if command.is_empty() {
                    None
                } else {
                    Some(command)
                },
                cwd,
            },
            Some(ActionSpec::AgentTask {
                title,
                prompt: _,
                agent,
                cwd,
                worktree,
                base,
                activate,
            }) => {
                if command.is_empty() {
                    return Err("Prompt must not be empty".to_string());
                }
                ActionSpec::AgentTask {
                    title,
                    prompt: command,
                    agent,
                    cwd,
                    worktree,
                    base,
                    activate,
                }
            }
            Some(ActionSpec::Notify { message: _, level }) => {
                if command.is_empty() {
                    return Err("Message must not be empty".to_string());
                }
                ActionSpec::Notify {
                    message: command,
                    level,
                }
            }
            Some(ActionSpec::SelectTab { tab: _ }) => {
                if command.is_empty() {
                    return Err("Tab reference must not be empty".to_string());
                }
                ActionSpec::SelectTab { tab: command }
            }
            Some(ActionSpec::PermissionRespond {
                request_id,
                decision,
            }) => ActionSpec::PermissionRespond {
                request_id,
                decision,
            },
            Some(ActionSpec::OpenDialog { dialog_id: _ }) => {
                if command.is_empty() {
                    return Err("Dialog id must not be empty".to_string());
                }
                ActionSpec::OpenDialog { dialog_id: command }
            }
            None => {
                if command.is_empty() {
                    return Err("Command must not be empty".to_string());
                }
                ActionSpec::RunCommand {
                    title: label.clone(),
                    command: command.clone(),
                    // Global buttons stay portable across workspaces.
                    cwd: scope_cwd.clone(),
                    worktree: false,
                    activate: true,
                }
            }
        };
        let button = ToolbarButton {
            id: editing_id.unwrap_or_default(),
            label,
            icon,
            description: Some(description_text),
            tone,
            icon_only,
            action,
        };
        button.validate()?;
        button.action.validate()?;
        self.cmd_toolbar_upsert_button(scope, scope_cwd.as_deref(), button)
            .map_err(|e| e.0)?;
        Ok(())
    }

    pub fn invoke_toolbar_button(&mut self, scope: ToolbarScope, id: &str) {
        let btn = match scope {
            ToolbarScope::Global => self.global_toolbar.iter().find(|b| b.id == id).cloned(),
            ToolbarScope::Project => self.toolbar_project_index().and_then(|pi| {
                self.projects[pi]
                    .toolbar
                    .iter()
                    .find(|b| b.id == id)
                    .cloned()
            }),
        };
        let Some(btn) = btn else {
            self.toast(format!("Action button '{id}' not found"), Tone::Warning);
            return;
        };
        let mut action = btn.action.clone();
        // Ensure relative RunCommand/OpenTab/AgentTask actions default to the
        // active project dir (or explicitly selected Action Bar project).
        let active_dir = match scope {
            ToolbarScope::Project => self
                .toolbar_project_index()
                .map(|pi| PathBuf::from(&self.projects[pi].path))
                .unwrap_or_else(|| self.active_workspace_dir()),
            ToolbarScope::Global => self.active_workspace_dir(),
        }
        .to_string_lossy()
        .into_owned();
        match &mut action {
            ActionSpec::RunCommand { cwd, .. }
            | ActionSpec::OpenTab { cwd, .. }
            | ActionSpec::AgentTask { cwd, .. }
                if cwd.is_none() =>
            {
                *cwd = Some(active_dir);
            }
            _ => {}
        }
        let owning_tab = self.active;
        match self.prepare_action(owning_tab, action) {
            Ok(crate::app::PreparedAction::Done(_)) => {}
            Ok(crate::app::PreparedAction::Deferred(cmd)) => {
                self.pending_commands.push(cmd);
            }
            Err(err) => self.toast(err.to_string(), Tone::Danger),
        }
    }

    // ------------------------------------------------------------------
    // MCP Command Handlers for Action Ribbon
    // ------------------------------------------------------------------

    pub fn cmd_toolbar_get(
        &self,
        scope: Option<&str>,
        cwd: Option<&str>,
    ) -> Result<Value, konsol_core::CommandError> {
        let target_dir = cwd
            .map(|s| canonical_path_string(Path::new(s)))
            .unwrap_or_else(|| canonical_path_string(&self.active_workspace_dir()));
        let proj = self.projects.iter().find(|p| p.path == target_dir);
        let proj_buttons: Vec<&ToolbarButton> =
            proj.map(|p| p.toolbar.iter().collect()).unwrap_or_default();
        let include_global = !matches!(scope, Some("project"));
        let include_project = !matches!(scope, Some("global"));
        let multiline = (include_global && self.global_toolbar.iter().any(|b| b.is_multiline()))
            || (include_project && proj_buttons.iter().any(|b| b.is_multiline()));
        let total = (if include_global {
            self.global_toolbar.len()
        } else {
            0
        }) + (if include_project {
            proj_buttons.len()
        } else {
            0
        });
        let layout_mode = if total == 0 {
            "empty"
        } else if multiline {
            "multi_line_tui"
        } else {
            "single_line"
        };
        Ok(json!({
            "layout_mode": layout_mode,
            "active_cwd": target_dir,
            "project": proj.map(|p| json!({"id": p.id, "name": p.name, "path": p.path})),
            "global": if include_global { json!(self.global_toolbar) } else { json!([]) },
            "project_buttons": if include_project { json!(proj_buttons) } else { json!([]) },
        }))
    }

    pub fn cmd_toolbar_upsert_button(
        &mut self,
        scope: ToolbarScope,
        cwd: Option<&str>,
        mut button: ToolbarButton,
    ) -> Result<Value, konsol_core::CommandError> {
        for line in &mut button.icon {
            *line = konsol_core::resolve_toolbar_icon(line).to_string();
        }
        button.validate().map_err(konsol_core::CommandError::new)?;
        button
            .action
            .validate()
            .map_err(konsol_core::CommandError::new)?;
        if button.id.trim().is_empty() {
            button.id = self.next_id("tb");
        }
        let btn_id = button.id.clone();
        match scope {
            ToolbarScope::Global => {
                if let Some(pos) = self.global_toolbar.iter().position(|b| b.id == btn_id) {
                    self.global_toolbar[pos] = button.clone();
                } else {
                    self.global_toolbar.push(button.clone());
                }
                if let Some(store) = &self.store {
                    let _ = store.save_global_toolbar(&self.global_toolbar);
                }
            }
            ToolbarScope::Project => {
                let target_path = cwd
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.active_workspace_dir());
                let pid = self.ensure_project_for_path(&target_path, false);
                if let Some(proj) = self.projects.iter_mut().find(|p| p.id == pid) {
                    if let Some(pos) = proj.toolbar.iter().position(|b| b.id == btn_id) {
                        proj.toolbar[pos] = button.clone();
                    } else {
                        proj.toolbar.push(button.clone());
                    }
                    let snap = proj.clone();
                    if let Some(store) = &self.store {
                        let _ = store.save_project(&snap);
                    }
                }
            }
        }
        self.toast(
            format!(
                "Action button '{}' saved ({})",
                button.label,
                scope.as_str()
            ),
            Tone::Success,
        );
        self.needs_draw = true;
        Ok(json!({
            "ok": true,
            "scope": scope.as_str(),
            "button": button,
        }))
    }

    pub fn cmd_toolbar_remove_button(
        &mut self,
        scope: ToolbarScope,
        cwd: Option<&str>,
        id: &str,
    ) -> Result<Value, konsol_core::CommandError> {
        let removed = match scope {
            ToolbarScope::Global => {
                let before = self.global_toolbar.len();
                self.global_toolbar.retain(|b| b.id != id);
                let did = self.global_toolbar.len() < before;
                if did && let Some(store) = &self.store {
                    let _ = store.save_global_toolbar(&self.global_toolbar);
                }
                did
            }
            ToolbarScope::Project => {
                let target_dir = cwd
                    .map(|s| canonical_path_string(Path::new(s)))
                    .unwrap_or_else(|| canonical_path_string(&self.active_workspace_dir()));
                if let Some(proj) = self.projects.iter_mut().find(|p| p.path == target_dir) {
                    let before = proj.toolbar.len();
                    proj.toolbar.retain(|b| b.id != id);
                    let did = proj.toolbar.len() < before;
                    if did {
                        let snap = proj.clone();
                        if let Some(store) = &self.store {
                            let _ = store.save_project(&snap);
                        }
                    }
                    did
                } else {
                    false
                }
            }
        };
        if !removed {
            return Err(konsol_core::CommandError::new(format!(
                "toolbar button '{id}' not found in {} scope",
                scope.as_str()
            )));
        }
        self.toast(format!("Removed action button '{id}'"), Tone::Info);
        self.needs_draw = true;
        Ok(json!({ "ok": true, "removed": id, "scope": scope.as_str() }))
    }
}
