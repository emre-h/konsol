//! Dedicated per-Orchestration workspace controller: roster management, live
//! statistics, Task & Role (preset + custom), Model & Effort selection, and
//! launching/stopping member agents.

use std::collections::HashSet;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use konsol_core::{
    AgentAssignment, AgentColor, AgentMessage, AppCommand, EffortLevel, Focus, Orchestration,
    OrchestrationAgent, OrchestrationBinding, OrchestrationMode, OrchestrationRunRecord,
    RuntimeKind, SendMode, TaskSpec, TaskStatus, Tone, clamp_text, display_path,
};
use konsol_ui::model::{
    CommsAgentSummary, CommsFilter, CommsMessageView, DelegatedTaskView, NavOrch, NavOrchAgent,
    OrchestrationAgentCard, OrchestrationStats, OrchestrationTab, OrchestrationView,
};
use serde_json::json;

use crate::app::{App, AppSignal, DeleteTarget, Overlay, RenameTarget, clock_now};
use crate::text_input;

impl App {
    pub fn open_new_orchestration_dialog(&mut self) {
        self.overlay = Some(Overlay::NewOrchestration {
            step: 0,
            name: String::new(),
            name_cursor: 0,
            goal: String::new(),
            goal_cursor: 0,
            error: None,
        });
    }

    pub fn create_orchestration(&mut self, name: String, goal: Option<String>) -> String {
        let id = self.next_id("orch");
        let raw_cwd = self.active_workspace_dir();
        let cwd = std::fs::canonicalize(&raw_cwd).unwrap_or(raw_cwd);
        let cwd_str = cwd.to_string_lossy().into_owned();
        self.ensure_project_for_path(&cwd, true);
        let orch = Orchestration {
            id: id.clone(),
            name: name.clone(),
            goal: goal.filter(|g| !g.trim().is_empty()),
            run_number: 1,
            backlog: Vec::new(),
            run_history: Vec::new(),
            cwd: cwd_str.clone(),
            created_at: clock_now(),
            created_epoch_secs: chrono::Utc::now().timestamp(),
            agents: Vec::new(),
            mode: OrchestrationMode::default(),
        };
        self.orchestrations.push(orch);
        self.active_project = None;
        self.editor.front = false;
        self.active_orchestration = Some(id.clone());
        self.orch_selected_agent.insert(id.clone(), 0);
        self.orch_scroll.insert(id.clone(), 0);
        self.focus = Focus::Center;
        self.log_activity(
            "orchestration",
            format!("Created orchestration '{name}' ({})", display_path(&cwd)),
            Tone::Accent,
            None,
            None,
        );
        self.persist_state_now(
            Some("orchestration_created"),
            Some(json!({"id": id, "name": name, "cwd": cwd_str})),
        );
        id
    }

    /// Reconcile orchestration member `task_id` / `tab_id` links against live
    /// `self.tasks` and `self.tabs` (clears stale links after restart/close).
    pub fn reconcile_orchestrations(&mut self) {
        let open_tabs: std::collections::HashSet<String> =
            self.tabs.iter().map(|t| t.id.clone()).collect();
        let task_tabs: std::collections::HashMap<String, Option<String>> = self
            .tasks
            .iter()
            .map(|t| (t.id.clone(), t.tab_id.clone()))
            .collect();
        for orch in &mut self.orchestrations {
            for member in &mut orch.agents {
                if let Some(tab_id) = &member.tab_id
                    && !open_tabs.contains(tab_id)
                {
                    member.tab_id = None;
                }
                if let Some(task_id) = &member.task_id {
                    if let Some(live_tab) = task_tabs.get(task_id) {
                        if member.tab_id.is_none()
                            && let Some(tid) = live_tab
                            && open_tabs.contains(tid)
                        {
                            member.tab_id = Some(tid.clone());
                        }
                    } else {
                        member.task_id = None;
                        member.tab_id = None;
                    }
                }
            }
        }
    }

    pub fn open_rename_orchestration(&mut self, orch_id: &str) {
        if let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) {
            let value = orch.name.clone();
            let cursor = value.chars().count();
            self.overlay = Some(Overlay::Rename {
                target: RenameTarget::Orchestration(orch.id.clone()),
                value,
                cursor,
            });
        }
    }

    pub fn rename_orchestration(
        &mut self,
        orch_id: &str,
        new_name: &str,
    ) -> Result<(), konsol_core::CommandError> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(konsol_core::CommandError::new(
                "orchestration name must not be empty",
            ));
        }
        if trimmed.chars().count() > 80 {
            return Err(konsol_core::CommandError::new(
                "orchestration name is too long (max 80 characters)",
            ));
        }
        let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) else {
            return Err(konsol_core::CommandError::new("orchestration not found"));
        };
        let old_name = orch.name.clone();
        orch.name = trimmed.to_string();
        self.log_activity(
            "orchestration",
            format!("Renamed orchestration '{old_name}' -> '{trimmed}'"),
            Tone::Info,
            None,
            None,
        );
        self.toast(format!("Renamed orchestration to '{trimmed}'"), Tone::Info);
        self.persist_state_now(
            Some("orchestration_renamed"),
            Some(json!({"id": orch_id, "name": trimmed})),
        );
        Ok(())
    }

    /// Switch the room's work style (Parallel <-> Lead-driven).
    pub fn set_orch_mode(&mut self, orch_id: &str, mode: OrchestrationMode) {
        let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) else {
            return;
        };
        if orch.mode == mode {
            return;
        }
        orch.mode = mode;
        let name = orch.name.clone();
        let has_lead = orch.agents.iter().any(|a| a.assignment.is_lead_like());
        self.orch_scroll.insert(orch_id.to_string(), 0);
        self.log_activity(
            "orchestration",
            format!("Work style for '{name}' set to {}", mode.label()),
            Tone::Info,
            None,
            None,
        );
        if mode == OrchestrationMode::LeadDriven {
            if has_lead {
                self.toast(
                    format!(
                        "Work style: {} — Start launches the Lead agent",
                        mode.label()
                    ),
                    Tone::Info,
                );
            } else {
                self.toast(
                    "Lead-driven: add an agent (first agent becomes Lead) or set an agent's role to Lead / Manager",
                    Tone::Warning,
                );
            }
        } else {
            self.toast(format!("Work style: {}", mode.label()), Tone::Info);
        }
        self.persist_state_now(
            Some("orchestration_mode_updated"),
            Some(json!({"orch_id": orch_id, "mode": mode.as_str()})),
        );
    }

    pub fn cycle_orch_mode(&mut self, orch_id: &str) {
        let Some(current) = self
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .map(|o| o.mode)
        else {
            return;
        };
        self.set_orch_mode(orch_id, current.next());
    }

    /// Open a dynamically delegated task's tab (clicked from the Orchestration
    /// overview or Comms view) and leave the room screen for its live chat.
    pub fn open_orch_task_tab(&mut self, task_id: &str) {
        let Some(task) = self.tasks.iter().find(|t| t.id == task_id).cloned() else {
            self.toast("That delegated task no longer exists", Tone::Warning);
            return;
        };
        let Some(tab_id) = task.tab_id else {
            self.toast(
                format!(
                    "Task '{}' has no open tab (it may have finished and closed)",
                    task.title
                ),
                Tone::Warning,
            );
            return;
        };
        let Some(ti) = self.tabs.iter().position(|t| t.id == tab_id) else {
            self.toast(
                format!("Tab for '{}' is no longer open", task.title),
                Tone::Warning,
            );
            return;
        };
        self.select_tab(ti);
        self.focus = Focus::Center;
    }

    /// All task ids in a room's closure: roster members' current tasks, tasks
    /// historically bound to the room, and every descendant (delegate_task
    /// children, grandchildren, ...). Returns (task_id, depth below room root).
    pub fn room_task_closure(&self, orch_id: &str) -> Vec<(String, usize)> {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return Vec::new();
        };
        let mut out: Vec<(String, usize)> = Vec::new();
        let mut queue: std::collections::VecDeque<(String, usize)> =
            std::collections::VecDeque::new();
        let mut seen: HashSet<String> = HashSet::new();
        for member in &orch.agents {
            if let Some(tid) = member.task_id.as_deref()
                && self.tasks.iter().any(|t| t.id == tid)
                && seen.insert(tid.to_string())
            {
                queue.push_back((tid.to_string(), 0));
            }
        }
        // Only current roster tasks and their descendants (delegate_task
        // children/grandchildren) belong to the room. Historical tasks from a
        // relaunched/removed roster member keep their old orchestration binding
        // but must not reappear as ghost delegated tasks.
        while let Some((tid, depth)) = queue.pop_front() {
            out.push((tid.clone(), depth));
            for child in &self.tasks {
                if child.parent_id.as_deref() == Some(tid.as_str()) && seen.insert(child.id.clone())
                {
                    queue.push_back((child.id.clone(), depth + 1));
                }
            }
        }
        out
    }

    /// Tasks in the room closure that are not current roster members (i.e.
    /// dynamically delegated children / grandchildren / historical tasks).
    fn dynamic_room_tasks(&self, orch_id: &str) -> Vec<(String, usize)> {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return Vec::new();
        };
        let roster: HashSet<&str> = orch
            .agents
            .iter()
            .filter_map(|m| m.task_id.as_deref())
            .collect();
        self.room_task_closure(orch_id)
            .into_iter()
            .filter(|(tid, _)| !roster.contains(tid.as_str()))
            .collect()
    }

    fn comms_target_count(&self, orch_id: &str) -> usize {
        let roster = self
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .map(|o| o.agents.len())
            .unwrap_or(0);
        1 + roster + self.dynamic_room_tasks(orch_id).len()
    }

    /// Composer target index of the room's lead agent, if it has one.
    pub(crate) fn comms_lead_target(&self, orch_id: &str) -> Option<usize> {
        self.orchestrations
            .iter()
            .find(|o| o.id == orch_id)?
            .agents
            .iter()
            .position(|a| a.assignment.is_lead_like())
            .map(|i| i + 1)
    }

    /// Who the composer writes to: what the user picked for this room, else
    /// the lead agent, else everyone.
    pub(crate) fn comms_target(&self, orch_id: &str) -> usize {
        self.orch_comms_target
            .get(orch_id)
            .copied()
            .or_else(|| self.comms_lead_target(orch_id))
            .unwrap_or(0)
    }

    /// Switch the composer between the lead agent and everyone.
    pub fn toggle_orch_comms_lead(&mut self, orch_id: &str) {
        let Some(lead) = self.comms_lead_target(orch_id) else {
            self.toast("This room has no lead agent", Tone::Muted);
            return;
        };
        let next = if self.comms_target(orch_id) == lead {
            0
        } else {
            lead
        };
        self.orch_comms_target.insert(orch_id.to_string(), next);
    }

    pub(crate) fn comms_target_label(&self, orch_id: &str, target_idx: usize) -> String {
        if target_idx == 0 {
            return "* All agents (broadcast)".to_string();
        }
        let roster = self
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .map(|o| o.agents.len())
            .unwrap_or(0);
        if target_idx <= roster {
            return self
                .orchestrations
                .iter()
                .find(|o| o.id == orch_id)
                .and_then(|o| o.agents.get(target_idx - 1))
                .map(|m| format!("{} · {}", m.agent, m.assignment.title()))
                .unwrap_or_else(|| "* All agents (broadcast)".to_string());
        }
        let dynamic = self.dynamic_room_tasks(orch_id);
        match dynamic.get(target_idx - roster - 1) {
            Some((tid, _)) => self
                .tasks
                .iter()
                .find(|t| &t.id == tid)
                .map(|t| {
                    let agent = t.agent.clone().unwrap_or_else(|| "task".to_string());
                    format!("{agent} · {}", t.title)
                })
                .unwrap_or_else(|| "* All agents (broadcast)".to_string()),
            None => "* All agents (broadcast)".to_string(),
        }
    }

    pub fn request_delete_orchestration(&mut self, orch_id: &str) {
        if self.orchestrations.iter().any(|o| o.id == orch_id) {
            self.overlay = Some(Overlay::ConfirmDeleteOrchestration {
                target: DeleteTarget::Orchestration(orch_id.to_string()),
                confirm_input: String::new(),
                confirm_input_cursor: 0,
                error: None,
            });
        }
    }

    pub fn request_delete_legacy_task(&mut self, task_id: &str) {
        if self.tasks.iter().any(|t| t.id == task_id) {
            self.overlay = Some(Overlay::ConfirmDeleteOrchestration {
                target: DeleteTarget::LegacyTask(task_id.to_string()),
                confirm_input: String::new(),
                confirm_input_cursor: 0,
                error: None,
            });
        }
    }

    /// Remove a legacy/broken standalone task entry from Konsol state.
    /// NEVER touches files on disk.
    pub fn delete_legacy_task(&mut self, task_id: &str) {
        let Some(pos) = self.tasks.iter().position(|t| t.id == task_id) else {
            return;
        };
        let removed = self.tasks.remove(pos);
        if let Some(tab_id) = removed.tab_id
            && let Some(ti) = self.tabs.iter().position(|t| t.id == tab_id)
        {
            let _ = self.close_tab(ti);
        }
        self.log_activity(
            "task",
            format!("Removed legacy task '{}' from Konsol", removed.title),
            Tone::Warning,
            None,
            None,
        );
        self.toast(
            format!(
                "Removed '{}' from Konsol (project folder untouched)",
                removed.title
            ),
            Tone::Info,
        );
        self.persist_state_now(
            Some("legacy_task_deleted"),
            Some(json!({"task_id": task_id, "title": removed.title})),
        );
    }

    /// Remove an orchestration from Konsol UI & `~/.konsol/orchestrations/<id>.json`.
    /// NEVER deletes the user's project workspace directory or files on disk.
    pub fn delete_orchestration(&mut self, orch_id: &str) {
        let Some(pos) = self.orchestrations.iter().position(|o| o.id == orch_id) else {
            return;
        };
        let removed = self.orchestrations.remove(pos);
        // Stop any running member agent tasks and close their tabs.
        for member in &removed.agents {
            if let Some(tid) = &member.task_id {
                self.pending_commands.push(AppCommand::TaskCancel {
                    task: tid.clone(),
                    close_tab: true,
                    cascade: true,
                });
            }
        }
        // Clean up per-orchestration UI state maps.
        self.orch_selected_agent.remove(orch_id);
        self.orch_selected_field.remove(orch_id);
        self.orch_tab.remove(orch_id);
        self.orch_comms_target.remove(orch_id);
        self.orch_comms_input.remove(orch_id);
        self.orch_comms_cursor.remove(orch_id);
        self.orch_comms_composing.remove(orch_id);
        self.orch_comms_filter.remove(orch_id);
        self.orch_scroll.remove(orch_id);

        if self.active_orchestration.as_deref() == Some(orch_id) {
            self.active_orchestration = self.orchestrations.first().map(|o| o.id.clone());
        }
        if let Some(store) = &self.store
            && let Err(err) = store.delete_orchestration(orch_id)
        {
            tracing::warn!("failed to remove orchestration file {orch_id}: {err:#}");
        }
        self.log_activity(
            "orchestration",
            format!(
                "Removed orchestration '{}' from Konsol (workspace files untouched)",
                removed.name
            ),
            Tone::Warning,
            None,
            None,
        );
        self.toast(
            format!(
                "Removed '{}' from Konsol (project folder untouched)",
                removed.name
            ),
            Tone::Info,
        );
        // Clean up any queued messages for removed members.
        for member in &removed.agents {
            self.pending_member_messages.remove(&member.id);
        }
        self.persist_state_now(
            Some("orchestration_deleted"),
            Some(json!({"id": orch_id, "name": removed.name})),
        );
    }

    pub fn select_orchestration(&mut self, orch_id: &str) {
        if self.orchestrations.iter().any(|o| o.id == orch_id) {
            self.active_project = None;
            self.editor.front = false;
            self.active_orchestration = Some(orch_id.to_string());
            self.toolbar_general = false;
            self.toolbar_scope_project = None;
            self.focus = Focus::Center;
        }
    }

    pub fn open_orch_add_agent(&mut self, orch_id: &str) {
        let agents = self.orchestration_agents();
        if agents.is_empty() {
            self.toast("No agent presets configured", Tone::Warning);
            return;
        }
        self.overlay = Some(Overlay::OrchAddAgent {
            orch_id: orch_id.to_string(),
            selected: 0,
            agents,
        });
    }

    pub fn add_agent_to_orchestration(
        &mut self,
        orch_id: &str,
        agent_name: &str,
    ) -> Option<String> {
        let idx = self.orchestrations.iter().position(|o| o.id == orch_id)?;
        let existing_count = self.orchestrations[idx].agents.len();
        let in_git = self.in_git_repo(Path::new(&self.orchestrations[idx].cwd));
        // Cycle sensible default roles as the user adds agents (Implementation -> Research -> Review -> Test -> Planning).
        // In Lead-driven rooms the first agent added becomes the Lead; the rest are optional specialists.
        let mode = self.orchestrations[idx].mode;
        let has_lead = self.orchestrations[idx]
            .agents
            .iter()
            .any(|a| a.assignment.is_lead_like());
        let default_assignment = if mode == OrchestrationMode::LeadDriven {
            if !has_lead {
                AgentAssignment::Lead
            } else {
                match existing_count.saturating_sub(1) % 5 {
                    0 => AgentAssignment::Implementation,
                    1 => AgentAssignment::Research,
                    2 => AgentAssignment::Review,
                    3 => AgentAssignment::Test,
                    _ => AgentAssignment::Planning,
                }
            }
        } else {
            match existing_count % 5 {
                0 => AgentAssignment::Implementation,
                1 => AgentAssignment::Research,
                2 => AgentAssignment::Review,
                3 => AgentAssignment::Test,
                _ => AgentAssignment::Planning,
            }
        };
        let worktree = in_git && default_assignment.default_worktree();
        let agent_id = self.next_id("oa");
        let member = OrchestrationAgent {
            id: agent_id.clone(),
            agent: agent_name.to_string(),
            assignment: default_assignment,
            model: None,
            effort: EffortLevel::Default,
            worktree,
            runtime: RuntimeKind::Pty,
            color: AgentColor::default_for_agent(agent_name),
            task_id: None,
            tab_id: None,
            added_at: clock_now(),
        };
        self.orchestrations[idx].agents.push(member);
        let new_sel = self.orchestrations[idx].agents.len().saturating_sub(1);
        self.orch_selected_agent
            .insert(orch_id.to_string(), new_sel);
        let orch_name = self.orchestrations[idx].name.clone();
        self.log_activity(
            "orchestration",
            format!("Added '{agent_name}' to '{orch_name}'"),
            Tone::Info,
            None,
            None,
        );
        self.persist_state_now(
            Some("orchestration_agent_added"),
            Some(json!({"orch_id": orch_id, "agent_id": agent_id, "agent": agent_name})),
        );
        Some(agent_id)
    }

    pub fn open_orch_role_picker(&mut self, orch_id: &str, agent_id: &str) {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return;
        };
        let Some(member) = orch.agents.iter().find(|a| a.id == agent_id) else {
            return;
        };
        let (selected, custom_title, custom_instructions) = match &member.assignment {
            AgentAssignment::Lead => (0, String::new(), String::new()),
            AgentAssignment::Implementation => (1, String::new(), String::new()),
            AgentAssignment::Research => (2, String::new(), String::new()),
            AgentAssignment::Planning => (3, String::new(), String::new()),
            AgentAssignment::Test => (4, String::new(), String::new()),
            AgentAssignment::Review => (5, String::new(), String::new()),
            AgentAssignment::Custom {
                title,
                instructions,
            } => (6, title.clone(), instructions.clone()),
        };
        let custom_title_cursor = custom_title.chars().count();
        let custom_instructions_cursor = custom_instructions.chars().count();
        self.overlay = Some(Overlay::OrchRolePicker {
            orch_id: orch_id.to_string(),
            agent_id: agent_id.to_string(),
            selected,
            custom_mode: false,
            custom_field: 0,
            custom_title,
            custom_title_cursor,
            custom_instructions,
            custom_instructions_cursor,
            error: None,
        });
    }

    pub fn apply_orch_role(&mut self, orch_id: &str, agent_id: &str, assignment: AgentAssignment) {
        let Some(oidx) = self.orchestrations.iter().position(|o| o.id == orch_id) else {
            return;
        };
        let in_git = self.in_git_repo(Path::new(&self.orchestrations[oidx].cwd));
        let Some(member) = self.orchestrations[oidx]
            .agents
            .iter_mut()
            .find(|a| a.id == agent_id)
        else {
            return;
        };
        let role_title = assignment.title().to_string();
        let agent_name = member.agent.clone();
        let started = member.task_id.is_some();
        if !started {
            member.worktree = in_git && assignment.default_worktree();
        }
        member.assignment = assignment.clone();
        let maybe_task_id = member.task_id.clone();

        if let Some(tid) = maybe_task_id {
            let mut is_active_task = false;
            if let Some(task) = self.tasks.iter_mut().find(|t| t.id == tid) {
                task.role = Some(assignment.to_task_role());
                task.note = Some(format!("Role: {role_title}"));
                task.updated_at = clock_now();
                is_active_task = !task.status.is_terminal();
            }
            // Only notify still-active agents of updated role instructions.
            if is_active_task {
                let update_msg = format!(
                    "[konsol] Your assigned Task & Role was updated to: {role_title}.\n{}",
                    assignment.instructions()
                );
                self.pending_commands.push(AppCommand::TaskSend {
                    task: tid,
                    text: update_msg,
                    submit: true,
                    mode: konsol_core::SendMode::Auto,
                });
            }
        }
        self.toast(
            format!("{agent_name} → Task & Role: {role_title}"),
            Tone::Info,
        );
        self.persist_state_now(
            Some("orchestration_role_updated"),
            Some(json!({"orch_id": orch_id, "agent_id": agent_id, "role": role_title})),
        );
    }

    /// Kick off non-blocking background model discovery for the main configured
    /// coding-agent presets so the Model picker opens with live models already cached.
    pub fn prewarm_models(&mut self) {
        let agents = self.orchestration_agents();
        for agent in agents {
            self.trigger_model_discovery(&agent, false);
        }
    }

    /// Spawn a background task to dynamically discover live models for `agent_name`
    /// (`opencode models`, `~/.codex/models_cache.json`, `agy models`, Claude aliases + settings).
    pub fn trigger_model_discovery(&mut self, agent_name: &str, force: bool) {
        if !force && self.discovered_models.contains_key(agent_name) {
            return;
        }
        if !self.discovering_models.insert(agent_name.to_string()) {
            return;
        }
        let configured_cmd = self
            .cfg
            .agents
            .get(agent_name)
            .map(|p| p.command.clone())
            .unwrap_or_else(|| agent_name.to_string());
        let resolved_cmd = self.resolve_agent_command(agent_name, &configured_cmd);
        let agent = agent_name.to_string();
        let signal_tx = self.signal_tx.clone();
        tokio::spawn(async move {
            let discovered = crate::models::discover_models(&agent, &resolved_cmd).await;
            let _ = signal_tx.send(AppSignal::ModelsDiscovered {
                agent,
                models: discovered.models,
                source: discovered.source,
            });
        });
    }

    /// Assemble the current model list for an agent (`default` + live discovered
    /// or config/fallback models + current custom value if set).
    pub fn models_for_agent(
        &self,
        agent_name: &str,
        current: Option<&str>,
    ) -> (Vec<String>, String) {
        let mut models = vec!["default".to_string()];
        let source = if let Some((live, src)) = self.discovered_models.get(agent_name) {
            for m in live {
                if !models.contains(m) {
                    models.push(m.clone());
                }
            }
            src.clone()
        } else {
            let configured = self
                .cfg
                .agents
                .get(agent_name)
                .map(|p| p.models.as_slice())
                .unwrap_or(&[]);
            let fallback: Vec<String> = if configured.is_empty() {
                crate::config::default_models_for_agent(agent_name)
            } else {
                configured.to_vec()
            };
            for m in fallback {
                if !models.contains(&m) {
                    models.push(m);
                }
            }
            "defaults (loading live…)".to_string()
        };
        if let Some(cur) = current
            && !cur.trim().is_empty()
            && !models.iter().any(|x| x == cur)
        {
            models.push(cur.to_string());
        }
        (models, source)
    }

    pub fn open_orch_model_picker(&mut self, orch_id: &str, agent_id: &str) {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return;
        };
        let Some(member) = orch.agents.iter().find(|a| a.id == agent_id) else {
            return;
        };
        let agent_name = member.agent.clone();
        let cur_model = member.model.clone();
        let needs_fetch = !self.discovered_models.contains_key(&agent_name);
        if needs_fetch {
            self.trigger_model_discovery(&agent_name, false);
        }
        let (models, source) = self.models_for_agent(&agent_name, cur_model.as_deref());
        let selected = cur_model
            .as_deref()
            .and_then(|m| models.iter().position(|x| x == m))
            .unwrap_or(0);
        let custom_value = cur_model.unwrap_or_default();
        let loading = self.discovering_models.contains(&agent_name);
        let custom_value_cursor = custom_value.chars().count();
        self.overlay = Some(Overlay::OrchModelPicker {
            orch_id: orch_id.to_string(),
            agent_id: agent_id.to_string(),
            agent_name,
            selected,
            models,
            filter: String::new(),
            filter_cursor: 0,
            source,
            loading,
            custom_mode: false,
            custom_value,
            custom_value_cursor,
        });
    }

    pub fn apply_orch_model(&mut self, orch_id: &str, agent_id: &str, model: Option<String>) {
        let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) else {
            return;
        };
        let Some(member) = orch.agents.iter_mut().find(|a| a.id == agent_id) else {
            return;
        };
        let cleaned = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty() && m != "default");
        let label = cleaned.clone().unwrap_or_else(|| "default".to_string());
        let agent_name = member.agent.clone();
        member.model = cleaned;
        self.toast(format!("{agent_name} → Model: {label}"), Tone::Info);
        self.persist_state_now(
            Some("orchestration_model_updated"),
            Some(json!({"orch_id": orch_id, "agent_id": agent_id, "model": label})),
        );
    }

    pub fn open_orch_effort_picker(&mut self, orch_id: &str, agent_id: &str) {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return;
        };
        let Some(member) = orch.agents.iter().find(|a| a.id == agent_id) else {
            return;
        };
        let selected = EffortLevel::ALL
            .iter()
            .position(|e| *e == member.effort)
            .unwrap_or(0);
        self.overlay = Some(Overlay::OrchEffortPicker {
            orch_id: orch_id.to_string(),
            agent_id: agent_id.to_string(),
            selected,
        });
    }

    pub fn apply_orch_effort(&mut self, orch_id: &str, agent_id: &str, effort: EffortLevel) {
        let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) else {
            return;
        };
        let Some(member) = orch.agents.iter_mut().find(|a| a.id == agent_id) else {
            return;
        };
        let agent_name = member.agent.clone();
        member.effort = effort;
        self.toast(
            format!("{agent_name} → Effort: {}", effort.label()),
            Tone::Info,
        );
        self.persist_state_now(
            Some("orchestration_effort_updated"),
            Some(json!({"orch_id": orch_id, "agent_id": agent_id, "effort": effort.as_str()})),
        );
    }

    pub fn open_orch_color_picker(&mut self, orch_id: &str, agent_id: &str) {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return;
        };
        let Some(member) = orch.agents.iter().find(|a| a.id == agent_id) else {
            return;
        };
        let effective = member.color.resolve_for(&member.agent);
        let selected = AgentColor::ALL
            .iter()
            .position(|c| *c == effective)
            .unwrap_or(AgentColor::ALL.len());
        self.overlay = Some(Overlay::OrchColorPicker {
            orch_id: orch_id.to_string(),
            agent_id: agent_id.to_string(),
            selected,
        });
    }

    pub fn apply_orch_color(&mut self, orch_id: &str, agent_id: &str, color: AgentColor) {
        let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) else {
            return;
        };
        let Some(member) = orch.agents.iter_mut().find(|a| a.id == agent_id) else {
            return;
        };
        let agent_name = member.agent.clone();
        member.color = color;
        let shown = match color {
            AgentColor::Custom(r, g, b) => format!("#{r:02X}{g:02X}{b:02X}"),
            _ => color.label().to_string(),
        };
        self.toast(format!("{agent_name} → Color: {shown}"), Tone::Info);
        self.persist_state_now(
            Some("orchestration_color_updated"),
            Some(json!({"orch_id": orch_id, "agent_id": agent_id, "color": color.as_str()})),
        );
    }

    pub fn toggle_orch_runtime(&mut self, orch_id: &str, agent_id: &str) {
        let Some(oidx) = self.orchestrations.iter().position(|o| o.id == orch_id) else {
            return;
        };
        let Some(aidx) = self.orchestrations[oidx]
            .agents
            .iter()
            .position(|a| a.id == agent_id)
        else {
            return;
        };
        let tab_alive = self.orchestrations[oidx].agents[aidx]
            .tab_id
            .as_deref()
            .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
            .is_some_and(|t| t.terminal.is_alive());
        if tab_alive {
            self.toast(
                "Runtime (PTY/ACP) can only be changed while the agent is stopped",
                Tone::Warning,
            );
            return;
        }
        let agent_name = self.orchestrations[oidx].agents[aidx].agent.clone();
        let acp_cmd = self
            .cfg
            .agents
            .get(&agent_name)
            .and_then(|p| p.acp_command.as_deref())
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        let next = match self.orchestrations[oidx].agents[aidx].runtime {
            RuntimeKind::Pty => {
                if acp_cmd.is_some() {
                    RuntimeKind::Acp
                } else {
                    self.toast(
                        format!("{agent_name} has no ACP adapter configured; staying on PTY"),
                        Tone::Warning,
                    );
                    return;
                }
            }
            RuntimeKind::Acp => RuntimeKind::Auto,
            RuntimeKind::Auto => RuntimeKind::Pty,
        };
        self.orchestrations[oidx].agents[aidx].runtime = next;
        if next == RuntimeKind::Acp
            && let Some(cmd) = acp_cmd
            && !crate::plugins::binary_on_path(&cmd)
        {
            self.toast(
                format!("{agent_name} → ACP (install '{cmd}' via Plugins · Ctrl+B P)"),
                Tone::Warning,
            );
        } else {
            self.toast(
                format!("{agent_name} → Runtime: {}", next.as_str()),
                Tone::Info,
            );
        }
        self.persist_state_now(None, None);
    }

    pub fn toggle_orch_worktree(&mut self, orch_id: &str, agent_id: &str) {
        let Some(oidx) = self.orchestrations.iter().position(|o| o.id == orch_id) else {
            return;
        };
        if !self.in_git_repo(Path::new(&self.orchestrations[oidx].cwd)) {
            self.toast("Workspace is not a git repository", Tone::Warning);
            return;
        }
        let Some(member) = self.orchestrations[oidx]
            .agents
            .iter_mut()
            .find(|a| a.id == agent_id)
        else {
            return;
        };
        if member.tab_id.is_some() {
            self.toast(
                "Worktree mode can only be toggled before starting the agent",
                Tone::Warning,
            );
            return;
        }
        member.worktree = !member.worktree;
        let state = if member.worktree {
            "isolated"
        } else {
            "shared"
        };
        let name = member.agent.clone();
        self.toast(format!("{name} → Worktree: {state}"), Tone::Info);
        self.persist_state_now(None, None);
    }

    /// Start an orchestration agent (or jump to its tab if already running).
    pub fn start_or_open_orch_agent(&mut self, orch_id: &str, agent_id: &str, activate: bool) {
        let Some(oidx) = self.orchestrations.iter().position(|o| o.id == orch_id) else {
            return;
        };
        let Some(aidx) = self.orchestrations[oidx]
            .agents
            .iter()
            .position(|a| a.id == agent_id)
        else {
            return;
        };

        // If the member's previous task was cancelled/failed (e.g. Stop All),
        // its tab may still be alive but the agent is stopped: close it and
        // relaunch fresh. Otherwise an alive tab is simply opened.
        let member_status = self.orchestrations[oidx].agents[aidx]
            .task_id
            .as_deref()
            .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
            .map(|t| t.status);
        if member_status == Some(TaskStatus::Queued) {
            self.toast(
                "Agent is already queued — it starts when a slot frees up",
                Tone::Info,
            );
            return;
        }
        let restart_stopped = matches!(
            member_status,
            Some(TaskStatus::Cancelled | TaskStatus::Failed)
        );
        if let Some(tab_id) = self.orchestrations[oidx].agents[aidx].tab_id.clone()
            && let Some(ti) = self.tabs.iter().position(|t| t.id == tab_id)
        {
            if self.tabs[ti].terminal.is_alive() && !restart_stopped {
                if activate {
                    self.active_orchestration = None;
                    self.select_tab(ti);
                    self.focus = Focus::Center;
                }
                return;
            }
            let _ = self.close_tab(ti);
            self.orchestrations[oidx].agents[aidx].tab_id = None;
        }

        let orch_name = self.orchestrations[oidx].name.clone();
        let orch_goal = self.orchestrations[oidx].goal.clone();
        let orch_run_number = self.orchestrations[oidx].run_number;
        let orch_prev_summary = self
            .orch_previous_summary
            .get(orch_id)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.orchestrations[oidx]
                    .run_history
                    .last()
                    .map(|r| r.summary.clone())
                    .filter(|s| !s.trim().is_empty())
            });
        let orch_cwd = self.orchestrations[oidx].cwd.clone();
        if !Path::new(&orch_cwd).is_dir() {
            self.toast(
                format!("Workspace directory no longer exists: {orch_cwd}"),
                Tone::Danger,
            );
            return;
        }
        let member = self.orchestrations[oidx].agents[aidx].clone();
        // Continue the member's previous session (ACP `session/load`, or the
        // CLI's resume flag in a terminal) if it belongs to the same agent.
        let resume_session_id = member
            .task_id
            .as_deref()
            .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
            .filter(|t| t.agent.as_deref() == Some(member.agent.as_str()))
            .and_then(|t| t.acp_session_id.clone());

        let mode = self.orchestrations[oidx].mode;
        let is_lead = member.assignment.is_lead_like();
        // Always share the live Team Roster with EVERY orchestration agent so
        // teammates know who else is working alongside them and can communicate
        // directly over Konsol MCP (`message_send` / `message_inbox`).
        let teammates: Vec<String> = self.orchestrations[oidx]
            .agents
            .iter()
            .filter(|other| other.id != member.id)
            .map(|other| {
                let status_part = other
                    .task_id
                    .as_deref()
                    .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
                    .map(|t| format!("status={} task_id={}", t.status.label(), t.id))
                    .unwrap_or_else(|| "status=not_started".to_string());
                let model_part = other.model.as_deref().unwrap_or("default");
                format!(
                    "- {} · Role: {} · model={} · effort={} · worktree={} · {}",
                    other.agent,
                    other.assignment.title(),
                    model_part,
                    other.effort.label(),
                    if other.worktree { "isolated" } else { "shared" },
                    status_part
                )
            })
            .collect();
        let goal_text = orch_goal
            .clone()
            .filter(|g| !g.trim().is_empty())
            .unwrap_or_else(|| {
                "(No goal was set yet — ask the user what outcome they want before delegating.)"
                    .to_string()
            });
        let mut prompt = if mode == OrchestrationMode::LeadDriven && is_lead {
            // Lead-driven prompt: the Lead plans, delegates dynamically
            // with delegate_task, collects results, reviews/tests and integrates.
            let presets = self.orchestration_agents().join(", ");
            let mut p = format!(
                "Orchestration: \"{orch_name}\" (id: {orch_id})\nWork style: Lead-driven (autonomous delegation)\nRun #{orch_run_number}\nTask & Role: Lead / Manager\n\n{}\n\nOrchestration Goal:\n{goal_text}\n\nWorkspace: {orch_cwd}\n\nYou are the Lead agent of this room. You own the goal and coordinate everything through Konsol MCP tools. Split the work, delegate to child agents with `delegate_task`, collect their results, review/test, and integrate.\n\nLead-driven workflow:\n1. Plan: break the goal into independent workstreams. Delegate implementation to child agents instead of writing all code yourself.\n2. Delegate: call `delegate_task` with `title`, `prompt`, `agent` (one of: {presets}), and optionally `worktree: true` (isolated git branch), `role` (explorer|implementer|reviewer|integrator), `model`, `effort`, `runtime`.\n   - `wait: true` blocks until the child finishes (or times out) and returns its result inline.\n   - `wait: false` starts parallel work in the background: you will be woken automatically with the child's result when it finishes, and the result also lands in your `message_inbox`.\n3. Specialists: pick the best provider/model per job with `agent: <preset>`; you may also reuse the room's configured specialists from the Team Roster below. Stopped/not-started roster specialists are not auto-launched — call `orchestration_start_agent` (omit `agent` to start every stopped specialist, or pass an agent id / preset / role title) to bring them up when the work needs them.\n4. Review & test: after implementation children finish, delegate review and/or test jobs to separate child agents (`role: reviewer` / `implementer`), giving them the branch/worktree path to inspect. Check `git_diff {{ \"task\": \"<child-id>\" }}` yourself before integrating.\n5. Integrate: merge verified child branches with `worktree_merge {{ \"task\": \"<child-id>\", \"squash\": false, \"remove_after\": false }}` only after review/tests pass; keep the user's main checkout clean.\n6. Communicate: use `message_send` (to a child task_id, or `to: \"{orch_id}\"` for a room broadcast) and `message_inbox`; use `task_send` with `mode: auto|steer|queue` for follow-ups. The user watches this traffic live in Agent Comms.\n7. Approvals: you cannot approve permission requests yourself — ask the user. Children never exceed your permission level.\n8. Report: use `notify` for milestones and call `task_complete` when the goal is achieved (concise summary, files_changed, verification, risks, followups).",
                member.assignment.instructions()
            );
            if !teammates.is_empty() {
                p.push_str(&format!(
                    "\n\nOrchestration Team Roster (optional specialists):\n{}\nCall them via `delegate_task {{ \"agent\": \"<agent>\", ... }}` or message them by task_id.",
                    teammates.join("\n")
                ));
            } else {
                p.push_str(
                    "\n\nOrchestration Team Roster: (no pre-configured specialists; spawn children directly with `delegate_task`).",
                );
            }
            p
        } else {
            let mut prompt = format!(
                "Orchestration: \"{orch_name}\" (id: {orch_id})\nWork style: {}\nRun #{orch_run_number}\nTask & Role: {}\n\n{}",
                mode.label(),
                member.assignment.title(),
                member.assignment.instructions()
            );
            if let Some(goal) = orch_goal.filter(|g| !g.trim().is_empty()) {
                prompt.push_str(&format!("\n\nOrchestration Goal:\n{goal}"));
            }
            if !teammates.is_empty() {
                prompt.push_str(&format!(
                    "\n\nOrchestration Team Roster:\n{}",
                    teammates.join("\n")
                ));
                if is_lead {
                    prompt.push_str(&format!(
                        "\n\nTeam Coordination (Lead): Use Konsol MCP tools `task_list`, `task_send`, `delegate_task`, `task_wait`, `orchestration_start_agent` (start any stopped/not-started roster teammate), `message_send` (to a teammate's task_id/name or `{orch_id}` for team broadcast with `deliver: true`), `message_inbox`, `git_diff`, and `worktree_merge`."
                    ));
                } else {
                    prompt.push_str(&format!(
                        "\n\nTeam Communication: Share important findings, blockers, or handoffs with teammates via Konsol MCP `message_send {{ \"to\": \"{orch_id}\", \"message\": \"...\", \"deliver\": true }}` (or address a specific teammate by name/role/task_id), check `message_inbox`, and call `task_complete` when done."
                    ));
                }
            } else if is_lead {
                prompt.push_str(&format!(
                    "\n\nTeam Coordination (Lead): Use Konsol MCP tools `task_list`, `task_send`, `delegate_task`, `task_wait`, `orchestration_start_agent` (start any stopped/not-started roster teammate), `message_send` (or `to: \"{orch_id}\"` for room broadcast), `message_inbox`, `git_diff`, and `worktree_merge`."
                ));
            }
            prompt
        };
        if let Some(summary) = orch_prev_summary.as_deref() {
            prompt.push_str(&format!(
                "\n\nPrevious Run Summary (continuity from the previous goal):\n{summary}"
            ));
        }
        let title = format!("{} · {}", member.agent, member.assignment.title());
        let spec = TaskSpec {
            title,
            // A plain shell would execute the instructions as commands.
            prompt: self
                .is_non_shell_agent(Some(&member.agent))
                .then_some(prompt),
            agent: Some(member.agent.clone()),
            command: None,
            cwd: Some(orch_cwd),
            worktree: member.worktree,
            base: None,
            activate: Some(activate),
            parent: Some(orch_id.to_string()),
            role: Some(member.assignment.to_task_role()),
            scope: None,
            depends_on: Vec::new(),
            verify_cmd: None,
            max_verify_retries: None,
            permission_policy: Some(member.assignment.to_task_role().default_permission_policy()),
            runtime: Some(member.runtime),
            model: member.model.clone(),
            effort: member.effort,
            orchestration_id: Some(OrchestrationBinding::format_id(orch_id, agent_id)),
            resume_session_id,
        };
        if activate {
            self.active_orchestration = None;
        }
        self.pending_commands
            .push(AppCommand::TaskCreate { spec, activate });
    }

    pub fn start_all_orch_agents(&mut self, orch_id: &str) {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return;
        };
        if orch.mode == OrchestrationMode::LeadDriven {
            let Some(lead_id) = orch
                .agents
                .iter()
                .find(|a| a.assignment.is_lead_like())
                .map(|a| a.id.clone())
            else {
                self.toast(
                    "Lead-driven mode needs a Lead agent: press 'a' to add one (first agent becomes Lead) or set a role to Lead / Manager",
                    Tone::Warning,
                );
                return;
            };
            let lead_live = orch
                .agents
                .iter()
                .find(|a| a.id == lead_id)
                .and_then(|a| a.tab_id.as_deref())
                .and_then(|tb| self.tabs.iter().find(|t| t.id == tb))
                .is_some_and(|t| t.terminal.is_alive());
            // In Lead-driven mode Start/Open always surfaces the Lead's live chat
            // tab (PTY TUI or ACP transcript + prompt box). Specialists are not
            // auto-started; the Lead spawns children dynamically via delegate_task.
            self.start_or_open_orch_agent(orch_id, &lead_id, true);
            if !lead_live {
                self.toast("Starting Lead agent…", Tone::Success);
            }
            return;
        }
        let to_start: Vec<String> = orch
            .agents
            .iter()
            .filter(|a| {
                let status = a
                    .task_id
                    .as_deref()
                    .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
                    .map(|t| t.status);
                let stopped = matches!(status, Some(TaskStatus::Cancelled | TaskStatus::Failed));
                let live_tab = a
                    .tab_id
                    .as_deref()
                    .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
                    .is_some_and(|t| t.terminal.is_alive());
                if live_tab && !stopped {
                    return false;
                }
                if matches!(status, Some(TaskStatus::Done | TaskStatus::Queued)) {
                    return false;
                }
                true
            })
            .map(|a| a.id.clone())
            .collect();
        if to_start.is_empty() {
            self.toast(
                "All agents in this orchestration are already started",
                Tone::Info,
            );
            return;
        }
        let count = to_start.len();
        for aid in to_start {
            self.start_or_open_orch_agent(orch_id, &aid, false);
        }
        self.toast(format!("Starting {count} agent(s)…"), Tone::Success);
    }

    pub fn stop_all_orch_agents(&mut self, orch_id: &str) {
        if !self.orchestrations.iter().any(|o| o.id == orch_id) {
            return;
        }
        // Include roster agents AND dynamically delegated children/grandchildren.
        let task_ids: Vec<String> = self
            .room_task_closure(orch_id)
            .into_iter()
            .map(|(tid, _)| tid)
            .collect();
        let mut seen: HashSet<String> = HashSet::new();
        let mut count = 0usize;
        for tid in task_ids {
            if !seen.insert(tid.clone()) {
                continue;
            }
            if self
                .tasks
                .iter()
                .any(|t| t.id == tid && !t.status.is_terminal())
            {
                self.pending_commands.push(AppCommand::TaskCancel {
                    task: tid,
                    close_tab: false,
                    cascade: true,
                });
                count += 1;
            }
        }
        if count == 0 {
            self.toast("No running agents to stop", Tone::Muted);
        } else {
            self.toast(format!("Stopping {count} running agent(s)"), Tone::Warning);
        }
    }

    pub fn open_orch_shell(&mut self, orch_id: &str) {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return;
        };
        let cwd = orch.cwd.clone();
        if !Path::new(&cwd).is_dir() {
            self.toast(
                format!("Workspace directory no longer exists: {cwd}"),
                Tone::Danger,
            );
            return;
        }
        let title = format!("{} shell", orch.name);
        self.active_orchestration = None;
        self.pending_commands.push(AppCommand::TabCreate {
            spec: konsol_core::TabSpec {
                title: Some(title),
                command: None,
                agent: Some("shell".to_string()),
                cwd: Some(cwd),
            },
            activate: true,
        });
    }

    /// Request removal of an orchestration agent. If the agent is actively running,
    /// prompts for confirmation instead of silently terminating it.
    pub fn remove_orch_agent(&mut self, orch_id: &str, agent_id: &str) {
        let Some(oidx) = self.orchestrations.iter().position(|o| o.id == orch_id) else {
            return;
        };
        let Some(member) = self.orchestrations[oidx]
            .agents
            .iter()
            .find(|a| a.id == agent_id)
        else {
            return;
        };
        let has_live_tab = member
            .tab_id
            .as_deref()
            .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
            .is_some_and(|t| t.terminal.is_alive());
        let has_active_task = member
            .task_id
            .as_deref()
            .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
            .is_some_and(|t| !t.status.is_terminal());
        if has_live_tab || has_active_task {
            self.overlay = Some(Overlay::ConfirmRemoveAgent {
                orch_id: orch_id.to_string(),
                agent_id: agent_id.to_string(),
                selected: 1, // Default to Cancel for safety
            });
            return;
        }
        self.remove_orch_agent_now(orch_id, agent_id);
    }

    /// Perform immediate removal of an orchestration agent (after confirmation if running).
    pub fn remove_orch_agent_now(&mut self, orch_id: &str, agent_id: &str) {
        let Some(oidx) = self.orchestrations.iter().position(|o| o.id == orch_id) else {
            return;
        };
        let Some(aidx) = self.orchestrations[oidx]
            .agents
            .iter()
            .position(|a| a.id == agent_id)
        else {
            return;
        };
        let removed = self.orchestrations[oidx].agents.remove(aidx);
        self.pending_member_messages.remove(&removed.id);
        if let Some(tid) = removed.task_id {
            self.pending_commands.push(AppCommand::TaskCancel {
                task: tid,
                close_tab: true,
                cascade: true,
            });
        }
        let len = self.orchestrations[oidx].agents.len();
        let sel = self
            .orch_selected_agent
            .get(orch_id)
            .copied()
            .unwrap_or(0)
            .min(len.saturating_sub(1));
        self.orch_selected_agent.insert(orch_id.to_string(), sel);
        // Keep the Comms composer target pointing at the same agent when an
        // earlier member is removed; go back to the default only if the target
        // itself was removed.
        let default_target = self.comms_lead_target(orch_id).unwrap_or(0);
        let cur_target = self.orch_comms_target.get(orch_id).copied().unwrap_or(0);
        if cur_target > 0 {
            let target_pos = cur_target - 1;
            let next_target = if target_pos == aidx {
                default_target
            } else if target_pos > aidx {
                cur_target - 1
            } else {
                cur_target
            };
            self.orch_comms_target
                .insert(orch_id.to_string(), next_target);
        }
        self.toast(
            format!("Removed '{}' from orchestration", removed.agent),
            Tone::Muted,
        );
        self.persist_state_now(
            Some("orchestration_agent_removed"),
            Some(json!({"orch_id": orch_id, "agent_id": agent_id})),
        );
    }

    /// Link a newly created `Task` back to its `OrchestrationAgent` slot when
    /// `spec.orchestration_id` has the form `"<orch_id>:<agent_id>"`.
    pub fn link_task_to_orchestration(
        &mut self,
        orch_binding: &str,
        task_id: &str,
        tab_id: Option<&str>,
    ) {
        let Some(binding) = OrchestrationBinding::parse(orch_binding) else {
            return;
        };
        if let Some(orch) = self
            .orchestrations
            .iter_mut()
            .find(|o| o.id == binding.orch_id)
            && let Some(member) = orch.agents.iter_mut().find(|a| a.id == binding.agent_id)
        {
            member.task_id = Some(task_id.to_string());
            member.tab_id = tab_id.map(str::to_string);
        }
    }

    /// Open the "+ Next Goal" backlog input for a room.
    pub fn open_orch_next_goal_input(&mut self, orch_id: &str) {
        if !self.orchestrations.iter().any(|o| o.id == orch_id) {
            return;
        }
        self.overlay = Some(Overlay::OrchAddGoal {
            orch_id: orch_id.to_string(),
            value: String::new(),
            cursor: 0,
            edit_index: None,
        });
    }

    /// Open the edit input for a queued Backlog goal.
    pub fn open_orch_edit_backlog_goal(&mut self, orch_id: &str, index: usize) {
        let Some(value) = self
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .and_then(|o| o.backlog.get(index).cloned())
        else {
            return;
        };
        let cursor = value.chars().count();
        self.overlay = Some(Overlay::OrchAddGoal {
            orch_id: orch_id.to_string(),
            value,
            cursor,
            edit_index: Some(index),
        });
    }

    /// Append or edit a goal in the room's Backlog/Queue (persisted).
    pub fn save_orch_backlog_goal(&mut self, orch_id: &str, goal: &str, edit_index: Option<usize>) {
        let trimmed = goal.trim();
        if trimmed.is_empty() {
            return;
        }
        let (orch_name, count, edited) = {
            let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) else {
                return;
            };
            let edited = if let Some(i) = edit_index
                && i < orch.backlog.len()
            {
                orch.backlog[i] = trimmed.to_string();
                true
            } else {
                orch.backlog.push(trimmed.to_string());
                false
            };
            (orch.name.clone(), orch.backlog.len(), edited)
        };
        let msg = if edited {
            format!("Updated queued goal for '{orch_name}'")
        } else {
            format!("Queued next goal for '{orch_name}' ({count} in backlog)")
        };
        self.log_activity("orchestration", msg.clone(), Tone::Info, None, None);
        self.toast(msg, Tone::Success);
        self.persist_state_now(
            Some(if edited {
                "orch_goal_edited"
            } else {
                "orch_goal_queued"
            }),
            Some(json!({"orch_id": orch_id, "goal": trimmed, "edit_index": edit_index})),
        );
    }

    /// Append a goal to the room's Backlog/Queue (persisted).
    #[allow(dead_code)]
    pub fn add_orch_backlog_goal(&mut self, orch_id: &str, goal: &str) {
        self.save_orch_backlog_goal(orch_id, goal, None);
    }

    /// Remove a queued Backlog goal by index (persisted).
    pub fn remove_orch_backlog_goal(&mut self, orch_id: &str, index: usize) -> bool {
        let removed = {
            let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) else {
                return false;
            };
            if index >= orch.backlog.len() {
                return false;
            }
            orch.backlog.remove(index)
        };
        self.toast(
            format!("Removed queued goal: {}", clamp_text(&removed, 60)),
            Tone::Info,
        );
        self.persist_state_now(
            Some("orch_goal_removed"),
            Some(json!({"orch_id": orch_id, "goal": removed})),
        );
        true
    }

    /// Summary to show in Next Goal: current run results or latest persisted run history.
    pub fn orchestration_next_summary(&self, orch_id: &str) -> String {
        let current = self.orchestration_run_summary(orch_id);
        if !current.trim().is_empty() {
            return current;
        }
        self.orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .and_then(|o| o.run_history.last())
            .map(|r| r.summary.clone())
            .unwrap_or_default()
    }

    /// Open the Lead's live tab or the Comms composer to continue the same Run.
    pub fn follow_up_orch_run(&mut self, orch_id: &str) {
        let members: Vec<(String, Option<String>, bool)> = self
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .map(|o| {
                o.agents
                    .iter()
                    .map(|a| (a.id.clone(), a.tab_id.clone(), a.assignment.is_lead_like()))
                    .collect()
            })
            .unwrap_or_default();
        let live_tab_ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|t| t.terminal.is_alive())
            .map(|t| t.id.clone())
            .collect();
        let live = |tab_id: &Option<String>| {
            tab_id
                .as_deref()
                .is_some_and(|tid| live_tab_ids.iter().any(|id| id == tid))
        };
        let target = members
            .iter()
            .find(|(_, tab, is_lead)| *is_lead && live(tab))
            .or_else(|| members.iter().find(|(_, tab, _)| live(tab)))
            .map(|(id, _, _)| id.clone());
        if let Some(agent_id) = target {
            self.start_or_open_orch_agent(orch_id, &agent_id, true);
            return;
        }
        // No live agent tab: open Agent Comms composer for the same Run.
        self.orch_tab
            .insert(orch_id.to_string(), OrchestrationTab::Comms);
        self.orch_comms_composing.insert(orch_id.to_string(), true);
        let len = self
            .orch_comms_input
            .get(orch_id)
            .map(|b| b.chars().count())
            .unwrap_or(0);
        self.orch_comms_cursor.insert(orch_id.to_string(), len);
        self.orch_scroll.insert(orch_id.to_string(), 0);
        self.needs_draw = true;
    }

    /// Build a compact handoff summary of previous run results for the next goal.
    pub fn orchestration_run_summary(&self, orch_id: &str) -> String {
        let mut lines: Vec<String> = Vec::new();
        for (tid, depth) in self.room_task_closure(orch_id) {
            let Some(task) = self.tasks.iter().find(|t| t.id == tid) else {
                continue;
            };
            let verify = match &task.verification {
                Some(v) if v.passed => " · verify passed",
                Some(_) => " · verify failed",
                None => "",
            };
            if let Some(c) = &task.completion {
                let summary = c.summary.trim();
                if !summary.is_empty() {
                    lines.push(format!(
                        "- {} [{}]{}: {}",
                        task.title,
                        task.status.label(),
                        verify,
                        clamp_text(summary, 220)
                    ));
                    continue;
                }
            }
            if depth == 0 || task.status.is_terminal() {
                lines.push(format!(
                    "- {} [{}]{}",
                    task.title,
                    task.status.label(),
                    verify
                ));
            }
        }
        if lines.len() > 8 {
            lines = lines.split_off(lines.len() - 8);
        }
        lines.join("\n")
    }

    /// Open the Start Next Goal mode chooser (Fresh+Summary vs Keep Lead).
    pub fn open_orch_start_next_dialog(&mut self, orch_id: &str) {
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            return;
        };
        if orch.backlog.is_empty() {
            self.toast(
                "Backlog is empty — add a next goal first (+ Next Goal)",
                Tone::Info,
            );
            return;
        }
        self.overlay = Some(Overlay::OrchNextGoal {
            orch_id: orch_id.to_string(),
            selected: 0,
        });
    }

    /// Advance the room's persistent team to its next queued goal (Run #N+1).
    pub fn start_next_orch_goal(&mut self, orch_id: &str, keep_lead: bool) {
        let Some(idx) = self.orchestrations.iter().position(|o| o.id == orch_id) else {
            return;
        };
        if self.orchestrations[idx].backlog.is_empty() {
            self.toast(
                "Backlog is empty — add a next goal first (+ Next Goal)",
                Tone::Info,
            );
            return;
        }
        // Validate launchability before consuming a queued goal or bumping run.
        if self.orchestrations[idx].agents.is_empty() {
            self.toast(
                "Room has no agents — add an agent before starting the next goal",
                Tone::Warning,
            );
            return;
        }
        if self.orchestrations[idx].mode == OrchestrationMode::LeadDriven
            && !self.orchestrations[idx]
                .agents
                .iter()
                .any(|a| a.assignment.is_lead_like())
        {
            self.toast(
                "Lead-driven mode needs a Lead agent before starting the next goal",
                Tone::Warning,
            );
            return;
        }
        let prev_run = self.orchestrations[idx].run_number.max(1);
        let prev_goal = self.orchestrations[idx].goal.clone().unwrap_or_default();
        let mut summary = self.orchestration_run_summary(orch_id);
        if summary.trim().is_empty() {
            summary = self.orchestrations[idx]
                .run_history
                .iter()
                .rev()
                .find(|r| r.run_number == prev_run)
                .map(|r| r.summary.clone())
                .unwrap_or_default();
        }
        {
            let orch = &mut self.orchestrations[idx];
            if let Some(rec) = orch
                .run_history
                .iter_mut()
                .find(|r| r.run_number == prev_run)
            {
                rec.goal = prev_goal.clone();
                rec.summary = summary.clone();
                rec.finished_at = clock_now();
            } else {
                orch.run_history.push(OrchestrationRunRecord {
                    run_number: prev_run,
                    goal: prev_goal.clone(),
                    summary: summary.clone(),
                    finished_at: clock_now(),
                });
            }
            if orch.run_history.len() > 20 {
                let drop_n = orch.run_history.len() - 20;
                orch.run_history.drain(0..drop_n);
            }
        }
        let next_goal = self.orchestrations[idx].backlog.remove(0);
        self.orchestrations[idx].run_number =
            self.orchestrations[idx].run_number.saturating_add(1).max(1);
        let run = self.orchestrations[idx].run_number;
        let previous_goal = Some(prev_goal);
        self.orchestrations[idx].goal = Some(next_goal.clone());

        if keep_lead {
            let lead_task = self.orchestrations[idx]
                .agents
                .iter()
                .find(|a| a.assignment.is_lead_like())
                .and_then(|a| a.task_id.clone());
            let any_task = self.orchestrations[idx]
                .agents
                .iter()
                .find_map(|a| a.task_id.clone());
            let target_task = lead_task.or(any_task).filter(|tid| {
                self.tasks.iter().find(|t| t.id == *tid).is_some_and(|t| {
                    t.status != TaskStatus::Cancelled
                        && t.tab_id.as_deref().is_some_and(|tab_id| {
                            self.tabs
                                .iter()
                                .any(|tb| tb.id == tab_id && tb.terminal.is_alive())
                        })
                })
            });
            let mut msg = format!(
                "[Next Goal · Run #{run}] {next_goal}\n\nContinue with the same team and live context."
            );
            if let Some(prev) = previous_goal.as_deref().filter(|g| !g.trim().is_empty()) {
                msg.push_str(&format!(
                    "\n\nPrevious goal (Run #{prev_run}): {prev}",
                    prev_run = run.saturating_sub(1)
                ));
            }
            if !summary.is_empty() {
                msg.push_str(&format!("\n\nPrevious run summary:\n{summary}"));
            }
            if let Some(tid) = target_task {
                self.pending_commands.push(AppCommand::TaskSend {
                    task: tid,
                    text: msg,
                    submit: true,
                    mode: SendMode::Auto,
                });
                self.log_activity(
                    "orchestration",
                    format!(
                        "Run #{run} goal sent to live team: {}",
                        clamp_text(&next_goal, 80)
                    ),
                    Tone::Accent,
                    None,
                    None,
                );
                self.toast(
                    format!("Run #{run} started with live team (Keep Lead)"),
                    Tone::Success,
                );
            } else {
                // No live team to continue: clear stale links so Start launches
                // fresh agents with the new goal + previous summary.
                if let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) {
                    for member in &mut orch.agents {
                        let alive = member.tab_id.as_deref().is_some_and(|tab| {
                            self.tabs
                                .iter()
                                .any(|tb| tb.id == tab && tb.terminal.is_alive())
                        });
                        if !alive {
                            member.task_id = None;
                            member.tab_id = None;
                        }
                    }
                }
                self.orch_previous_summary
                    .insert(orch_id.to_string(), summary);
                self.start_all_orch_agents(orch_id);
                self.toast(
                    format!("Run #{run} started — no live lead found, launching team"),
                    Tone::Info,
                );
            }
        } else {
            // Fresh context: close ALL tabs owned by the room task closure
            // (including delegated children/grandchildren), cancel remaining
            // tasks, then relaunch the same roster with the previous summary.
            let room_tasks: Vec<String> = self
                .room_task_closure(orch_id)
                .into_iter()
                .map(|(tid, _)| tid)
                .collect();
            let mut tab_ids: Vec<String> = Vec::new();
            for tid in &room_tasks {
                if let Some(tab_id) = self
                    .tasks
                    .iter()
                    .find(|t| t.id == *tid)
                    .and_then(|t| t.tab_id.clone())
                    && !tab_ids.contains(&tab_id)
                {
                    tab_ids.push(tab_id);
                }
            }
            if let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) {
                for member in &orch.agents {
                    if let Some(tab_id) = &member.tab_id
                        && !tab_ids.contains(tab_id)
                    {
                        tab_ids.push(tab_id.clone());
                    }
                }
            }
            for tid in tab_ids {
                if let Some(ti) = self.tabs.iter().position(|t| t.id == tid) {
                    let _ = self.close_tab(ti);
                }
            }
            for tid in room_tasks {
                if self
                    .tasks
                    .iter()
                    .any(|t| t.id == tid && !t.status.is_terminal())
                {
                    self.pending_commands.push(AppCommand::TaskCancel {
                        task: tid,
                        close_tab: false,
                        cascade: true,
                    });
                }
            }
            if let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) {
                for member in &mut orch.agents {
                    member.task_id = None;
                    member.tab_id = None;
                }
            }
            self.orch_previous_summary
                .insert(orch_id.to_string(), summary);
            self.start_all_orch_agents(orch_id);
            self.log_activity(
                "orchestration",
                format!(
                    "Run #{run} started fresh with summary: {}",
                    clamp_text(&next_goal, 80)
                ),
                Tone::Accent,
                None,
                None,
            );
            self.toast(
                format!("Run #{run} started with fresh team + summary"),
                Tone::Success,
            );
        }
        let name = self.orchestrations[idx].name.clone();
        self.persist_state_now(
            Some("orch_next_goal_started"),
            Some(json!({
                "orch_id": orch_id,
                "name": name,
                "run": run,
                "goal": next_goal,
                "keep_lead": keep_lead,
            })),
        );
    }

    /// Handle keyboard shortcuts when the center pane displays an Orchestration screen.
    pub fn handle_orchestration_key(&mut self, key: KeyEvent) {
        let Some(orch_id) = self.active_orchestration.clone() else {
            return;
        };
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id) else {
            self.active_orchestration = None;
            return;
        };
        let len = orch.agents.len();
        let cur_sel = self
            .orch_selected_agent
            .get(&orch_id)
            .copied()
            .unwrap_or(0)
            .min(len.saturating_sub(1));
        let cur_field = self
            .orch_selected_field
            .get(&orch_id)
            .copied()
            .unwrap_or(0)
            .min(7);
        let selected_agent_id = orch.agents.get(cur_sel).map(|a| a.id.clone());
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl {
            return;
        }
        let active_tab = self
            .orch_tab
            .get(&orch_id)
            .copied()
            .unwrap_or(OrchestrationTab::Overview);
        if active_tab == OrchestrationTab::Comms {
            self.handle_orchestration_comms_key(&orch_id, key);
            return;
        }
        match key.code {
            KeyCode::Char('1') => {
                self.orch_tab.insert(orch_id, OrchestrationTab::Overview);
            }
            KeyCode::Char('2') | KeyCode::Char('C') => {
                self.orch_tab
                    .insert(orch_id.clone(), OrchestrationTab::Comms);
                self.orch_scroll.insert(orch_id, 0);
            }
            KeyCode::Char('n') | KeyCode::Char('R') => {
                self.open_rename_orchestration(&orch_id);
            }
            KeyCode::Char('v') => {
                if let Some(aid) = selected_agent_id {
                    self.orch_selected_field.insert(orch_id.clone(), 4);
                    self.toggle_orch_runtime(&orch_id, &aid);
                }
            }
            KeyCode::Char('t') => self.cycle_orch_mode(&orch_id),
            KeyCode::Char('p') => {
                if let Some(aid) = selected_agent_id {
                    self.orch_selected_field.insert(orch_id.clone(), 5);
                    self.open_orch_color_picker(&orch_id, &aid);
                }
            }
            KeyCode::Char('a') | KeyCode::Char('+') => self.open_orch_add_agent(&orch_id),
            KeyCode::Char('g') => {
                let value = orch.goal.clone().unwrap_or_default();
                let cursor = value.chars().count();
                self.overlay = Some(Overlay::OrchEditGoal {
                    orch_id,
                    value,
                    cursor,
                });
            }
            KeyCode::Char('N') => self.open_orch_next_goal_input(&orch_id),
            KeyCode::Char('G') => self.open_orch_start_next_dialog(&orch_id),
            KeyCode::Char('s') => self.start_all_orch_agents(&orch_id),
            KeyCode::Char('S') => self.stop_all_orch_agents(&orch_id),
            KeyCode::Char('c') => self.open_orch_shell(&orch_id),
            KeyCode::Char('X') => self.request_delete_orchestration(&orch_id),
            // Clean 2D table navigation:
            // ↑/↓ (k/j) always switch agents (preserving focused column).
            // ←/→ (h/l) and Tab/BackTab cycle the 8 interactive columns:
            //   0=Role, 1=Model, 2=Effort, 3=Worktree, 4=Mode, 5=Color, 6=Start/Open, 7=Remove
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') if len > 0 => {
                let next_field = (cur_field + 1) % 8;
                self.orch_selected_field.insert(orch_id, next_field);
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') if len > 0 => {
                let next_field = if cur_field == 0 { 7 } else { cur_field - 1 };
                self.orch_selected_field.insert(orch_id, next_field);
            }
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                let next_agent = (cur_sel + 1) % len;
                self.orch_selected_agent.insert(orch_id, next_agent);
            }
            KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                let prev_agent = if cur_sel == 0 { len - 1 } else { cur_sel - 1 };
                self.orch_selected_agent.insert(orch_id, prev_agent);
            }
            KeyCode::Char('r') => {
                if let Some(aid) = selected_agent_id {
                    self.orch_selected_field.insert(orch_id.clone(), 0);
                    self.open_orch_role_picker(&orch_id, &aid);
                }
            }
            KeyCode::Char('m') => {
                if let Some(aid) = selected_agent_id {
                    self.orch_selected_field.insert(orch_id.clone(), 1);
                    self.open_orch_model_picker(&orch_id, &aid);
                }
            }
            KeyCode::Char('e') => {
                if let Some(aid) = selected_agent_id {
                    self.orch_selected_field.insert(orch_id.clone(), 2);
                    self.open_orch_effort_picker(&orch_id, &aid);
                }
            }
            KeyCode::Char('w') => {
                if let Some(aid) = selected_agent_id {
                    self.orch_selected_field.insert(orch_id.clone(), 3);
                    self.toggle_orch_worktree(&orch_id, &aid);
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(aid) = selected_agent_id {
                    match cur_field {
                        0 => self.open_orch_role_picker(&orch_id, &aid),
                        1 => self.open_orch_model_picker(&orch_id, &aid),
                        2 => self.open_orch_effort_picker(&orch_id, &aid),
                        3 => self.toggle_orch_worktree(&orch_id, &aid),
                        4 => self.toggle_orch_runtime(&orch_id, &aid),
                        5 => self.open_orch_color_picker(&orch_id, &aid),
                        6 => self.start_or_open_orch_agent(&orch_id, &aid, true),
                        7 => self.remove_orch_agent(&orch_id, &aid),
                        _ => self.start_or_open_orch_agent(&orch_id, &aid, true),
                    }
                } else {
                    self.open_orch_add_agent(&orch_id);
                }
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(aid) = selected_agent_id {
                    self.remove_orch_agent(&orch_id, &aid);
                }
            }
            KeyCode::PageUp => {
                let cur = self.orch_scroll.get(&orch_id).copied().unwrap_or(0);
                self.orch_scroll.insert(orch_id, cur.saturating_sub(6));
            }
            KeyCode::PageDown => {
                let cur = self.orch_scroll.get(&orch_id).copied().unwrap_or(0);
                self.orch_scroll.insert(orch_id, cur.saturating_add(6));
            }
            _ => {}
        }
    }

    fn handle_orchestration_comms_key(&mut self, orch_id: &str, key: KeyEvent) {
        let composing = self
            .orch_comms_composing
            .get(orch_id)
            .copied()
            .unwrap_or(false);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if composing {
            match key.code {
                KeyCode::Esc => {
                    self.orch_comms_composing.insert(orch_id.to_string(), false);
                }
                KeyCode::Tab => {
                    self.cycle_orch_comms_target(orch_id);
                }
                KeyCode::BackTab => self.toggle_orch_comms_lead(orch_id),
                KeyCode::Enter => {
                    self.send_orch_comms_message(orch_id);
                }
                KeyCode::Backspace => {
                    let cursor = self
                        .orch_comms_cursor
                        .entry(orch_id.to_string())
                        .or_insert(0);
                    if let Some(buf) = self.orch_comms_input.get_mut(orch_id) {
                        text_input::backspace(buf, cursor);
                    }
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End | KeyCode::Delete => {
                    let cursor = self
                        .orch_comms_cursor
                        .entry(orch_id.to_string())
                        .or_insert(0);
                    let buf = self
                        .orch_comms_input
                        .entry(orch_id.to_string())
                        .or_default();
                    text_input::apply_nav(key.code, buf, cursor);
                }
                KeyCode::Char(c) if !alt => {
                    let cursor = self
                        .orch_comms_cursor
                        .entry(orch_id.to_string())
                        .or_insert(0);
                    let buf = self
                        .orch_comms_input
                        .entry(orch_id.to_string())
                        .or_default();
                    text_input::insert_char(buf, cursor, c, 4000);
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Char('1') | KeyCode::Char('C') | KeyCode::Esc => {
                self.orch_tab
                    .insert(orch_id.to_string(), OrchestrationTab::Overview);
                self.orch_scroll.insert(orch_id.to_string(), 0);
            }
            KeyCode::Char('f') => {
                let cur = self
                    .orch_comms_filter
                    .get(orch_id)
                    .copied()
                    .unwrap_or(CommsFilter::All);
                let next = match cur {
                    CommsFilter::All => CommsFilter::Direct,
                    CommsFilter::Direct => CommsFilter::Broadcast,
                    CommsFilter::Broadcast => CommsFilter::All,
                };
                self.orch_comms_filter.insert(orch_id.to_string(), next);
                self.orch_scroll.insert(orch_id.to_string(), 0);
            }
            KeyCode::Tab => self.cycle_orch_comms_target(orch_id),
            KeyCode::BackTab => self.toggle_orch_comms_lead(orch_id),
            KeyCode::Char('i') | KeyCode::Enter => {
                self.orch_comms_composing.insert(orch_id.to_string(), true);
                let len = self
                    .orch_comms_input
                    .get(orch_id)
                    .map(|b| b.chars().count())
                    .unwrap_or(0);
                self.orch_comms_cursor.insert(orch_id.to_string(), len);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let cur = self.orch_scroll.get(orch_id).copied().unwrap_or(0);
                self.orch_scroll
                    .insert(orch_id.to_string(), cur.saturating_add(2));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let cur = self.orch_scroll.get(orch_id).copied().unwrap_or(0);
                self.orch_scroll
                    .insert(orch_id.to_string(), cur.saturating_sub(2));
            }
            KeyCode::PageUp => {
                let cur = self.orch_scroll.get(orch_id).copied().unwrap_or(0);
                self.orch_scroll
                    .insert(orch_id.to_string(), cur.saturating_add(8));
            }
            KeyCode::PageDown => {
                let cur = self.orch_scroll.get(orch_id).copied().unwrap_or(0);
                self.orch_scroll
                    .insert(orch_id.to_string(), cur.saturating_sub(8));
            }
            KeyCode::End => {
                self.orch_scroll.insert(orch_id.to_string(), 0);
            }
            _ => {}
        }
    }

    pub fn cycle_orch_comms_target(&mut self, orch_id: &str) {
        // 0 = Team Broadcast, 1..=roster = roster agents, then dynamic
        // delegated tasks (Lead's children) appended to the target cycle.
        let count = self.comms_target_count(orch_id);
        let cur = self.comms_target(orch_id);
        let next = (cur + 1) % count.max(1);
        self.orch_comms_target.insert(orch_id.to_string(), next);
    }

    pub fn send_orch_comms_message(&mut self, orch_id: &str) {
        let target_idx = self.comms_target(orch_id);
        let roster_len = self
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .map(|o| o.agents.len())
            .unwrap_or(0);
        // Validate the selected target before consuming the draft. A recipient
        // that left the room must never silently turn a direct message into a
        // room-wide broadcast.
        let target_valid = target_idx == 0
            || target_idx <= roster_len
            || self
                .dynamic_room_tasks(orch_id)
                .get(target_idx.saturating_sub(roster_len + 1))
                .is_some();
        if !target_valid {
            let fallback = self.comms_lead_target(orch_id).unwrap_or(0);
            self.orch_comms_target.insert(orch_id.to_string(), fallback);
            self.toast(
                "Selected recipient left the room — pick a target again",
                Tone::Warning,
            );
            return;
        }
        let text = self
            .orch_comms_input
            .get_mut(orch_id)
            .map(std::mem::take)
            .unwrap_or_default();
        self.orch_comms_cursor.insert(orch_id.to_string(), 0);
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }

        // Roster member that has not been started yet: queue the message and
        // deliver it automatically when that member starts.
        if target_idx > 0 && target_idx <= roster_len {
            let member = self
                .orchestrations
                .iter()
                .find(|o| o.id == orch_id)
                .and_then(|o| o.agents.get(target_idx - 1))
                .cloned();
            let not_started = |task_id: &Option<String>| match task_id.as_deref() {
                None => true,
                Some(tid) => self
                    .tasks
                    .iter()
                    .any(|t| t.id == tid && t.status == TaskStatus::Queued),
            };
            if let Some(member) = member
                && not_started(&member.task_id)
            {
                let msg_id = self.next_id("msg");
                self.pending_member_messages
                    .entry(member.id.clone())
                    .or_default()
                    .push(format!("[message from you] {trimmed}"));
                self.messages.push(AgentMessage {
                    id: msg_id.clone(),
                    from: "you".to_string(),
                    to: member.id.clone(),
                    text: trimmed.clone(),
                    at: clock_now(),
                    read: false,
                    read_by: Vec::new(),
                });
                self.log_activity(
                    "message",
                    format!("Queued message for {} (not started yet)", member.agent),
                    Tone::Info,
                    None,
                    None,
                );
                self.toast(
                    format!(
                        "Queued message for {} — will deliver when started",
                        member.agent
                    ),
                    Tone::Info,
                );
                self.persist_state(
                    Some("message_queued"),
                    Some(json!({"id": msg_id, "to": member.id})),
                );
                self.orch_scroll.insert(orch_id.to_string(), 0);
                return;
            }
        }

        let is_broadcast = target_idx == 0;
        let target_label = self.comms_target_label(orch_id, target_idx);
        let target_id = if is_broadcast {
            orch_id.to_string()
        } else if target_idx <= roster_len {
            self.orchestrations
                .iter()
                .find(|o| o.id == orch_id)
                .and_then(|o| o.agents.get(target_idx - 1))
                .and_then(|m| m.task_id.clone())
                .unwrap_or_else(|| orch_id.to_string())
        } else {
            match self
                .dynamic_room_tasks(orch_id)
                .get(target_idx - roster_len - 1)
            {
                Some((tid, _)) => tid.clone(),
                None => {
                    let fallback = self.comms_lead_target(orch_id).unwrap_or(0);
                    self.orch_comms_target.insert(orch_id.to_string(), fallback);
                    self.toast(
                        "Selected recipient is no longer available — message not sent",
                        Tone::Warning,
                    );
                    return;
                }
            }
        };
        let has_live_tab = if target_id == orch_id {
            true
        } else {
            self.tasks
                .iter()
                .find(|t| t.id == target_id)
                .and_then(|t| t.tab_id.as_deref())
                .is_some_and(|tid| {
                    self.tabs
                        .iter()
                        .any(|tab| tab.id == tid && tab.terminal.is_alive())
                })
        };
        // Execute synchronously so the composer can tell the user whether the
        // message actually reached a live agent (finished agents may have exited).
        match self.cmd_message_send(Some("you".to_string()), target_id, trimmed, has_live_tab) {
            Ok(value) => {
                let delivered_count = value
                    .get("delivered_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if is_broadcast {
                    if delivered_count == 0 {
                        self.toast(
                            "Broadcast saved to Agent Comms, but no live agent received it (finished agents may have exited)",
                            Tone::Warning,
                        );
                    } else {
                        self.toast(
                            format!("Broadcast delivered to {delivered_count} agent(s)"),
                            Tone::Info,
                        );
                    }
                } else if !has_live_tab || delivered_count == 0 {
                    self.toast(
                        format!("Message saved to Agent Comms, but {target_label} is not running — not delivered"),
                        Tone::Warning,
                    );
                }
            }
            Err(err) => self.toast(format!("Message failed: {err}"), Tone::Danger),
        }
        self.orch_scroll.insert(orch_id.to_string(), 0);
    }

    /// Handle a click inside the center Orchestration UI.
    pub fn handle_orchestration_click(&mut self, token: &str) -> bool {
        let Some(orch_id) = self.active_orchestration.clone() else {
            return false;
        };
        match token {
            "@orch:tab:overview" => {
                self.orch_tab
                    .insert(orch_id.clone(), OrchestrationTab::Overview);
                self.orch_comms_composing.insert(orch_id.clone(), false);
                self.orch_scroll.insert(orch_id, 0);
                true
            }
            "@orch:tab:comms" => {
                self.orch_tab
                    .insert(orch_id.clone(), OrchestrationTab::Comms);
                self.orch_scroll.insert(orch_id, 0);
                true
            }
            "@orch:comms:target" => {
                self.cycle_orch_comms_target(&orch_id);
                true
            }
            "@orch:comms:compose" => {
                let len = self
                    .orch_comms_input
                    .get(&orch_id)
                    .map(|b| b.chars().count())
                    .unwrap_or(0);
                self.orch_comms_cursor.insert(orch_id.clone(), len);
                self.orch_comms_composing.insert(orch_id, true);
                true
            }
            "@orch:comms:send" => {
                self.send_orch_comms_message(&orch_id);
                true
            }
            "@orch:comms:filter:all" => {
                self.orch_comms_filter
                    .insert(orch_id.clone(), CommsFilter::All);
                self.orch_scroll.insert(orch_id, 0);
                true
            }
            "@orch:comms:filter:direct" => {
                self.orch_comms_filter
                    .insert(orch_id.clone(), CommsFilter::Direct);
                self.orch_scroll.insert(orch_id, 0);
                true
            }
            "@orch:comms:filter:broadcast" => {
                self.orch_comms_filter
                    .insert(orch_id.clone(), CommsFilter::Broadcast);
                self.orch_scroll.insert(orch_id, 0);
                true
            }
            "@orch:rename" => {
                self.open_rename_orchestration(&orch_id);
                true
            }
            "@orch:delete" => {
                self.request_delete_orchestration(&orch_id);
                true
            }
            "@orch:add-agent" => {
                self.open_orch_add_agent(&orch_id);
                true
            }
            "@orch:mode" => {
                self.cycle_orch_mode(&orch_id);
                true
            }
            "@orch:start-all" => {
                self.start_all_orch_agents(&orch_id);
                true
            }
            "@orch:stop-all" => {
                self.stop_all_orch_agents(&orch_id);
                true
            }
            "@orch:goal" => {
                let value = self
                    .orchestrations
                    .iter()
                    .find(|o| o.id == orch_id)
                    .and_then(|o| o.goal.clone())
                    .unwrap_or_default();
                let cursor = value.chars().count();
                self.overlay = Some(Overlay::OrchEditGoal {
                    orch_id,
                    value,
                    cursor,
                });
                true
            }
            "@orch:next-goal" => {
                self.open_orch_next_goal_input(&orch_id);
                true
            }
            "@orch:start-next" => {
                self.open_orch_start_next_dialog(&orch_id);
                true
            }
            "@orch:followup" => {
                self.follow_up_orch_run(&orch_id);
                true
            }
            "@orch:shell" => {
                self.open_orch_shell(&orch_id);
                true
            }
            _ => {
                if let Some(idx) = token
                    .strip_prefix("@orch:backlog-edit:")
                    .and_then(|s| s.parse::<usize>().ok())
                {
                    self.open_orch_edit_backlog_goal(&orch_id, idx);
                    true
                } else if let Some(idx) = token
                    .strip_prefix("@orch:backlog-del:")
                    .and_then(|s| s.parse::<usize>().ok())
                {
                    self.remove_orch_backlog_goal(&orch_id, idx)
                } else if let Some(idx) = token
                    .strip_prefix("@orch:comms:target:")
                    .and_then(|s| s.parse::<usize>().ok())
                {
                    self.orch_comms_target.insert(orch_id, idx);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:select:") {
                    self.select_orch_agent_by_id(&orch_id, aid);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:role:") {
                    self.select_orch_agent_by_id(&orch_id, aid);
                    self.orch_selected_field.insert(orch_id.clone(), 0);
                    self.open_orch_role_picker(&orch_id, aid);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:model:") {
                    self.select_orch_agent_by_id(&orch_id, aid);
                    self.orch_selected_field.insert(orch_id.clone(), 1);
                    self.open_orch_model_picker(&orch_id, aid);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:effort:") {
                    self.select_orch_agent_by_id(&orch_id, aid);
                    self.orch_selected_field.insert(orch_id.clone(), 2);
                    self.open_orch_effort_picker(&orch_id, aid);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:worktree:") {
                    self.select_orch_agent_by_id(&orch_id, aid);
                    self.orch_selected_field.insert(orch_id.clone(), 3);
                    self.toggle_orch_worktree(&orch_id, aid);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:runtime:") {
                    self.select_orch_agent_by_id(&orch_id, aid);
                    self.orch_selected_field.insert(orch_id.clone(), 4);
                    self.toggle_orch_runtime(&orch_id, aid);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:color:") {
                    self.select_orch_agent_by_id(&orch_id, aid);
                    self.orch_selected_field.insert(orch_id.clone(), 5);
                    self.open_orch_color_picker(&orch_id, aid);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:start:") {
                    self.select_orch_agent_by_id(&orch_id, aid);
                    self.orch_selected_field.insert(orch_id.clone(), 6);
                    self.start_or_open_orch_agent(&orch_id, aid, true);
                    true
                } else if let Some(aid) = token.strip_prefix("@oa:remove:") {
                    self.remove_orch_agent(&orch_id, aid);
                    true
                } else if let Some(tid) = token.strip_prefix("@orch:task:") {
                    self.open_orch_task_tab(tid);
                    true
                } else {
                    false
                }
            }
        }
    }

    fn select_orch_agent_by_id(&mut self, orch_id: &str, agent_id: &str) {
        if let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id)
            && let Some(pos) = orch.agents.iter().position(|a| a.id == agent_id)
        {
            self.orch_selected_agent.insert(orch_id.to_string(), pos);
        }
    }

    /// Build left-panel navigation entries for all Orchestrations.
    pub fn build_nav_orchestrations(&self) -> Vec<NavOrch<'_>> {
        let active_tab_id = self.tabs.get(self.active).map(|t| t.id.as_str());
        self.orchestrations
            .iter()
            .map(|orch| {
                let mut running_count = 0usize;
                let agents: Vec<NavOrchAgent<'_>> = orch
                    .agents
                    .iter()
                    .map(|member| {
                        let task = member
                            .task_id
                            .as_deref()
                            .and_then(|tid| self.tasks.iter().find(|t| t.id == tid));
                        let status = task.map(|t| t.status);
                        if matches!(
                            status,
                            Some(TaskStatus::Starting | TaskStatus::Working | TaskStatus::Waiting)
                        ) {
                            running_count += 1;
                        }
                        let open_tab = member
                            .tab_id
                            .as_deref()
                            .filter(|tid| self.tabs.iter().any(|t| t.id == *tid));
                        NavOrchAgent {
                            agent_id: member.id.as_str(),
                            agent: member.agent.as_str(),
                            role_title: member.assignment.title(),
                            status,
                            tab_id: open_tab,
                            active: self.active_orchestration.is_none()
                                && open_tab.is_some()
                                && open_tab == active_tab_id,
                        }
                    })
                    .collect();
                NavOrch {
                    orch_id: orch.id.as_str(),
                    name: orch.name.as_str(),
                    active: self.active_orchestration.as_deref() == Some(orch.id.as_str()),
                    running_count,
                    total_agents: orch.agents.len(),
                    agents,
                }
            })
            .collect()
    }

    fn resolve_comms_party(&self, orch: &Orchestration, raw: &str) -> (String, Tone, AgentColor) {
        if raw == "you" || raw == "user" {
            return ("you".to_string(), Tone::Accent, AgentColor::Auto);
        }
        if raw == "*" || raw == orch.id {
            return ("* Team Broadcast".to_string(), Tone::Info, AgentColor::Auto);
        }
        if raw == "orchestrator" {
            return ("orchestrator".to_string(), Tone::Warning, AgentColor::Auto);
        }
        if let Some(member) = orch
            .agents
            .iter()
            .find(|m| m.task_id.as_deref() == Some(raw) || m.id == raw)
        {
            return (
                format!("{} · {}", member.agent, member.assignment.title()),
                member.assignment.tone(),
                member.color.resolve_for(&member.agent),
            );
        }
        if let Some(task) = self.tasks.iter().find(|t| t.id == raw) {
            return (task.title.clone(), Tone::Info, AgentColor::Auto);
        }
        (raw.to_string(), Tone::Neutral, AgentColor::Auto)
    }

    /// Compute live stats and build the [`OrchestrationView`] for the active
    /// orchestration screen.
    pub fn build_active_orchestration_view<'a>(
        &'a self,
        cwd_storage: &'a mut String,
        target_label_storage: &'a mut String,
    ) -> Option<OrchestrationView<'a>> {
        let orch_id = self.active_orchestration.as_deref()?;
        let orch = self.orchestrations.iter().find(|o| o.id == orch_id)?;
        *cwd_storage = display_path(Path::new(&orch.cwd));
        let in_git_repo = self.in_git_repo(Path::new(&orch.cwd));
        let active_tab = self
            .orch_tab
            .get(orch_id)
            .copied()
            .unwrap_or(OrchestrationTab::Overview);
        let selected_idx = self
            .orch_selected_agent
            .get(orch_id)
            .copied()
            .unwrap_or(0)
            .min(orch.agents.len().saturating_sub(1));
        let selected_field = self
            .orch_selected_field
            .get(orch_id)
            .copied()
            .unwrap_or(0)
            .min(7);
        let scroll = self.orch_scroll.get(orch_id).copied().unwrap_or(0);
        let target_idx = self.comms_target(orch_id);
        *target_label_storage = self.comms_target_label(orch_id, target_idx);
        let comms_input = self
            .orch_comms_input
            .get(orch_id)
            .map(String::as_str)
            .unwrap_or("");
        let comms_composing = self
            .orch_comms_composing
            .get(orch_id)
            .copied()
            .unwrap_or(false);
        let comms_cursor = self.orch_comms_cursor.get(orch_id).copied().unwrap_or(0);

        let now_secs = chrono::Utc::now().timestamp();
        let elapsed_secs = if orch.created_epoch_secs > 0 {
            now_secs.saturating_sub(orch.created_epoch_secs) as u64
        } else {
            0
        };

        let mut stats = OrchestrationStats {
            total_agents: orch.agents.len(),
            elapsed_secs,
            ..Default::default()
        };
        // Room task closure: roster members plus every task dynamically spawned
        // under them (Lead's `delegate_task` children, grandchildren, ...) and
        // any task historically bound to this room.
        let roster_task_ids: HashSet<&str> = orch
            .agents
            .iter()
            .filter_map(|m| m.task_id.as_deref())
            .collect();
        let mut room_task_ids: Vec<&str> = Vec::new();
        let mut room_depth: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        let mut queue: std::collections::VecDeque<(&str, usize)> =
            std::collections::VecDeque::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for member in &orch.agents {
            if let Some(tid) = member.task_id.as_deref()
                && let Some(t) = self.tasks.iter().find(|t| t.id == tid)
                && seen.insert(t.id.as_str())
            {
                room_depth.insert(t.id.as_str(), 0);
                queue.push_back((t.id.as_str(), 0));
            }
        }
        while let Some((tid, depth)) = queue.pop_front() {
            room_task_ids.push(tid);
            for child in &self.tasks {
                if child.parent_id.as_deref() == Some(tid) && seen.insert(child.id.as_str()) {
                    room_depth.insert(child.id.as_str(), depth + 1);
                    queue.push_back((child.id.as_str(), depth + 1));
                }
            }
        }
        let member_task_ids: Vec<&str> = room_task_ids.clone();
        let has_lead = orch.agents.iter().any(|a| a.assignment.is_lead_like());
        let member_ids: Vec<&str> = orch.agents.iter().map(|a| a.id.as_str()).collect();
        let mut cards = Vec::with_capacity(orch.agents.len());

        for (i, member) in orch.agents.iter().enumerate() {
            let task = member
                .task_id
                .as_deref()
                .and_then(|tid| self.tasks.iter().find(|t| t.id == tid));
            let open_tab = member.tab_id.as_deref().and_then(|tid| {
                self.tabs
                    .iter()
                    .find(|t| t.id == tid && t.terminal.is_alive())
            });
            let status = task.map(|t| t.status);
            match status {
                Some(TaskStatus::Starting | TaskStatus::Working) => stats.running += 1,
                Some(TaskStatus::Waiting) => stats.waiting += 1,
                Some(TaskStatus::Done) => stats.done += 1,
                Some(TaskStatus::Failed) => stats.failed += 1,
                _ => stats.idle += 1,
            }
            if let Some(t) = task {
                if t.worktree.is_some() {
                    stats.worktrees += 1;
                }
                if let Some(v) = &t.verification {
                    stats.verified_total += 1;
                    if v.passed {
                        stats.verified_passed += 1;
                    }
                }
            }
            let bytes_read = open_tab
                .and_then(|tab| tab.terminal.handle.as_ref().map(|h| h.runtime().bytes_read))
                .unwrap_or(0);
            stats.total_bytes += bytes_read;

            let runtime_label = match open_tab {
                Some(tab) if tab.terminal.is_acp() => "acp",
                Some(_) => "pty",
                None => member.runtime.as_str(),
            };
            cards.push(OrchestrationAgentCard {
                id: member.id.as_str(),
                agent: member.agent.as_str(),
                role_title: member.assignment.title(),
                role_tone: member.assignment.tone(),
                role_preview: member.assignment.short_description(),
                is_custom_role: matches!(member.assignment, AgentAssignment::Custom { .. }),
                model: member.model.as_deref().unwrap_or("default"),
                effort: member.effort.label(),
                worktree: member.worktree,
                worktree_branch: task
                    .and_then(|t| t.worktree.as_ref())
                    .map(|w| w.branch.as_str()),
                runtime_label,
                color: member.color.resolve_for(&member.agent),
                status,
                tab_id: open_tab.map(|t| t.id.as_str()),
                bytes_read,
                note: task.and_then(|t| t.note.as_deref()),
                selected: i == selected_idx,
                focused_field: if i == selected_idx {
                    Some(selected_field)
                } else {
                    None
                },
            });
        }

        // Dynamically delegated tasks (not roster members): reflect them in
        // the room stats and expose them in the overview + Comms feed.
        let mut delegated: Vec<DelegatedTaskView<'_>> = Vec::new();
        for tid in &room_task_ids {
            let Some(t) = self.tasks.iter().find(|t| t.id == *tid) else {
                continue;
            };
            if roster_task_ids.contains(t.id.as_str()) {
                continue;
            }
            match t.status {
                TaskStatus::Starting | TaskStatus::Working => stats.running += 1,
                TaskStatus::Waiting => stats.waiting += 1,
                TaskStatus::Done => stats.done += 1,
                TaskStatus::Failed => stats.failed += 1,
                _ => {}
            }
            if t.worktree.is_some() {
                stats.worktrees += 1;
            }
            if let Some(v) = &t.verification {
                stats.verified_total += 1;
                if v.passed {
                    stats.verified_passed += 1;
                }
            }
            let open_tab = t.tab_id.as_deref().and_then(|tb| {
                self.tabs
                    .iter()
                    .find(|tab| tab.id == tb && tab.terminal.is_alive())
            });
            stats.total_bytes += open_tab
                .and_then(|tab| tab.terminal.handle.as_ref().map(|h| h.runtime().bytes_read))
                .unwrap_or(0);
            let depth = room_depth.get(t.id.as_str()).copied().unwrap_or(1);
            delegated.push(DelegatedTaskView {
                task_id: t.id.as_str(),
                title: t.title.as_str(),
                agent: t.agent.as_deref().or(t.command.as_deref()),
                role: t.role.map(|r| r.as_str()),
                status: t.status,
                depth: depth.saturating_sub(1),
                tab_id: open_tab.map(|tab| tab.id.as_str()),
                branch: t.worktree.as_ref().map(|w| w.branch.as_str()),
                note: t.note.as_deref(),
            });
        }

        stats.total_agents = orch.agents.len() + delegated.len();

        let comms_filter = self
            .orch_comms_filter
            .get(orch_id)
            .copied()
            .unwrap_or(CommsFilter::All);
        let orch_messages: Vec<&konsol_core::AgentMessage> = self
            .messages
            .iter()
            .filter(|m| {
                m.to == orch.id
                    || m.from == orch.id
                    || m.to == "*"
                    || member_task_ids.contains(&m.from.as_str())
                    || member_task_ids.contains(&m.to.as_str())
                    || member_ids.contains(&m.from.as_str())
                    || member_ids.contains(&m.to.as_str())
            })
            .collect();
        let mut comms_agents: Vec<CommsAgentSummary> = orch
            .agents
            .iter()
            .enumerate()
            .map(|(i, member)| {
                let tid = member.task_id.as_deref();
                let running = member
                    .tab_id
                    .as_deref()
                    .and_then(|tb| self.tabs.iter().find(|t| t.id == tb))
                    .is_some_and(|t| t.terminal.is_alive());
                let status = tid
                    .and_then(|id| self.tasks.iter().find(|t| t.id == id))
                    .map(|t| t.status);
                let sent = tid
                    .map(|id| orch_messages.iter().filter(|m| m.from == id).count())
                    .unwrap_or(0);
                let received = orch_messages
                    .iter()
                    .filter(|m| {
                        m.to == member.id
                            || tid.is_some_and(|id| {
                                m.to == id || ((m.to == orch.id || m.to == "*") && m.from != id)
                            })
                    })
                    .count();
                CommsAgentSummary {
                    target_index: i + 1,
                    label: format!("{} · {}", member.agent, member.assignment.title()),
                    tone: member.assignment.tone(),
                    color: member.color.resolve_for(&member.agent),
                    running,
                    status,
                    sent,
                    received,
                    is_selected_target: target_idx == i + 1,
                }
            })
            .collect();
        // Dynamic delegated tasks join the Comms target strip as well, so the
        // composer can message Lead's children directly.
        for (j, (tid, _depth)) in self.dynamic_room_tasks(orch_id).into_iter().enumerate() {
            let Some(t) = self.tasks.iter().find(|t| t.id == tid) else {
                continue;
            };
            let sent = orch_messages.iter().filter(|m| m.from == t.id).count();
            let received = orch_messages
                .iter()
                .filter(|m| m.to == t.id || ((m.to == orch.id || m.to == "*") && m.from != t.id))
                .count();
            let running = t
                .tab_id
                .as_deref()
                .and_then(|tb| self.tabs.iter().find(|tab| tab.id == tb))
                .is_some_and(|tab| tab.terminal.is_alive());
            let agent_name = t.agent.clone().unwrap_or_else(|| "task".to_string());
            let target_index = orch.agents.len() + 1 + j;
            comms_agents.push(CommsAgentSummary {
                target_index,
                label: format!("{} · {}", agent_name, t.title),
                tone: t.status.tone(),
                color: AgentColor::default_for_agent(&agent_name),
                running,
                status: Some(t.status),
                sent,
                received,
                is_selected_target: target_idx == target_index,
            });
        }
        let comms: Vec<CommsMessageView> = orch_messages
            .into_iter()
            .map(|m| {
                let (from_label, from_tone, from_color) = self.resolve_comms_party(orch, &m.from);
                let (to_label, to_tone, to_color) = self.resolve_comms_party(orch, &m.to);
                let is_from_user = m.from == "you" || m.from == "user";
                let is_result = m.text.starts_with("Task result from ");
                CommsMessageView {
                    at: m.at.clone(),
                    from_label,
                    from_tone,
                    from_color,
                    to_label,
                    to_tone,
                    to_color,
                    text: m.text.clone(),
                    read: m.read,
                    is_broadcast: m.to == "*" || m.to == orch.id,
                    is_from_user,
                    is_result,
                }
            })
            .collect();
        stats.messages = comms.len();
        stats.pending_approvals = self
            .permissions
            .iter()
            .filter(|p| {
                p.status.is_pending()
                    && p.task_id
                        .as_deref()
                        .is_some_and(|tid| member_task_ids.contains(&tid))
            })
            .count();

        let run_terminal = !room_task_ids.is_empty()
            && room_task_ids.iter().all(|tid| {
                self.tasks
                    .iter()
                    .find(|t| t.id == *tid)
                    .is_some_and(|t| t.status.is_terminal())
            });
        let any_failed = room_task_ids.iter().any(|tid| {
            self.tasks
                .iter()
                .find(|t| t.id == *tid)
                .is_some_and(|t| t.status == TaskStatus::Failed)
        });
        let any_cancelled = room_task_ids.iter().any(|tid| {
            self.tasks
                .iter()
                .find(|t| t.id == *tid)
                .is_some_and(|t| t.status == TaskStatus::Cancelled)
        });
        let run_failed = run_terminal && any_failed;
        let run_stopped = run_terminal && !any_failed && any_cancelled;
        let run_completed = run_terminal && !any_failed && !any_cancelled;
        Some(OrchestrationView {
            id: orch.id.as_str(),
            name: orch.name.as_str(),
            goal: orch.goal.as_deref(),
            run_number: orch.run_number.max(1),
            backlog: orch.backlog.iter().map(String::as_str).collect(),
            run_completed,
            run_stopped,
            run_failed,
            cwd: cwd_storage.as_str(),
            in_git_repo,
            mode: orch.mode,
            has_lead,
            active_tab,
            stats,
            agents: cards,
            delegated,
            comms,
            comms_agents,
            comms_filter,
            comms_target_label: target_label_storage.as_str(),
            comms_target: target_idx,
            comms_lead: self.comms_lead_target(orch_id),
            comms_composing,
            comms_input,
            comms_cursor,
            scroll,
        })
    }
}
